<script lang="ts">
  import FormField from "./FormField.svelte";
  import SchemaField from "./SchemaField.svelte";
  import SchemaObject from "./SchemaObject.svelte";
  import { flatUnion, humanize, initialValue, isVisible, orderedKeys, resolve, type Path, type Schema } from "./schema-model";
  import type { FormState } from "./schema-form.svelte";

  interface Props {
    form: FormState;
    schema: Schema;
    path: Path;
    hidden?: string[];
    /** Keys behind the advanced toggle; ignored when `basic` is given. */
    advanced?: string[];
    /** The only keys shown before the advanced toggle. */
    basic?: readonly string[];
    tag?: string;
  }

  let { form, schema, path, hidden = [], advanced = [], basic, tag }: Props = $props();

  const properties = $derived((schema.properties ?? {}) as Record<string, Schema>);
  const required = $derived(new Set<string>(schema.required ?? []));
  const flat = $derived(flatUnion(form.schema, schema));
  const flatValue = $derived(flat ? form.get([...path, flat.tag]) : undefined);
  const flatCurrent = $derived(flat?.variants.find((variant) => variant.value === flatValue));
  const flatId = $derived(["root", ...path, flat?.tag ?? ""].join("."));
  const keys = $derived(
    orderedKeys(properties).filter(
      (key) => !hidden.includes(key) && isVisible(resolve(form.schema, properties[key]), form.options.mode),
    ),
  );
  const isAdvanced = (key: string) => (basic ? !basic.includes(key) : advanced.includes(key));
  const shown = $derived(keys.filter((key) => !isAdvanced(key)));
  const extra = $derived(keys.filter(isAdvanced));
  const flatIsAdvanced = $derived(flat ? isAdvanced(flat.tag) : false);
  const extraCount = $derived(extra.length + (flat && flatIsAdvanced ? 1 : 0));
  let expanded = $state(false);

  function chooseFlat(next: string) {
    if (!flat) return;
    const current = (form.get(path) ?? {}) as Record<string, unknown>;
    const owned = new Set(flat.variants.flatMap((variant) => Object.keys(variant.schema.properties)));
    const kept = Object.fromEntries(Object.entries(current).filter(([key]) => !owned.has(key)));
    const variant = flat.variants.find((candidate) => candidate.value === next);
    const start = variant ? (initialValue(form.schema, variant.schema) as Record<string, unknown>) : {};
    form.set(path, variant ? { ...kept, ...start, [flat.tag]: next } : kept);
  }
</script>

{#snippet flatFields()}
  {#if flat}
    <FormField label={humanize(flat.tag)} description={flatCurrent?.description} labelFor={flatId}>
      <select id={flatId} class="field-input" value={flatCurrent?.value ?? ""} onchange={(event) => chooseFlat(event.currentTarget.value)}>
        {#if flat.optional || !flatCurrent}
          <option value="">—</option>
        {/if}
        {#each flat.variants as variant (variant.value)}
          <option value={variant.value} title={variant.description}>{variant.label}</option>
        {/each}
      </select>
    </FormField>
    {#if flatCurrent}
      <SchemaObject {form} schema={flatCurrent.schema} {path} hidden={[flat.tag]} {tag} />
    {/if}
  {/if}
{/snippet}

{#if keys.length > 0 || flat}
<div class="mqb-form-block">
  {#each shown as key (key)}
    <SchemaField {form} node={properties[key]} name={key} path={[...path, key]} required={required.has(key)} {tag} />
  {/each}
  {#if !flatIsAdvanced}{@render flatFields()}{/if}

  {#if extraCount > 0}
    <button type="button" class="mqb-link-button mqb-form-toggle" aria-expanded={expanded} onclick={() => (expanded = !expanded)}>
      <span class="mqb-disclosure" aria-hidden="true">{expanded ? "▾" : "▸"}</span>
      {expanded ? "Hide advanced options" : `Show advanced options (${extraCount})`}
    </button>
    {#if expanded}
      <div class="form-advanced-block mqb-form-advanced-block">
        {#each extra as key (key)}
          <SchemaField {form} node={properties[key]} name={key} path={[...path, key]} required={required.has(key)} {tag} />
        {/each}
        {#if flatIsAdvanced}{@render flatFields()}{/if}
      </div>
    {/if}
  {/if}
</div>
{/if}
