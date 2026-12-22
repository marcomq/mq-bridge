<script lang="ts">
  import ArrayField from "./ArrayField.svelte";
  import BasicAuthEditor from "./BasicAuthEditor.svelte";
  import FieldGroup from "./FieldGroup.svelte";
  import FormField from "./FormField.svelte";
  import HeadersEditor from "./HeadersEditor.svelte";
  import PublisherRef from "./PublisherRef.svelte";
  import SchemaObject from "./SchemaObject.svelte";
  import TaggedUnion from "./TaggedUnion.svelte";
  import YamlField from "./YamlField.svelte";
  import { pickFilePath } from "../desktop-file-dialog";
  import { defaultPasswordFieldVisibility } from "./password-field-visibility";
  import { classify, fits, humanize, initialValue, isEndpointRef, refName, resolve, shortDescription, type Path, type Schema } from "./schema-model";
  import type { FormState } from "./schema-form.svelte";

  interface Props {
    form: FormState;
    node: Schema;
    name: string;
    path: Path;
    required?: boolean;
    /** Endpoint type this field belongs to, e.g. `file`. */
    tag?: string;
    /** Render an object's fields without its own frame (a union branch). */
    bare?: boolean;
    /** For an endpoint branch: the fields shown before "Show advanced options". */
    basic?: readonly string[];
  }

  let { form, node, name, path, required = false, tag, bare = false, basic }: Props = $props();

  const resolved = $derived(resolve(form.schema, node));
  const kind = $derived(classify(form.schema, node));
  const label = $derived(resolved.title === "" ? "" : resolved.title || humanize(name));
  const description = $derived(shortDescription(resolved.description));
  const value = $derived(form.get(path));
  const mismatch = $derived(!fits(kind, value));
  const id = $derived(["root", ...path].join("."));
  const fieldName = $derived(path.map(String).join("."));
  const placeholder = $derived(
    resolved.default !== undefined && typeof resolved.default !== "object" ? String(resolved.default) : "",
  );
  const isEndpoint = $derived(typeof node?.$ref === "string" && node.$ref.endsWith("/Endpoint"));
  const isPassword = $derived(resolved.format === "password");
  const isFilePath = $derived(tag === "file" && name === "path" && form.options.isDesktop === true);
  const isRef = $derived((kind.kind === "object" || kind.kind === "optional") && isEndpointRef(form.schema, kind.schema));
  const suggestions = $derived(name === "ref" || isRef ? (form.options.publisherIds?.() ?? []) : []);
  let passwordVisible = $state<boolean | null>(null);

  function setText(text: string, nullable: boolean) {
    form.set(path, text === "" && (nullable || !required) ? undefined : text);
  }

  function setNumber(text: string) {
    const parsed = Number(text);
    form.set(path, text.trim() === "" || Number.isNaN(parsed) ? undefined : parsed);
  }

  function toRows(map: unknown) {
    return Object.entries(map && typeof map === "object" ? (map as Record<string, unknown>) : {})
      .sort(([a], [b]) => a.localeCompare(b))
      .map(([key, entry]) => ({
        key,
        originalKey: key,
        value: typeof entry === "string" ? entry : String((entry as Record<string, unknown> | null)?.path ?? entry ?? ""),
      }));
  }

  function setMap(rows: Array<{ key: string; value: string; originalKey?: unknown }>, keepRules: boolean) {
    const previous = (value ?? {}) as Record<string, unknown>;
    const next = Object.fromEntries(
      rows
        .filter((row) => row.key.trim().length > 0)
        .map((row) => {
          const rule = keepRules ? previous[String(row.originalKey ?? row.key.trim())] : undefined;
          return [
            row.key.trim(),
            rule && typeof rule === "object" && !Array.isArray(rule) ? { ...rule, path: row.value } : row.value,
          ];
        }),
    );
    // An added blank row changes nothing yet; writing anyway would reset the editor's rows.
    if (JSON.stringify(next) !== JSON.stringify(value ?? {})) form.set(path, next);
  }

  async function browse() {
    const selected = await pickFilePath(form.options.mode === "consumer" ? "open" : "save", String(value ?? ""));
    if (selected !== null) form.set(path, selected);
  }

  function setFilter(expression: string, onError: string) {
    const isMap = value && typeof value === "object";
    form.set(path, isMap || onError !== "fail" ? { expression, on_error: onError } : expression);
  }

  const filterValue = $derived(
    value && typeof value === "object" ? (value as Record<string, string>) : { expression: String(value ?? ""), on_error: "fail" },
  );
</script>

{#if name === "basic_auth"}
  <BasicAuthEditor
    username={String(Array.isArray(value) ? (value[0] ?? "") : "")}
    password={String(Array.isArray(value) ? (value[1] ?? "") : "")}
    onChange={({ username, password }) =>
      form.set(path, username.trim() || password.trim() ? [username, password] : undefined)}
  />
{:else if name === "custom_headers" || name === "env_vars"}
  <HeadersEditor
    {description}
    rows={toRows(value)}
    onChange={(rows) => setMap(rows, false)}
    {...name === "env_vars"
      ? {
          title: "Environment Variables",
          sectionLabel: "",
          keyPlaceholder: "Variable name",
          valuePlaceholder: "Value",
          addLabel: "Add Variable",
          emptyLabel: "No environment variables defined.",
        }
      : { title: resolved.title || "Custom Headers" }}
  />
{:else if name === "mapping" && kind.kind === "map"}
  <HeadersEditor
    title="Mapping"
    sectionLabel=""
    {description}
    rows={toRows(value)}
    keyPlaceholder="Output field"
    valuePlaceholder="Source path"
    addLabel="Add Mapping"
    emptyLabel="No mappings defined."
    onChange={(rows) => setMap(rows, true)}
  />
{:else if name === "filter" && kind.kind === "raw"}
  <FieldGroup {label} {description}>
    <FormField label="Expression" labelFor={`${id}.expression`} required>
      <input
        id={`${id}.expression`}
        class="field-input"
        type="text"
        spellcheck="false"
        placeholder="amount > 100"
        value={filterValue.expression ?? ""}
        oninput={(event) => setFilter(event.currentTarget.value, filterValue.on_error ?? "fail")}
      />
    </FormField>
    <FormField label="On Error" labelFor={`${id}.on_error`}>
      <select
        id={`${id}.on_error`}
        class="field-input"
        value={filterValue.on_error === "drop" ? "drop" : "fail"}
        onchange={(event) => setFilter(filterValue.expression ?? "", event.currentTarget.value)}
      >
        <option value="fail">fail</option>
        <option value="drop">drop</option>
      </select>
    </FormField>
  </FieldGroup>
{:else if name === "tls" && (kind.kind === "optional" || kind.kind === "object") && resolve(form.schema, kind.schema).properties?.required}
  {const tlsSchema = $derived(resolve(form.schema, kind.schema))}
  {const enabled = $derived(Boolean(value?.required))}
  <FieldGroup description={shortDescription(tlsSchema.properties.required.description) || description}>
    {#snippet title()}
      <label class="mqb-group-toggle ui_tls">
        <input
          id={`${id}.required`}
          class="wa-checkbox"
          type="checkbox"
          checked={enabled}
          onchange={(event) => form.set([...path, "required"], event.currentTarget.checked)}
        />
        <span class="mqb-group-title">{label}</span>
      </label>
    {/snippet}
    {#if enabled}
      <SchemaObject {form} schema={tlsSchema} {path} hidden={["required"]} />
    {/if}
  </FieldGroup>
{:else if isRef}
  <FormField label={bare ? "Publisher" : humanize(name)} {description} labelFor={id} required={required && kind.kind !== "optional"}>
    <PublisherRef
      {id}
      value={refName(value)}
      {suggestions}
      onChange={(target) => form.set(path, target ? { ref: target } : kind.kind === "optional" ? undefined : { ref: "" })}
    />
  </FormField>
{:else if mismatch}
  <YamlField {form} {path} {label} {description} {id} />
{:else if kind.kind === "tagged"}
  <TaggedUnion {form} {kind} {path} {label} {description} {required} endpoint={isEndpoint} />
{:else if kind.kind === "object"}
  {#if bare || resolved["wa-no-label"]}
    <SchemaObject {form} schema={resolve(form.schema, kind.schema)} {path} {tag} {basic} />
  {:else}
    <FieldGroup {label} {description}>
      <SchemaObject {form} schema={resolve(form.schema, kind.schema)} {path} {tag} />
    </FieldGroup>
  {/if}
{:else if kind.kind === "optional"}
  {const enabled = $derived(value !== undefined && value !== null)}
  <FieldGroup {description}>
    {#snippet title()}
      <label class="mqb-group-toggle">
        <input
          id={`${id}.enabled`}
          class="wa-checkbox"
          type="checkbox"
          checked={enabled}
          onchange={(event) =>
            form.set(path, event.currentTarget.checked ? (initialValue(form.schema, kind.schema) ?? {}) : undefined)}
        />
        <span class="mqb-group-title">{label}</span>
      </label>
    {/snippet}
    {#if enabled}
      <SchemaObject {form} schema={resolve(form.schema, kind.schema)} {path} {tag} />
    {/if}
  </FieldGroup>
{:else if kind.kind === "array"}
  <ArrayField {form} items={kind.items} {path} {name} {label} {description} {id} />
{:else if kind.kind === "map"}
  <ArrayField {form} items={kind.values} {path} {name} {label} {description} {id} map />
{:else if kind.kind === "boolean"}
  <FormField {label} {description} labelFor={id}>
    <input
      {id}
      name={fieldName}
      class="wa-checkbox"
      type="checkbox"
      checked={Boolean(value ?? resolved.default)}
      onchange={(event) => form.set(path, event.currentTarget.checked)}
    />
  </FormField>
{:else if kind.kind === "select"}
  {const chosen = $derived(kind.options.find((option) => option.value === (value ?? resolved.default)))}
  <FormField {label} description={chosen?.description || description} labelFor={id} {required}>
    <select
      {id}
      name={fieldName}
      class="field-input"
      value={value ?? resolved.default ?? ""}
      onchange={(event) => form.set(path, event.currentTarget.value === "" ? undefined : event.currentTarget.value)}
    >
      {#if kind.nullable || !required || value === undefined}
        <option value="">—</option>
      {/if}
      {#each kind.options as option (option.value)}
        <option value={option.value} title={option.description}>{option.label}</option>
      {/each}
    </select>
  </FormField>
{:else if kind.kind === "integer" || kind.kind === "number"}
  <FormField {label} {description} labelFor={id} {required}>
    <input
      {id}
      name={fieldName}
      class="field-input"
      type="number"
      step={kind.kind === "integer" ? 1 : "any"}
      min={resolved.minimum}
      max={resolved.maximum}
      {placeholder}
      value={value ?? ""}
      oninput={(event) => setNumber(event.currentTarget.value)}
    />
  </FormField>
{:else if kind.kind === "string" && (value === undefined || value === null || typeof value !== "object")}
  {const nullable = $derived(kind.nullable)}
  <FormField {label} {description} labelFor={id} {required} wrapperClass={isFilePath ? "mqb-file-path-field" : ""}>
    {#if name === "description"}
      <textarea {id} name={fieldName} class="field-input" rows="3" value={value ?? ""}
        oninput={(event) => setText(event.currentTarget.value, nullable)}></textarea>
    {:else if isPassword}
      {const visible = $derived(passwordVisible ?? defaultPasswordFieldVisibility(fieldName, String(value ?? "")))}
      <div class="mqb-password-field">
        <input
          {id}
          name={fieldName}
          class="field-input"
          type={visible ? "text" : "password"}
          autocomplete="current-password"
          value={value ?? ""}
          oninput={(event) => setText(event.currentTarget.value, nullable)}
        />
        <button
          type="button"
          class="wa-native-button wa-native-button--neutral mqb-password-field__toggle"
          aria-pressed={visible}
          aria-label={visible ? "Mask sensitive value" : "Show sensitive value"}
          onclick={() => (passwordVisible = !visible)}
        >
          {visible ? "Hide" : "Show"}
        </button>
      </div>
    {:else}
      <div class={isFilePath ? "mqb-file-path-control" : "mqb-text-control"}>
        <input
          {id}
          name={fieldName}
          class="field-input"
          type="text"
          spellcheck="false"
          {placeholder}
          value={value ?? ""}
          list={suggestions.length > 0 ? `${id}-suggestions` : undefined}
          oninput={(event) => setText(event.currentTarget.value, nullable)}
        />
        {#if isFilePath}
          <button
            type="button"
            class="wa-native-button wa-native-button--neutral mqb-file-path-browse"
            title={form.options.mode === "consumer" ? "Select an input file" : "Select an output file"}
            aria-label={form.options.mode === "consumer" ? "Select an input file" : "Select an output file"}
            onclick={browse}
          >
            Browse…
          </button>
        {/if}
      </div>
      {#if suggestions.length > 0}
        <datalist id={`${id}-suggestions`}>
          {#each suggestions as suggestion (suggestion)}
            <option value={suggestion}></option>
          {/each}
        </datalist>
      {/if}
    {/if}
  </FormField>
{:else}
  <YamlField {form} {path} {label} {description} {id} objectOnly={name === "schema"} />
{/if}

<style>
  .mqb-password-field,
  .mqb-file-path-control {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto;
    gap: 0.5rem;
    align-items: center;
  }

  .mqb-password-field__toggle,
  .mqb-file-path-browse {
    white-space: nowrap;
  }
</style>
