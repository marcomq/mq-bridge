//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

use super::TRANSFORM_ERROR_KEY;
use super::path::{CompiledPath, CompiledRule, Seg, insert_at, paths_are_disjoint};
use crate::CanonicalMessage;
use crate::middleware::raw_json::RawPairs;
use crate::models::{MappingRule, TransformErrorPolicy, TransformMiddleware};
use crate::support::json_schema::Opts;
use crate::support::json_schema::coerce::{Crumb, Ty, render_path};
use crate::support::json_schema::error::{ErrorKind, TransformError};
use crate::support::json_schema::schema::CompiledSchema;
use bytes::Bytes;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
#[cfg(feature = "zen")]
use zen_expression::compiler::{FetchFastTarget, Opcode};
#[cfg(feature = "zen")]
use zen_expression::variable::Symbol;
#[cfg(feature = "zen")]
use zen_expression::{Expression, Variable, compile_expression, expression::Standard};

// --- Compiled configuration ---

/// Everything derived from config, built once and shared by every message.
#[derive(Debug)]
pub(super) struct Compiled {
    /// Empty when no mapping stage is configured.
    pub(super) rules: Vec<CompiledRule>,
    #[cfg(feature = "zen")]
    expression: Option<Expression<Standard>>,
    #[cfg(feature = "zen")]
    expression_uses_metadata: bool,
    pub(super) schema: Option<CompiledSchema>,
    pub(super) opts: Opts,
    pub(super) on_error: TransformErrorPolicy,
    pub(super) strategy: Strategy,
    /// Decided once: whether picked values can be moved out of the input, see
    /// [`paths_are_disjoint`].
    pub(super) take_inputs: bool,
    /// Decided once: see `map_sorts_keys`.
    pub(super) sort_keys: bool,
    /// Distinguishes this configuration's root layouts from others on the same thread.
    id: u64,
}

/// How messages are processed, decided once from the configuration. `Walk` and `Project`
/// fall back to `General` for payloads they can't serve.
#[derive(Debug)]
pub(super) enum Strategy {
    /// Schema only, see `transform_fast`.
    Walk,
    /// A plain projection, see `project_fast`. Parallel to `rules`, which stays the source
    /// of truth for everything else about a rule.
    Project(Vec<FastMapRule>),
    /// Expression only, see `transform_expression_only`.
    #[cfg(feature = "zen")]
    Expression,
    /// Parses the payload once and runs every configured stage.
    General,
}

impl Strategy {
    fn new(rules: &[CompiledRule], schema: Option<&CompiledSchema>, has_expression: bool) -> Self {
        #[cfg(feature = "zen")]
        if has_expression && rules.is_empty() && schema.is_none() {
            return Strategy::Expression;
        }
        if has_expression {
            return Strategy::General;
        }
        // A root that isn't walkable at runtime (a scalar, an escaped key) falls back.
        if rules.is_empty() && schema.is_some_and(CompiledSchema::is_walkable) {
            return Strategy::Walk;
        }
        compile_projection(rules, schema).map_or(Strategy::General, Strategy::Project)
    }
}

/// A mapping rule reduced to what `project_fast` needs: the single top-level input key to
/// pick, and the output key already quoted and escaped, ready to write.
#[derive(Debug)]
pub(super) struct FastMapRule {
    from: String,
    out: Vec<u8>,
}

/// Whether `serde_json::Map` iterates its keys in sorted order.
///
/// `Map` is a `BTreeMap` (sorted) normally and an `IndexMap` (insertion order) when
/// anything in the build enables `serde_json/preserve_order` — a decision made by feature
/// unification, which this crate cannot see with `cfg`. `transform_fast` writes its keys
/// directly rather than through a `Map`, so it has to emit them the way the normal path
/// would, and the only dependable way to learn which `Map` is compiled in is to ask one.
/// Called once per middleware, never on the hot path.
pub(super) fn map_sorts_keys() -> bool {
    let mut probe = Map::new();
    probe.insert("b".to_string(), Value::Null);
    probe.insert("a".to_string(), Value::Null);
    probe.keys().next().is_some_and(|first| first == "a")
}

/// The mapping-only subset `project_fast` can serve: no schema, and every rule lifts one
/// top-level field to one output key with no default. The output is then a subset of the
/// input's top-level fields, which a span walk can assemble without building a `Value` at
/// all. Deeper source paths, nested output keys and defaults keep the general path.
fn compile_projection(
    rules: &[CompiledRule],
    schema: Option<&CompiledSchema>,
) -> Option<Vec<FastMapRule>> {
    if rules.is_empty() || schema.is_some() {
        return None;
    }
    rules
        .iter()
        .map(|rule| {
            let [Seg::Key(from)] = rule.from.segs.as_slice() else {
                return None;
            };
            if rule.out.len() != 1 || rule.default.is_some() {
                return None;
            }
            Some(FastMapRule {
                from: from.clone(),
                out: serde_json::to_vec(&rule.out[0]).ok()?,
            })
        })
        .collect()
}

/// What `walk_root` remembers of the previous root object.
#[derive(Default)]
struct Layout {
    /// The `Compiled` it was built for, 0 while it holds nothing.
    owner: u64,
    /// Each key followed by `"`, which a borrowed (unescaped) key cannot contain.
    keys: Vec<u8>,
    /// The schema index of each member, `u32::MAX` when undeclared.
    index: Vec<u32>,
    /// The schema indices of the absent properties whose defaults are filled in.
    defaults: Vec<u32>,
}

impl Layout {
    fn repeats(&self, owner: u64, pairs: &[(&str, &RawValue)]) -> bool {
        if self.owner != owner || self.index.len() != pairs.len() {
            return false;
        }
        let mut rest = self.keys.as_slice();
        let same = pairs.iter().all(|(key, _)| {
            let key = key.as_bytes();
            let matches = rest.get(key.len()) == Some(&b'"') && rest.starts_with(key);
            if matches {
                rest = &rest[key.len() + 1..];
            }
            matches
        });
        same && rest.is_empty()
    }
}

thread_local! {
    /// One per thread, so that parallel lanes and route workers never share it.
    static LAYOUT: std::cell::Cell<Layout> = const {
        std::cell::Cell::new(Layout {
            owner: 0,
            keys: Vec::new(),
            index: Vec::new(),
            defaults: Vec::new(),
        })
    };
}

/// Gives each `Compiled` the id its root layouts are filed under.
static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A rendered default larger than this is rendered again each time it is written, not kept.
const CACHED_DEFAULT_LIMIT: usize = 64 * 1024;

/// `"name":` and the property's default as `apply` leaves it; `None` when it fails `apply`.
fn render_default(name: &str, sub: &CompiledSchema, opts: Opts) -> Option<Vec<u8>> {
    let mut value = sub.default.clone()?;
    sub.apply(&mut value, &mut Vec::new(), opts).ok()?;
    let mut out = serde_json::to_vec(name).ok()?;
    out.push(b':');
    serde_json::to_writer(&mut out, &value).ok()?;
    Some(out)
}

/// Writes `"name":` and the property's default as `apply` leaves it, rendered on first use.
/// The error only makes the fast path fall back; the normal path then reports the real one.
fn write_default(
    name: &str,
    sub: &CompiledSchema,
    opts: Opts,
    out: &mut Vec<u8>,
) -> Result<(), TransformError> {
    let rendered = match sub.rendered_default.get() {
        Some(cached) => cached.as_deref().map(std::borrow::Cow::Borrowed),
        None => {
            let rendered = render_default(name, sub, opts);
            if rendered
                .as_ref()
                .is_none_or(|r| r.len() <= CACHED_DEFAULT_LIMIT)
            {
                let cached = (sub.rendered_default)
                    .get_or_init(|| rendered.map(Vec::into_boxed_slice));
                cached.as_deref().map(std::borrow::Cow::Borrowed)
            } else {
                rendered.map(std::borrow::Cow::Owned)
            }
        }
    };
    let rendered = rendered.ok_or_else(|| {
        TransformError::new(name.to_string(), ErrorKind::TypeMismatch, "invalid default")
    })?;
    out.extend_from_slice(&rendered);
    Ok(())
}

fn property_index(schema: &CompiledSchema, key: &str) -> Option<usize> {
    (schema.properties)
        .binary_search_by(|(name, _)| name.as_str().cmp(key))
        .ok()
}

/// Key lookups over one object's members without allocating for the common narrow case:
/// sorted members are binary-searched, narrow unsorted ones scanned, wide ones copied sorted.
enum Keys<'p> {
    Sorted(&'p [(&'p str, &'p RawValue)]),
    Narrow(&'p [(&'p str, &'p RawValue)]),
    Wide(Vec<&'p str>),
}

impl<'p> Keys<'p> {
    const NARROW: usize = 16;

    fn new(pairs: &'p [(&'p str, &'p RawValue)], sorted: bool) -> Self {
        if sorted {
            Keys::Sorted(pairs)
        } else if pairs.len() <= Self::NARROW {
            Keys::Narrow(pairs)
        } else {
            let mut keys: Vec<&str> = pairs.iter().map(|(key, _)| *key).collect();
            keys.sort_unstable();
            Keys::Wide(keys)
        }
    }

    fn has_duplicates(&self) -> bool {
        match self {
            Keys::Sorted(pairs) => pairs.windows(2).any(|w| w[0].0 == w[1].0),
            Keys::Narrow(pairs) => pairs
                .iter()
                .enumerate()
                .any(|(i, (key, _))| pairs[..i].iter().any(|(seen, _)| seen == key)),
            Keys::Wide(keys) => keys.windows(2).any(|w| w[0] == w[1]),
        }
    }

    fn contains(&self, name: &str) -> bool {
        match self {
            Keys::Sorted(pairs) => pairs.binary_search_by(|(key, _)| (*key).cmp(name)).is_ok(),
            Keys::Narrow(pairs) => pairs.iter().any(|(key, _)| *key == name),
            Keys::Wide(keys) => keys.binary_search(&name).is_ok(),
        }
    }
}

fn write_value<T: serde::Serialize + ?Sized>(
    value: &T,
    crumbs: &[Crumb<'_>],
    out: &mut Vec<u8>,
) -> Result<(), TransformError> {
    serde_json::to_writer(out, value).map_err(|e| {
        TransformError::new(
            render_path(crumbs),
            ErrorKind::Parse,
            format!("transformed value could not be serialized: {e}"),
        )
    })
}

/// Embedded JSON with nothing to check afterwards: unescapes the string and emits the
/// document it carried, without ever building it.
fn write_decoded_content(
    raw: &str,
    crumbs: &[Crumb<'_>],
    out: &mut Vec<u8>,
) -> Result<(), TransformError> {
    // serde_json does the unescaping, so `😀` and friends are handled exactly as the
    // normal path handles them.
    let text: std::borrow::Cow<'_, str> = serde_json::from_str(raw)
        .map_err(|e| TransformError::invalid_json(render_path(crumbs), "field", e))?;
    let document = serde_json::from_str::<&RawValue>(&text)
        .map_err(|e| TransformError::invalid_content(render_path(crumbs), e))?;
    out.extend_from_slice(document.get().as_bytes());
    Ok(())
}

impl Compiled {
    pub(super) fn new(config: &TransformMiddleware) -> anyhow::Result<Self> {
        #[cfg(not(feature = "zen"))]
        if config.expression.is_some() {
            anyhow::bail!("transform middleware: 'expression' requires the 'zen' Cargo feature");
        }
        if config.schema.is_some() && config.schema_file.is_some() {
            anyhow::bail!("transform middleware: set either 'schema' or 'schema_file', not both");
        }

        let mut rules = Vec::with_capacity(config.mapping.len());
        for (out_key, rule) in &config.mapping {
            if out_key.is_empty() {
                anyhow::bail!("transform middleware: mapping output key must not be empty");
            }
            let out: Vec<String> = out_key.split('.').map(str::to_string).collect();
            if out.iter().any(String::is_empty) {
                anyhow::bail!("transform middleware: empty segment in output key '{out_key}'");
            }
            let (default, required) = match rule {
                MappingRule::Path(_) => (None, false),
                MappingRule::Detailed(d) => (d.default.clone(), d.required),
            };
            rules.push(CompiledRule {
                out,
                from: CompiledPath::parse(rule.path())?,
                default,
                required,
            });
        }
        // Deterministic order: config is a map, so iteration order is otherwise random
        // and overlapping keys ("a" and "a.b") would resolve inconsistently.
        rules.sort_by(|a, b| a.out.cmp(&b.out));

        // Read once, at startup. The hot path never touches the filesystem.
        let schema_value = match (&config.schema, &config.schema_file) {
            (Some(inline), _) => Some(inline.clone()),
            (_, Some(path)) => {
                let raw = std::fs::read_to_string(path).map_err(|e| {
                    anyhow::anyhow!("transform middleware: cannot read schema file '{path}': {e}")
                })?;
                Some(serde_json::from_str(&raw).map_err(|e| {
                    anyhow::anyhow!(
                        "transform middleware: schema file '{path}' is not valid JSON: {e}"
                    )
                })?)
            }
            _ => None,
        };
        let opts = Opts {
            coerce: config.coerce,
            apply_defaults: config.apply_defaults,
            coerce_empty_as_null: config.coerce_empty_as_null,
        };
        let schema = match &schema_value {
            Some(v) => Some(CompiledSchema::compile(v)?),
            None => None,
        };
        #[cfg(feature = "zen")]
        let expression = config
            .expression
            .as_deref()
            .map(compile_expression)
            .transpose()
            .map_err(|error| {
                anyhow::anyhow!("transform middleware: invalid expression: {error}")
            })?;
        #[cfg(feature = "zen")]
        let expression_uses_metadata = expression.as_ref().is_some_and(|expression| {
            expression.bytecode().iter().any(|opcode| match opcode {
                Opcode::FetchEnv(name) => name.as_ref() == "meta",
                Opcode::FetchFast(targets) => {
                    targets.iter().find_map(|target| match target {
                        FetchFastTarget::String(name) => Some(name.as_ref()),
                        _ => None,
                    }) == Some("meta")
                }
                _ => false,
            })
        });
        Ok(Self {
            strategy: Strategy::new(&rules, schema.as_ref(), config.expression.is_some()),
            take_inputs: paths_are_disjoint(&rules),
            sort_keys: map_sorts_keys(),
            id: NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            rules,
            #[cfg(feature = "zen")]
            expression,
            #[cfg(feature = "zen")]
            expression_uses_metadata,
            schema,
            opts,
            on_error: config.on_error,
        })
    }

    /// True when neither stage is configured; the message is then never parsed.
    pub(super) fn is_noop(&self) -> bool {
        #[cfg(feature = "zen")]
        let no_expression = self.expression.is_none();
        #[cfg(not(feature = "zen"))]
        let no_expression = true;
        self.rules.is_empty() && self.schema.is_none() && no_expression
    }

    fn apply_mapping(&self, input: &mut Value) -> Result<Value, TransformError> {
        let mut out = Value::Object(Map::new());
        for rule in &self.rules {
            // `input` is dropped as soon as this returns, so a value no other rule reads
            // through can be moved out rather than deep-cloned.
            let found = if self.take_inputs {
                rule.from.take(input)
            } else {
                rule.from.get(input).cloned()
            };
            let picked = match found {
                Some(found) => found,
                None => match &rule.default {
                    Some(default) => default.clone(),
                    None if rule.required => return Err(rule.missing_source()),
                    // Optional and absent: leave the output key out entirely.
                    None => continue,
                },
            };
            insert_at(&mut out, &rule.out, picked)?;
        }
        Ok(out)
    }

    /// Rewrites the payload span by span, copying the verbatim JSON of everything the
    /// schema would not change and parsing only the values that need work. Those go
    /// through the same `apply` as the normal path, so `enum`, `contentSchema` and
    /// coercion behave identically — this decides *whether* a value is worth parsing,
    /// never *how* it is transformed. Objects and arrays recurse, so a small schema over
    /// a large document parses only the values it names.
    ///
    /// `None` means the payload's shape rules the shortcut out and the caller should fall
    /// back; on `Some(Err(_))` the caller reruns the normal path, whose error is the one
    /// reported.
    pub(super) fn transform_fast(
        &self,
        schema: &CompiledSchema,
        payload: &[u8],
    ) -> Option<Result<Vec<u8>, TransformError>> {
        let text = std::str::from_utf8(payload).ok()?;
        let text = text.trim_start_matches([' ', '\t', '\n', '\r']);
        let mut out = Vec::with_capacity(payload.len() + payload.len() / 2);
        let result = self.walk(schema, text, &mut Vec::new(), &mut out)?;
        Some(result.map(|()| out))
    }

    /// Whether only a schema runs, on the fast path that [`Self::transform_csv`] mirrors.
    pub(super) fn is_schema_only(&self) -> bool {
        matches!(self.strategy, Strategy::Walk) && self.schema.is_some()
    }

    /// Writes the records of a CSV block as NDJSON straight from their cells, byte for byte
    /// as `transform_fast` writes each decoded row. `None` when any record needs more than
    /// that path's shortcuts; the caller then hands the block on as rows, which report errors.
    #[cfg(feature = "file")]
    pub(super) fn transform_csv(
        &self,
        header: &crate::codec::csv::CsvHeader,
        payload: &[u8],
        spans: &[crate::codec::format::RecordSpan],
    ) -> Option<Vec<u8>> {
        enum Cell<'a> {
            /// Not declared: `walk_members` copies the span.
            Copy,
            Pass(&'a CompiledSchema),
            Content(&'a CompiledSchema),
            Coerce(&'a CompiledSchema),
        }
        let schema = self.schema.as_ref().filter(|schema| {
            self.is_schema_only()
                && !self.sort_keys
                && schema.is_walkable()
                && matches!(schema.ty, None | Some(Ty::Object))
        })?;
        let names = header.column_names();
        let present = |name: &String| names.contains(name);
        if !schema.required.iter().all(present)
            || (self.opts.apply_defaults
                && (schema.properties.iter())
                    .any(|(name, sub)| sub.default.is_some() && !present(name)))
        {
            return None;
        }
        let mut columns = Vec::with_capacity(names.len());
        for (i, name) in names.iter().enumerate() {
            // `walk_object` borrows keys, so one that needs escaping takes the general path.
            if name.bytes().any(|b| b == b'"' || b == b'\\' || b < 0x20) {
                return None;
            }
            let key = format!("{}\"{name}\":", if i == 0 { "{" } else { "," });
            // The order of `rewrite`: an empty string first, then each shortcut.
            let cell = match schema
                .properties
                .binary_search_by(|(declared, _)| declared.cmp(name))
            {
                Err(_) => Cell::Copy,
                Ok(at) => match &schema.properties[at].1 {
                    sub if sub.is_passthrough("\"\"") => Cell::Pass(sub),
                    sub if sub.is_plain_content_decode("\"\"") => Cell::Content(sub),
                    sub => Cell::Coerce(sub),
                },
            };
            columns.push((key, cell));
        }
        let mut out = Vec::with_capacity(payload.len() + payload.len() / 2);
        let mut scratch = Vec::new();
        for &(start, end, _) in spans {
            let record = std::str::from_utf8(&payload[start..end]).ok()?;
            if !out.is_empty() {
                out.push(b'\n');
            }
            let written = header.for_each_cell(record.as_bytes(), &mut scratch, |i, raw| {
                let (key, cell) = &columns[i];
                out.extend_from_slice(key.as_bytes());
                let raw_str = || std::str::from_utf8(raw).expect("cells of a UTF-8 record");
                match cell {
                    Cell::Copy => out.extend_from_slice(raw),
                    // `apply` reads it as null: kept if nullable, else a default or an error.
                    Cell::Pass(sub) | Cell::Content(sub) | Cell::Coerce(sub)
                        if self.opts.coerce_empty_as_null && raw == b"\"\"" =>
                    {
                        if !sub.nullable {
                            return false;
                        }
                        out.extend_from_slice(b"null");
                    }
                    Cell::Pass(_) => out.extend_from_slice(raw),
                    Cell::Content(_) => {
                        return write_decoded_content(raw_str(), &[], &mut out).is_ok();
                    }
                    Cell::Coerce(sub) => {
                        return sub.coerce_scalar_raw(raw_str(), self.opts, &mut out);
                    }
                }
                true
            });
            if !written {
                return None;
            }
            out.push(b'}');
        }
        Some(out)
    }

    /// Writes `raw`, the verbatim JSON span of the member at `crumb`, to `out` as `apply`
    /// would leave it. `crumb` joins `crumbs` only past the shortcuts, which cannot fail.
    fn rewrite<'a>(
        &self,
        schema: &'a CompiledSchema,
        raw: &'a str,
        crumb: Crumb<'a>,
        crumbs: &mut Vec<Crumb<'a>>,
        out: &mut Vec<u8>,
    ) -> Result<(), TransformError> {
        // `coerce_empty_as_null` turns this value into a null, which every shortcut would
        // otherwise wave through as an ordinary string.
        let empty_string = self.opts.coerce_empty_as_null && raw == "\"\"";
        if !empty_string {
            if schema.is_passthrough(raw) {
                out.extend_from_slice(raw.as_bytes());
                return Ok(());
            }
            if schema.coerce_scalar_raw(raw, self.opts, out) {
                return Ok(());
            }
        }
        crumbs.push(crumb);
        let result = self.rewrite_parsed(schema, raw, empty_string, crumbs, out);
        crumbs.pop();
        result
    }

    fn rewrite_parsed<'a>(
        &self,
        schema: &'a CompiledSchema,
        raw: &'a str,
        empty_string: bool,
        crumbs: &mut Vec<Crumb<'a>>,
        out: &mut Vec<u8>,
    ) -> Result<(), TransformError> {
        if !empty_string {
            if schema.is_plain_content_decode(raw) {
                return write_decoded_content(raw, crumbs, out);
            }
            if let Some(result) = self.walk(schema, raw, crumbs, out) {
                return result;
            }
        }
        let mut value: Value = serde_json::from_str(raw)
            .map_err(|e| TransformError::invalid_json(render_path(crumbs), "field", e))?;
        schema.apply(&mut value, crumbs, self.opts)?;
        write_value(&value, crumbs, out)
    }

    /// Recurses into an object or array span. `None`, before anything is written, when the
    /// span is not one that can be handled member by member.
    fn walk<'a>(
        &self,
        schema: &'a CompiledSchema,
        raw: &'a str,
        crumbs: &mut Vec<Crumb<'a>>,
        out: &mut Vec<u8>,
    ) -> Option<Result<(), TransformError>> {
        if !schema.is_walkable() {
            return None;
        }
        match (raw.as_bytes().first(), schema.ty) {
            (Some(b'{'), None | Some(Ty::Object)) => self.walk_object(schema, raw, crumbs, out),
            (Some(b'['), None | Some(Ty::Array)) => self.walk_array(schema, raw, crumbs, out),
            _ => None,
        }
    }

    fn walk_array<'a>(
        &self,
        schema: &'a CompiledSchema,
        raw: &'a str,
        crumbs: &mut Vec<Crumb<'a>>,
        out: &mut Vec<u8>,
    ) -> Option<Result<(), TransformError>> {
        // Below the root the span was already checked by its parent's parse.
        if schema.items.is_none() && !crumbs.is_empty() {
            out.extend_from_slice(raw.as_bytes());
            return Some(Ok(()));
        }
        let items: Vec<&'a RawValue> = serde_json::from_str(raw).ok()?;
        let Some(item_schema) = schema.items.as_deref() else {
            out.extend_from_slice(raw.as_bytes());
            return Some(Ok(()));
        };
        out.push(b'[');
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            if let Err(e) = self.rewrite(item_schema, item.get(), Crumb::Index(i), crumbs, out) {
                return Some(Err(e));
            }
        }
        out.push(b']');
        Some(Ok(()))
    }

    /// Mirrors `apply` on an object: defaults for absent properties, then `required`, then
    /// each property. Absence is read off the spans' keys.
    fn walk_object<'a>(
        &self,
        schema: &'a CompiledSchema,
        raw: &'a str,
        crumbs: &mut Vec<Crumb<'a>>,
        out: &mut Vec<u8>,
    ) -> Option<Result<(), TransformError>> {
        // Not an object, or a key we cannot borrow because it carried escapes.
        let RawPairs(mut pairs) = serde_json::from_str::<RawPairs<'a>>(raw).ok()?;

        // Keys go out the way the normal path's `Map` would order them. Insertion order
        // needs no work: it is the order they were just read in.
        if self.sort_keys {
            pairs.sort_by(|a, b| a.0.cmp(b.0));
        }
        if !crumbs.is_empty() {
            let mut defaults = Vec::new();
            if let Err(e) = self.plan_members(schema, &pairs, &mut defaults, crumbs)? {
                return Some(Err(e));
            }
            return Some(self.write_members(schema, &pairs, None, &defaults, crumbs, out));
        }
        let mut layout = LAYOUT.take();
        let result = self.walk_root(schema, &pairs, &mut layout, crumbs, out);
        LAYOUT.set(layout);
        result
    }

    /// A root object with the previous one's keys, in the same order, reuses its layout:
    /// the keys are known to be distinct, their schema indices and the defaults to fill
    /// are known, and `required` is known to hold. Otherwise the layout is rebuilt.
    fn walk_root<'a>(
        &self,
        schema: &'a CompiledSchema,
        pairs: &[(&'a str, &'a RawValue)],
        layout: &mut Layout,
        crumbs: &mut Vec<Crumb<'a>>,
        out: &mut Vec<u8>,
    ) -> Option<Result<(), TransformError>> {
        if !layout.repeats(self.id, pairs) {
            layout.owner = 0;
            layout.defaults.clear();
            if let Err(e) = self.plan_members(schema, pairs, &mut layout.defaults, crumbs)? {
                return Some(Err(e));
            }
            layout.keys.clear();
            layout.index.clear();
            for (key, _) in pairs {
                layout.keys.extend_from_slice(key.as_bytes());
                layout.keys.push(b'"');
                let at = property_index(schema, key);
                layout.index.push(at.map_or(u32::MAX, |at| at as u32));
            }
            layout.owner = self.id;
        }
        Some(self.write_members(
            schema,
            pairs,
            Some(&layout.index),
            &layout.defaults,
            crumbs,
            out,
        ))
    }

    /// Mirrors `apply` on an object's keys: fills `defaults` with the schema indices of the
    /// absent properties that get one, then checks `required`. `None` when a key repeats: a
    /// `Value` parse collapses duplicates (last wins) where copying spans would emit both.
    fn plan_members<'a>(
        &self,
        schema: &'a CompiledSchema,
        pairs: &[(&'a str, &'a RawValue)],
        defaults: &mut Vec<u32>,
        crumbs: &mut Vec<Crumb<'a>>,
    ) -> Option<Result<(), TransformError>> {
        let keys = Keys::new(pairs, self.sort_keys);
        if keys.has_duplicates() {
            return None;
        }
        if self.opts.apply_defaults {
            defaults.extend(
                (schema.properties.iter().enumerate())
                    .filter(|(_, (name, sub))| sub.default.is_some() && !keys.contains(name))
                    .map(|(at, _)| at as u32),
            );
        }
        for name in &schema.required {
            let filled = || {
                defaults
                    .iter()
                    .any(|&at| schema.properties[at as usize].0 == *name)
            };
            if !keys.contains(name) && !filled() {
                crumbs.push(Crumb::Key(name));
                let path = render_path(crumbs);
                crumbs.pop();
                return Some(Err(TransformError::missing_field(path)));
            }
        }
        Some(Ok(()))
    }

    /// Writes the members, each rewritten by its property's schema, with the planned
    /// `defaults`. `index` holds each member's schema index when the caller knows them.
    fn write_members<'a>(
        &self,
        schema: &'a CompiledSchema,
        pairs: &[(&'a str, &'a RawValue)],
        index: Option<&[u32]>,
        defaults: &[u32],
        crumbs: &mut Vec<Crumb<'a>>,
        out: &mut Vec<u8>,
    ) -> Result<(), TransformError> {
        let mut first = true;
        let mut separate = |out: &mut Vec<u8>| {
            out.push(if first { b'{' } else { b',' });
            first = false;
        };
        // Sorted keys interleave the defaults; insertion order appends them, as `Map` does.
        let mut defaults = (defaults.iter())
            .map(|&at| {
                let (name, sub) = &schema.properties[at as usize];
                (name.as_str(), sub)
            })
            .peekable();
        for (position, (key, raw)) in pairs.iter().enumerate() {
            while let Some((name, sub)) = defaults.next_if(|(name, _)| self.sort_keys && name < key)
            {
                separate(out);
                write_default(name, sub, self.opts, out)?;
            }
            separate(out);
            out.push(b'"');
            out.extend_from_slice(key.as_bytes());
            out.extend_from_slice(b"\":");
            let at = match index {
                Some(index) => Some(index[position] as usize),
                None => property_index(schema, key),
            };
            match at.and_then(|at| schema.properties.get(at)) {
                Some((_, sub)) => self.rewrite(sub, raw.get(), Crumb::Key(key), crumbs, out)?,
                None => out.extend_from_slice(raw.get().as_bytes()),
            }
        }
        for (name, sub) in defaults {
            separate(out);
            write_default(name, sub, self.opts, out)?;
        }
        if first {
            out.push(b'{');
        }
        out.push(b'}');
        Ok(())
    }

    /// Assembles a projection from the input's top-level spans: each picked field's
    /// verbatim JSON bytes are copied straight through. Fields the projection drops are
    /// never parsed — which for a dropped blob is the bulk of the message's cost — and
    /// nothing is cloned or turned into a `Value`.
    ///
    /// Keys come out sorted by output key, because `rules` is sorted that way and every
    /// output key is a single segment. That is what a `serde_json::Map` produces either
    /// way here — sorted (`BTreeMap`) or in insertion order (`IndexMap`, fed in that same
    /// order) — so unlike `transform_fast` this path needs no `sort_keys`.
    ///
    /// `None` means the payload's shape rules the shortcut out and the caller should fall
    /// back; `Some(Err(_))` is a real transform failure and must not be retried slowly.
    pub(super) fn project_fast(
        &self,
        fast_map: &[FastMapRule],
        payload: &[u8],
    ) -> Option<Result<Vec<u8>, TransformError>> {
        // Not an object, or a key we cannot borrow because it carried escapes.
        let RawPairs(pairs) = serde_json::from_slice::<RawPairs>(payload).ok()?;

        let mut out = Vec::with_capacity(payload.len());
        out.push(b'{');
        let mut first = true;
        for (rule, fast) in self.rules.iter().zip(fast_map) {
            // Searching from the back makes a duplicated key resolve to its last value,
            // the way collapsing the payload into a `Value` would.
            let picked = pairs
                .iter()
                .rev()
                .find(|(key, _)| *key == fast.from)
                .map(|(_, raw)| raw.get());
            let Some(raw) = picked else {
                if rule.required {
                    return Some(Err(rule.missing_source()));
                }
                // Optional and absent: leave the output key out entirely.
                continue;
            };
            if !first {
                out.push(b',');
            }
            first = false;
            out.extend_from_slice(&fast.out);
            out.push(b':');
            out.extend_from_slice(raw.as_bytes());
        }
        out.push(b'}');
        Some(Ok(out))
    }

    /// The expression on its own, with no mapping or schema stage beside it.
    ///
    /// Reading the payload straight into the engine's own `Variable` skips the
    /// intermediate `serde_json::Value` the general path builds only to convert away
    /// again, and lets `meta` be inserted without the deep clone that path needs.
    ///
    /// The result still travels home through `Value`: serializing a `Variable` directly
    /// would put its `Decimal` through `to_u64`, which truncates, so `100.5` would land
    /// as `100`.
    #[cfg(feature = "zen")]
    fn transform_expression_only(
        &self,
        message: &mut CanonicalMessage,
    ) -> Result<(), TransformError> {
        let expression = self
            .expression
            .as_ref()
            .expect("Strategy::Expression implies an expression");

        let input: Variable = serde_json::from_slice(&message.payload)
            .map_err(|e| TransformError::invalid_json("$".to_string(), "payload", e))?;
        let Some(object) = input.as_object() else {
            return Err(TransformError::new(
                "$".to_string(),
                ErrorKind::Expression,
                "expression requires a structured JSON object payload",
            ));
        };

        if self.expression_uses_metadata {
            let meta = message
                .metadata_iter()
                .map(|(key, value)| (Symbol::from(key), Variable::String(value.into())))
                .collect();
            object
                .borrow_mut()
                .insert(Symbol::from("meta"), Variable::from_object(meta));
        }
        drop(object);

        let evaluated = expression.evaluate(input).map_err(|error| {
            TransformError::new("$".to_string(), ErrorKind::Expression, error.to_string())
        })?;
        self.write_payload(message, &Value::from(evaluated))
    }

    /// Serializes the reshaped document back over the message's payload. Sized from the
    /// input rather than left at serde_json's 128-byte default: the output tracks the
    /// input closely, so this is usually the only allocation the write side makes.
    fn write_payload(
        &self,
        message: &mut CanonicalMessage,
        value: &Value,
    ) -> Result<(), TransformError> {
        let mut bytes = Vec::with_capacity(message.payload.len() + message.payload.len() / 2);
        write_value(value, &[], &mut bytes)?;
        message.payload = Bytes::from(bytes);
        Ok(())
    }

    pub(super) fn transform(&self, message: &mut CanonicalMessage) -> Result<(), TransformError> {
        let fast = match &self.strategy {
            // With several bad fields only `apply` knows which one it reports first.
            Strategy::Walk => self
                .schema
                .as_ref()
                .and_then(|schema| self.transform_fast(schema, &message.payload))
                .and_then(Result::ok)
                .map(Ok),
            Strategy::Project(fast_map) => self.project_fast(fast_map, &message.payload),
            #[cfg(feature = "zen")]
            Strategy::Expression => return self.transform_expression_only(message),
            Strategy::General => None,
        };
        match fast {
            Some(result) => {
                message.payload = Bytes::from(result?);
                Ok(())
            }
            None => self.transform_general(message),
        }
    }

    /// Parses once, reshapes, serialises once.
    fn transform_general(&self, message: &mut CanonicalMessage) -> Result<(), TransformError> {
        let mut input: Value = serde_json::from_slice(&message.payload)
            .map_err(|e| TransformError::invalid_json("$".to_string(), "payload", e))?;

        let mut value = if self.rules.is_empty() {
            input
        } else {
            self.apply_mapping(&mut input)?
        };

        #[cfg(feature = "zen")]
        if let Some(expression) = &self.expression {
            value.as_object().ok_or_else(|| {
                TransformError::new(
                    "$".to_string(),
                    ErrorKind::Expression,
                    "expression requires a structured JSON object payload",
                )
            })?;
            let mut expression_context;
            let expression_input = if self.expression_uses_metadata {
                expression_context = value.clone();
                let object = expression_context
                    .as_object_mut()
                    .expect("expression input was checked above");
                object.insert(
                    "meta".to_string(),
                    Value::Object(
                        message
                            .metadata_iter()
                            .map(|(key, value)| (key.to_owned(), Value::String(value.to_owned())))
                            .collect(),
                    ),
                );
                &expression_context
            } else {
                &value
            };
            value = expression
                .evaluate(Variable::from(expression_input))
                .map(Value::from)
                .map_err(|error| {
                    TransformError::new("$".to_string(), ErrorKind::Expression, error.to_string())
                })?;
        }

        if let Some(schema) = &self.schema {
            let mut crumbs = Vec::new();
            schema.apply(&mut value, &mut crumbs, self.opts)?;
        }

        self.write_payload(message, &value)
    }

    /// Applies the configured policy to a failure. `Ok` keeps the message (annotated),
    /// `Err` rejects it.
    pub(super) fn handle_failure(
        &self,
        message: &mut CanonicalMessage,
        error: TransformError,
    ) -> Result<(), TransformError> {
        match self.on_error {
            TransformErrorPolicy::PassThrough => {
                message.set_metadata(TRANSFORM_ERROR_KEY, error.to_string());
                Ok(())
            }
            TransformErrorPolicy::Reject => Err(error),
        }
    }
}

#[cfg(all(test, feature = "zen"))]
mod tests {
    use super::*;
    use crate::models::TransformMiddleware;

    fn message(payload: &str, metadata: &[(&str, &str)]) -> CanonicalMessage {
        let mut message = CanonicalMessage::new(payload.as_bytes().to_vec(), None);
        for (key, value) in metadata {
            message.set_metadata(*key, *value);
        }
        message
    }

    /// The direct-to-`Variable` route must reproduce the general `Value` path byte for
    /// byte. Numbers are the reason this test exists: serializing a `Variable` straight
    /// out would put its `Decimal` through `to_u64`, which truncates, so `100.5` would
    /// silently land as `100`.
    #[test]
    fn the_expression_only_route_matches_the_value_path() {
        let payloads = [
            r#"{"a":1,"b":"x"}"#,
            r#"{"a":100.5,"b":"x"}"#,
            r#"{"a":-0.001,"b":"x"}"#,
            r#"{"a":1.0,"b":"x"}"#,
            r#"{"a":0,"b":"x"}"#,
            r#"{"a":0.1,"b":"x"}"#,
            r#"{"a":12345678901234,"b":"x"}"#,
            r#"{"a":-42,"b":"x"}"#,
            r#"{"a":1e3,"b":"x"}"#,
            r#"{"a":2.5000,"b":"x"}"#,
            r#"{"a":"7.25","b":"x"}"#,
            r#"{"a":[1,2.5],"b":"x"}"#,
            r#"{"a":{"c":3.75},"b":"x"}"#,
            r#"{"a":true,"b":null}"#,
            r#"{"a":null,"b":"héllo 世界"}"#,
            r#"{"a":1,"b":"quote\"and\\slash"}"#,
            // A payload carrying its own `meta`: both routes overwrite it with the
            // message metadata, and must agree on that.
            r#"{"a":1,"b":"x","meta":{"kind":"from-payload"}}"#,
            r#"{"a":1,"b":"x","meta":"not an object"}"#,
        ];
        let expressions = [
            "{value: a, other: b}",
            "{value: a, kind: meta.kind}",
            "{keys: keys($), value: a}",
        ];
        let metadata = &[("kind", "order")][..];

        for expression in expressions {
            let config = TransformMiddleware {
                expression: Some(expression.to_string()),
                ..Default::default()
            };
            let fast = Compiled::new(&config).expect("config compiles");
            assert!(
                matches!(fast.strategy, Strategy::Expression),
                "{expression} should take the fast route"
            );
            let mut general = Compiled::new(&config).expect("config compiles");
            general.strategy = Strategy::General;

            for payload in payloads {
                let mut left = message(payload, metadata);
                let mut right = message(payload, metadata);
                match (fast.transform(&mut left), general.transform(&mut right)) {
                    (Ok(()), Ok(())) => assert_eq!(
                        left.payload, right.payload,
                        "{expression} disagreed on {payload}"
                    ),
                    (Err(_), Err(_)) => {}
                    (left, right) => {
                        panic!("{expression} on {payload}: fast={left:?} general={right:?}")
                    }
                }
            }
        }
    }

    /// A payload that is not a JSON object is rejected the same way on both routes.
    #[test]
    fn the_expression_only_route_rejects_non_object_payloads_alike() {
        let config = TransformMiddleware {
            expression: Some("{value: a}".to_string()),
            ..Default::default()
        };
        let fast = Compiled::new(&config).unwrap();
        let mut general = Compiled::new(&config).unwrap();
        general.strategy = Strategy::General;

        for payload in [r#"[1,2]"#, r#""text""#, r#"7"#, r#"not json"#] {
            let mut left = message(payload, &[]);
            let mut right = message(payload, &[]);
            assert_eq!(
                fast.transform(&mut left).is_err(),
                general.transform(&mut right).is_err(),
                "{payload}"
            );
        }
    }
}
