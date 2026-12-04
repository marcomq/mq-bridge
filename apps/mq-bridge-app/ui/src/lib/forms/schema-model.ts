/** Schema reading for the config forms: resolve `$ref`s, classify each node into the widget that edits it. */
export type Schema = Record<string, any>;
export type Path = Array<string | number>;
export type FormMode = "publisher" | "consumer" | "settings";

export type Option = { value: string; label: string; description: string };
export type Variant = { name: string; label: string; description: string; schema: Schema | null };

export type Kind =
  | { kind: "string" | "integer" | "number" | "boolean"; nullable: boolean }
  | { kind: "select"; options: Option[]; nullable: boolean }
  | { kind: "object"; schema: Schema }
  | { kind: "optional"; schema: Schema }
  | { kind: "tagged"; variants: Variant[]; own: Schema | null }
  | { kind: "array"; items: Schema }
  | { kind: "map"; values: Schema }
  | { kind: "raw" };

/** Route tuning knobs: only `batch_size` is worth surfacing, the rest crowd out the endpoint. */
export const ADVANCED_ROUTE_OPTION_FIELDS = [
  "concurrency",
  "commit_concurrency_limit",
  "startup_timeout_ms",
  "reconnect_interval_ms",
  "empty_batch_delay_ms",
  "allow_fault_injection",
  "exit_on_empty",
];

const SCALARS = new Set(["string", "integer", "number", "boolean"]);
const ANNOTATIONS = ["title", "description", "default", "hidden", "deprecated", "format", "wa-no-label"];

export function resolve(root: Schema, node: Schema | boolean | undefined): Schema {
  let current: Schema = typeof node === "object" && node ? node : {};
  const overrides: Schema = {};
  for (let depth = 0; typeof current.$ref === "string" && depth < 32; depth += 1) {
    for (const key of ANNOTATIONS) if (key in current && !(key in overrides)) overrides[key] = current[key];
    const name = current.$ref.replace(/^#\/\$defs\//, "");
    current = root.$defs?.[name] ?? {};
  }
  return Object.keys(overrides).length > 0 ? { ...current, ...overrides } : current;
}

const CONSTRAINT_KEYS = new Set(["required", "not", "description", "title", "if", "then", "else"]);

function isConstraint(branch: unknown): boolean {
  return Boolean(branch) && typeof branch === "object" && Object.keys(branch as object).every((key) => CONSTRAINT_KEYS.has(key));
}

function nonNullTypes(node: Schema): string[] {
  const types = Array.isArray(node.type) ? node.type : node.type ? [node.type] : [];
  return types.filter((type: string) => type !== "null");
}

function constOf(branch: Schema): string | undefined {
  if (typeof branch.const === "string") return branch.const;
  if (Array.isArray(branch.enum) && branch.enum.length === 1 && typeof branch.enum[0] === "string") return branch.enum[0];
  return undefined;
}

function isNull(branch: Schema) {
  return branch.type === "null" || (Array.isArray(branch.enum) && branch.enum.length === 1 && branch.enum[0] === null);
}

function taggedName(branch: Schema): string | undefined {
  const keys = Object.keys(branch.properties ?? {});
  return branch.type === "object" && keys.length === 1 && branch.required?.length === 1 && branch.required[0] === keys[0]
    ? keys[0]
    : undefined;
}

export function classify(root: Schema, raw: Schema | boolean | undefined): Kind {
  const node = resolve(root, raw);
  const branches: Schema[] | undefined = node.oneOf ?? node.anyOf;
  // `anyOf: [{required: [a]}, {required: [b]}]` only constrains an object's own fields.
  if (Array.isArray(branches) && !(node.properties && (branches.every(isConstraint) || flatUnion(root, node)))) {
    const resolved = branches.map((branch) => resolve(root, branch));
    const values = resolved.filter((branch) => !isNull(branch));
    const nullable = values.length < resolved.length;
    if (values.every((branch) => constOf(branch) !== undefined || Array.isArray(branch.enum))) {
      return { kind: "select", nullable, options: unique(values.flatMap((branch) => enumOptions(branch)), (option) => option.value) };
    }
    if (values.length === 1 && nullable) {
      const inner = { ...values[0], ...pick(node, ["title", "description", "default"]) };
      const innerKind = classify(root, inner);
      if (innerKind.kind === "object") return { kind: "optional", schema: inner };
      if ("nullable" in innerKind) return { ...innerKind, nullable: true };
      return innerKind;
    }
    const variants = values.map((branch) => toVariant(root, branch));
    if (variants.every((variant): variant is Variant => variant !== null)) {
      return { kind: "tagged", variants: unique(variants, (variant) => variant.name), own: node.properties ? node : null };
    }
    return { kind: "raw" };
  }
  if (Array.isArray(node.enum)) return { kind: "select", nullable: node.enum.includes(null), options: unique(enumOptions(node), (option) => option.value) };
  const types = nonNullTypes(node);
  const nullable = Array.isArray(node.type) && node.type.includes("null");
  if (types.length === 1 && SCALARS.has(types[0])) return { kind: types[0], nullable } as Kind;
  // `string | [string]` and similar: edited as text, a stored non-string falls back to YAML.
  if (types.length > 1 && types.includes("string")) return { kind: "string", nullable };
  if (types.length === 1 && types[0] === "array" && node.items && typeof node.items === "object") {
    return { kind: "array", items: node.items };
  }
  if (types.length === 1 && types[0] === "object") {
    if (node.additionalProperties && typeof node.additionalProperties === "object" && !node.properties) {
      return { kind: "map", values: node.additionalProperties };
    }
    if (node.properties) return { kind: "object", schema: node };
  }
  if (types.length === 0 && node.properties) return { kind: "object", schema: node };
  // A unit struct (`{}` with no fields, e.g. `metrics`): nothing to edit.
  if (types.length === 1 && types[0] === "object" && !node.additionalProperties) return { kind: "object", schema: node };
  return { kind: "raw" };
}

/** A nested endpoint, edited as a `ref` to a named publisher (see `forceRefOnlyEndpoints`). */
export function isEndpointRef(root: Schema, node: Schema | undefined): boolean {
  const properties = resolve(root, node).properties;
  return Boolean(properties) && Object.keys(properties).length === 1 && "ref" in properties;
}

/** The publisher a `{ ref }` value names. */
export function refName(value: unknown): string {
  const ref = value && typeof value === "object" ? (value as Record<string, unknown>).ref : undefined;
  return typeof ref === "string" ? ref : "";
}

const TITLE_KEYS = ["name", "id", "if", "topic", "path", "url", "key"];

/** A list item's heading from its content: `amount > 100 → big_orders`, `users → customer`. */
export function itemTitle(item: unknown): string {
  if (!item || typeof item !== "object" || Array.isArray(item)) return "";
  const record = item as Record<string, unknown>;
  const text = (key: string) => (typeof record[key] === "string" ? (record[key] as string).trim() : "");
  const target = Object.values(record).map(refName).find(Boolean) ?? "";
  if (text("into")) return [target, text("into")].filter(Boolean).join(" → ");
  const head = TITLE_KEYS.map(text).find(Boolean) ?? "";
  return [head, target].filter(Boolean).join(" → ");
}

export type FlatUnion = { tag: string; optional: boolean; variants: Array<Option & { schema: Schema }> };

/** A flattened internally tagged enum (`mode: consume | subscribe`): its fields sit beside the object's own. */
export function flatUnion(root: Schema, node: Schema): FlatUnion | null {
  const branches = node.anyOf ?? node.oneOf;
  if (!node.properties || !Array.isArray(branches)) return null;
  let optional = false;
  const members: Schema[] = [];
  const collect = (list: unknown[]): boolean =>
    list.every((raw) => {
      const branch = resolve(root, raw as Schema);
      if (Object.keys(branch).length === 0) return (optional = true);
      const nested = branch.oneOf ?? branch.anyOf;
      if (Array.isArray(nested) && !branch.properties) return collect(nested);
      return Boolean(branch.properties) && members.push(branch) > 0;
    });
  if (!collect(branches) || members.length === 0) return null;
  const tagOf = (member: Schema, key: string) => constOf(resolve(root, member.properties[key]));
  const tag = Object.keys(members[0].properties).find((key) => members.every((member) => tagOf(member, key) !== undefined));
  if (!tag) return null;
  const variants = members.map((member) => {
    const value = tagOf(member, tag)!;
    return { value, label: member.title || humanize(value), description: shortDescription(member.description), schema: member };
  });
  return { tag, optional, variants };
}

/** Whether a stored value has the shape its widget edits; one that does not is edited as YAML instead. */
export function fits(kind: Kind, value: unknown): boolean {
  if (value === undefined || value === null) return true;
  const isMap = typeof value === "object" && !Array.isArray(value);
  switch (kind.kind) {
    case "string": return typeof value !== "object";
    case "integer": case "number": return typeof value === "number";
    case "boolean": return typeof value === "boolean";
    case "select": return kind.options.some((option) => option.value === value);
    case "array": return Array.isArray(value);
    case "map": return isMap;
    case "object": case "optional": return isMap;
    case "tagged": {
      const own = Object.keys(kind.own?.properties ?? {});
      const variant = variantOf(kind.variants, value, own);
      if (!variant || typeof value === "string") return Boolean(variant);
      return isMap && Object.keys(value).every((key) => key === variant.name || own.includes(key));
    }
    default: return true;
  }
}

function unique<T>(items: T[], key: (item: T) => string): T[] {
  const seen = new Set<string>();
  return items.filter((item) => !seen.has(key(item)) && Boolean(seen.add(key(item))));
}

function enumOptions(node: Schema): Option[] {
  const description = shortDescription(node.description);
  const single = constOf(node);
  if (single !== undefined) return [{ value: single, label: node.title || single, description }];
  return (node.enum ?? [])
    .filter((value: unknown) => typeof value === "string")
    .map((value: string) => ({ value, label: value, description: "" }));
}

function toVariant(root: Schema, branch: Schema): Variant | null {
  const single = constOf(branch);
  const description = shortDescription(branch.description);
  if (single !== undefined) return { name: single, label: branch.title || humanize(single), description, schema: null };
  const name = taggedName(branch);
  if (!name) return null;
  return { name, label: branch.title || humanize(name), description, schema: branch.properties[name] };
}

function pick(node: Schema, keys: string[]) {
  return Object.fromEntries(keys.filter((key) => node[key] !== undefined).map((key) => [key, node[key]]));
}

export function humanize(key: string): string {
  return String(key)
    .replace(/[_-]+/g, " ")
    .trim()
    .replace(/\b\w/g, (letter) => letter.toUpperCase());
}

/** The first paragraph of a doc comment: rustdoc examples and headings are not form help. */
export function shortDescription(description: unknown): string {
  const text = String(description ?? "");
  const cut = text.search(/\n\s*\n|\n#|```/);
  // Keep the line breaks of a bullet list; join soft-wrapped lines.
  return (cut >= 0 ? text.slice(0, cut) : text)
    .replace(/\n(?!\s*[-*] )/g, " ")
    .replace(/[ \t]+/g, " ")
    .trim();
}

/** Which variant of a tagged union a stored value is: a bare name or `{ name: {...} }`. */
export function variantOf(variants: Variant[], value: unknown, ownKeys: string[] = []): Variant | undefined {
  if (typeof value === "string") return variants.find((variant) => variant.name === value && !variant.schema)
    ?? variants.find((variant) => variant.name === value);
  if (!value || typeof value !== "object" || Array.isArray(value)) return undefined;
  const keys = Object.keys(value).filter((key) => !ownKeys.includes(key));
  return variants.find((variant) => keys.includes(variant.name));
}

/** A starting value for a newly picked type: required fields with their defaults. */
export function initialValue(root: Schema, raw: Schema | null | undefined): unknown {
  if (!raw) return undefined;
  const node = resolve(root, raw);
  if (node.default !== undefined) return structuredClone(node.default);
  if (node.type === "null") return null;
  const kind = classify(root, node);
  switch (kind.kind) {
    case "object": {
      const result: Record<string, unknown> = {};
      for (const key of node.required ?? []) {
        const value = initialValue(root, node.properties?.[key]);
        if (value !== undefined) result[key] = value;
      }
      return result;
    }
    case "string": return kind.nullable ? undefined : "";
    case "boolean": return kind.nullable ? undefined : false;
    case "select": return kind.nullable ? undefined : kind.options[0]?.value;
    case "array": return [];
    case "map": return {};
    case "tagged": {
      const first = kind.variants[0];
      if (!first) return undefined;
      return first.schema ? { [first.name]: initialValue(root, first.schema) ?? {} } : first.name;
    }
    default: return undefined;
  }
}

export function getPath(root: unknown, path: Path): any {
  let cursor: any = root;
  for (const segment of path) {
    if (cursor == null || typeof cursor !== "object") return undefined;
    cursor = cursor[segment];
  }
  return cursor;
}

export function setPath(root: Record<string, any>, path: Path, value: unknown): void {
  let cursor: any = root;
  path.slice(0, -1).forEach((segment, index) => {
    if (cursor[segment] == null || typeof cursor[segment] !== "object") {
      cursor[segment] = typeof path[index + 1] === "number" ? [] : {};
    }
    cursor = cursor[segment];
  });
  const last = path[path.length - 1];
  if (value === undefined) {
    if (Array.isArray(cursor) && typeof last === "number") cursor.splice(last, 1);
    else delete cursor[last];
  } else {
    cursor[last] = value;
  }
}

const PRIORITY = ["input", "output", "name", "title", "type", "enabled", "active", "url", "brokers", "username",
  "password", "topic", "group", "path", "key", "value", "required", "routes", "endpoint"];

export function orderedKeys(properties: Record<string, unknown>): string[] {
  const rank = (key: string) => (key === "middlewares" ? 1000 : PRIORITY.includes(key) ? PRIORITY.indexOf(key) : 100);
  return Object.keys(properties)
    .map((key, index) => ({ key, index }))
    .sort((a, b) => rank(a.key) - rank(b.key) || a.index - b.index)
    .map(({ key }) => key);
}

export function isVisible(node: Schema, mode: FormMode): boolean {
  if (node.hidden === true) return false;
  const description = String(node.description ?? "");
  if (mode === "publisher" && /\(Consumer only\)/i.test(description)) return false;
  if (mode === "consumer" && /\(Publisher only\)/i.test(description)) return false;
  return true;
}
