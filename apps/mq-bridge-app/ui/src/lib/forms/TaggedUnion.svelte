<script lang="ts">
  import FormField from "./FormField.svelte";
  import SchemaField from "./SchemaField.svelte";
  import SchemaObject from "./SchemaObject.svelte";
  import { BASIC_ENDPOINT_FIELDS, CONSUMER_TYPE_OPTIONS, PUBLISHER_TYPE_OPTIONS, formatEndpointTypeLabel } from "../endpoint-metadata";
  import { initialValue, variantOf, type Kind, type Path, type Variant } from "./schema-model";
  import type { FormState } from "./schema-form.svelte";

  interface Props {
    form: FormState;
    kind: Extract<Kind, { kind: "tagged" }>;
    path: Path;
    label: string;
    description?: string;
    required?: boolean;
    /** An endpoint: offer the types of this form's direction, show basic fields first. */
    endpoint?: boolean;
  }

  let { form, kind, path, label, description = "", required = false, endpoint = false }: Props = $props();

  const ownKeys = $derived(Object.keys(kind.own?.properties ?? {}));
  const value = $derived(form.get(path));
  const current = $derived(variantOf(kind.variants, value, ownKeys));
  const id = $derived(["root", ...path].join("."));
  const choices = $derived.by(() => {
    const allowed = endpoint && form.options.mode === "publisher" ? PUBLISHER_TYPE_OPTIONS
      : endpoint && form.options.mode === "consumer" ? CONSUMER_TYPE_OPTIONS
      : [];
    if (allowed.length === 0) return kind.variants;
    return kind.variants.filter((variant) => allowed.includes(variant.name) || variant.name === current?.name);
  });

  function choose(name: string) {
    const variant: Variant | undefined = kind.variants.find((candidate) => candidate.name === name);
    const kept = kind.own && value && typeof value === "object"
      ? Object.fromEntries(Object.entries(value).filter(([key]) => ownKeys.includes(key)))
      : {};
    if (!variant) {
      form.set(path, kind.own ? kept : undefined);
    } else if (!variant.schema) {
      form.set(path, kind.own ? { ...kept, [variant.name]: null } : variant.name);
    } else {
      form.set(path, { ...kept, [variant.name]: initialValue(form.schema, variant.schema) ?? {} });
    }
  }
</script>

<div class="mqb-tagged-union">
  <FormField label={label || "Type"} description={current?.description || description} labelFor={id} {required}>
    <select {id} class="field-input" value={current?.name ?? ""} onchange={(event) => choose(event.currentTarget.value)}>
      {#if !current || !required}
        <option value="">—</option>
      {/if}
      {#each choices as variant (variant.name)}
        <option value={variant.name} title={variant.description}>{endpoint ? formatEndpointTypeLabel(variant.name) : variant.label}</option>
      {/each}
    </select>
  </FormField>

  {#if current?.schema}
    {#key current.name}
      <SchemaField
        {form}
        node={current.schema}
        name={current.name}
        path={[...path, current.name]}
        tag={current.name}
        basic={endpoint ? BASIC_ENDPOINT_FIELDS[current.name] : undefined}
        bare
      />
    {/key}
  {/if}

  {#if kind.own}
    <SchemaObject {form} schema={kind.own} {path} hidden={kind.variants.map((variant) => variant.name)} />
  {/if}
</div>
