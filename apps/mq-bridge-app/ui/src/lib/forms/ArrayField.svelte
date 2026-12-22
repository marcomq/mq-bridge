<script lang="ts">
  import FieldGroup from "./FieldGroup.svelte";
  import FormField from "./FormField.svelte";
  import HeadersEditor from "./HeadersEditor.svelte";
  import PublisherRef from "./PublisherRef.svelte";
  import SchemaField from "./SchemaField.svelte";
  import SchemaObject from "./SchemaObject.svelte";
  import YamlField from "./YamlField.svelte";
  import { classify, humanize, initialValue, isEndpointRef, itemTitle, refName, resolve, variantOf, type Path, type Schema } from "./schema-model";
  import type { FormState } from "./schema-form.svelte";

  interface Props {
    form: FormState;
    /** The schema of one item, or of one value when `map` is set. */
    items: Schema;
    path: Path;
    name: string;
    label: string;
    description?: string;
    id: string;
    /** A string-keyed map (`additionalProperties`) instead of a list. */
    map?: boolean;
  }

  let { form, items, path, name, label, description = "", id, map = false }: Props = $props();

  const itemKind = $derived(classify(form.schema, items));
  const value = $derived(form.get(path));
  const list = $derived(Array.isArray(value) ? value : []);
  const entries = $derived(value && typeof value === "object" && !Array.isArray(value) ? Object.keys(value) : []);
  const singular = $derived(name === "middlewares" ? "Middleware" : "Item");
  const scalar = $derived(["string", "integer", "number"].includes(itemKind.kind));
  const refs = $derived(itemKind.kind === "object" && isEndpointRef(form.schema, items));
  const publishers = $derived(refs ? (form.options.publisherIds?.() ?? []) : []);

  function parseScalar(text: string) {
    if (itemKind.kind === "string") return text;
    const parsed = Number(text);
    return text.trim() === "" || Number.isNaN(parsed) ? undefined : parsed;
  }

  function add(next: unknown) {
    form.set(path, [...list, next]);
  }

  function remove(index: number) {
    form.set(path, list.filter((_, position) => position !== index));
  }

  function renameEntry(from: string, to: string) {
    const key = to.trim();
    if (!key || key === from || entries.includes(key)) return;
    const source = value as Record<string, unknown>;
    form.set(path, Object.fromEntries(entries.map((entry) => [entry === from ? key : entry, source[entry]])));
  }

  function removeEntry(key: string) {
    form.set(path, Object.fromEntries(entries.filter((entry) => entry !== key).map((entry) => [entry, value[entry]])));
  }

  function addEntry() {
    let index = entries.length + 1;
    while (entries.includes(`key_${index}`)) index += 1;
    form.set(path, { ...(value ?? {}), [`key_${index}`]: initialValue(form.schema, items) ?? {} });
  }
</script>

{#if map && itemKind.kind === "string"}
  <HeadersEditor
    title={label}
    sectionLabel=""
    {description}
    keyPlaceholder="Key"
    valuePlaceholder="Value"
    addLabel="Add Entry"
    emptyLabel="No entries defined."
    rows={entries.map((key) => ({ key, value: String(value[key] ?? "") }))}
    onChange={(rows) => {
      const next = Object.fromEntries(rows.filter((row) => row.key.trim()).map((row) => [row.key.trim(), row.value]));
      if (JSON.stringify(next) !== JSON.stringify(value ?? {})) form.set(path, next);
    }}
  />
{:else if map && itemKind.kind === "object"}
  <FieldGroup {label} {description}>
    <div id={`${id}-items`} class="mqb-array-items">
      {#each entries as key (key)}
        <FieldGroup>
          {#snippet title()}
            <input
              class="field-input mqb-entry-key"
              type="text"
              aria-label="Key"
              value={key}
              onchange={(event) => renameEntry(key, event.currentTarget.value)}
            />
          {/snippet}
          {#snippet actions()}{@render removeButton(() => removeEntry(key), "Delete")}{/snippet}
          {#if refs}
            <PublisherRef
              id={`${id}.${key}`}
              label={`${key} publisher`}
              value={refName(value[key])}
              suggestions={publishers}
              onChange={(target) => form.set([...path, key], { ref: target })}
            />
          {:else}
            <SchemaObject {form} schema={resolve(form.schema, items)} path={[...path, key]} />
          {/if}
        </FieldGroup>
      {/each}
    </div>
    <button type="button" class="wa-native-button wa-native-button--neutral mqb-array-add" onclick={addEntry}>Add Entry</button>
  </FieldGroup>
{:else if !map && refs}
  <FormField {label} {description} labelFor={`${id}.0`}>
    <div id={`${id}-items`} class="mqb-array-items mqb-scalar-list">
      {#each list as item, index (index)}
        <div class="mqb-scalar-item">
          <PublisherRef
            id={`${id}.${index}`}
            label={`${label} ${index + 1}`}
            value={refName(item)}
            suggestions={publishers}
            onChange={(target) => form.set([...path, index], { ref: target })}
          />
          {@render removeButton(() => remove(index), "Remove")}
        </div>
      {/each}
      <button type="button" class="wa-native-button wa-native-button--neutral mqb-array-add" onclick={() => add({ ref: "" })}>
        Add Publisher
      </button>
    </div>
  </FormField>
{:else if !map && scalar}
  <FormField {label} {description} labelFor={`${id}.0`}>
    <div id={`${id}-items`} class="mqb-array-items mqb-scalar-list">
      {#each list as item, index (index)}
        <div class="mqb-scalar-item">
          <input
            id={`${id}.${index}`}
            class="field-input"
            type={itemKind.kind === "string" ? "text" : "number"}
            aria-label={`${label} ${index + 1}`}
            value={item ?? ""}
            oninput={(event) => {
              const parsed = parseScalar(event.currentTarget.value);
              // An empty or half-typed number keeps the last valid one rather than storing text.
              if (parsed !== undefined) form.set([...path, index], parsed);
            }}
          />
          {@render removeButton(() => remove(index), "Remove")}
        </div>
      {/each}
      <button
        type="button"
        class="wa-native-button wa-native-button--neutral mqb-array-add"
        onclick={() => add(itemKind.kind === "string" ? "" : 0)}
      >
        Add
      </button>
    </div>
  </FormField>
{:else if !map && (itemKind.kind === "tagged" || itemKind.kind === "object")}
  <FieldGroup {label} {description}>
    <div id={`${id}-items`} class="mqb-array-items">
      {#each list as item, index (index)}
        {#if itemKind.kind === "tagged"}
          {const variant = $derived(variantOf(itemKind.variants, item))}
          <FieldGroup label={variant?.label ?? `${singular} ${index + 1}`} description={variant?.description}>
            {#snippet actions()}{@render removeButton(() => remove(index), "Remove")}{/snippet}
            {#if variant?.schema}
              <SchemaField {form} node={variant.schema} name={variant.name} path={[...path, index, variant.name]} tag={variant.name} bare />
            {:else if !variant}
              <YamlField {form} path={[...path, index]} label="Value" id={`${id}.${index}`} />
            {/if}
          </FieldGroup>
        {:else}
          <FieldGroup label={itemTitle(item) || `${humanize(singular)} ${index + 1}`}>
            {#snippet actions()}{@render removeButton(() => remove(index), "Remove")}{/snippet}
            <SchemaObject {form} schema={resolve(form.schema, items)} path={[...path, index]} />
          </FieldGroup>
        {/if}
      {/each}
    </div>

    {#if itemKind.kind === "tagged"}
      <select
        class="field-input mqb-array-add js-array-type-select"
        aria-label={`Add ${singular}`}
        value=""
        onchange={(event) => {
          const chosen = itemKind.variants.find((variant) => variant.name === event.currentTarget.value);
          event.currentTarget.value = "";
          if (chosen) add(chosen.schema ? { [chosen.name]: initialValue(form.schema, chosen.schema) ?? {} } : chosen.name);
        }}
      >
        <option value="">Add {singular}</option>
        {#each itemKind.variants as variant (variant.name)}
          <option value={variant.name} title={variant.description}>{variant.label}</option>
        {/each}
      </select>
    {:else}
      <button
        type="button"
        class="wa-native-button wa-native-button--neutral mqb-array-add"
        onclick={() => add(initialValue(form.schema, items) ?? {})}
      >
        Add {singular}
      </button>
    {/if}
  </FieldGroup>
{:else}
  <YamlField {form} {path} {label} {description} {id} />
{/if}

{#snippet removeButton(onclick: () => void, text: string)}
  <button type="button" class="mqb-link-button mqb-link-button--danger mqb-array-item-delete" {onclick}>{text}</button>
{/snippet}
