<script lang="ts">
  import SchemaObject from "./SchemaObject.svelte";
  import type { FormState } from "./schema-form.svelte";

  let { form }: { form: FormState } = $props();
</script>

{#key form.generation}
  <div class="mqb-schema-form">
    <SchemaObject
      {form}
      schema={form.schema}
      path={[]}
      hidden={form.options.hiddenKeys ?? []}
      advanced={form.options.advancedKeys ?? []}
    />
  </div>
{/key}
