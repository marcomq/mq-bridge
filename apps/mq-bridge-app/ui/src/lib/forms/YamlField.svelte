<script lang="ts">
  import { parse, stringify } from "yaml";
  import FormField from "./FormField.svelte";
  import type { Path } from "./schema-model";
  import type { FormState } from "./schema-form.svelte";

  interface Props {
    form: FormState;
    path: Path;
    label: string;
    description?: string;
    id: string;
    /** Store only a mapping, e.g. an inline JSON Schema. */
    objectOnly?: boolean;
  }

  let { form, path, label, description = "", id, objectOnly = false }: Props = $props();

  const value = $derived(form.get(path));
  const text = $derived(value === undefined ? "" : stringify(value).trimEnd());
  let error = $state("");

  function commit(raw: string) {
    error = "";
    if (raw.trim() === "") {
      form.set(path, undefined);
      return;
    }
    try {
      const parsed = parse(raw);
      if (objectOnly && (!parsed || typeof parsed !== "object" || Array.isArray(parsed))) {
        error = "This must be a mapping (a JSON or YAML object).";
        return;
      }
      form.set(path, parsed);
    } catch (parseError) {
      error = `Invalid YAML: ${(parseError as Error).message}`;
    }
  }
</script>

<FormField {label} {description} labelFor={id}>
  <textarea
    {id}
    class={error ? "field-input mqb-yaml-field mqb-json-invalid" : "field-input mqb-yaml-field"}
    rows={Math.min(12, Math.max(3, text.split("\n").length + 1))}
    spellcheck="false"
    placeholder="YAML"
    value={text}
    onchange={(event) => commit(event.currentTarget.value)}
  ></textarea>
  {#if error}<div class="mqb-json-error">{error}</div>{/if}
</FormField>

<style>
  .mqb-yaml-field {
    font-family: var(--font);
  }
</style>
