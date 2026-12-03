<script lang="ts">
  import type { Snippet } from "svelte";

  interface Props {
    label: string;
    description?: string;
    labelFor?: string;
    wrapperClass?: string;
    required?: boolean;
    children?: Snippet;
  }

  let {
    label,
    description = "",
    labelFor,
    wrapperClass = "",
    required = false,
    children,
  }: Props = $props();
</script>

<div class={`wa-form-row mqb-form-row ${wrapperClass}`.trim()}>
  <label class="wa-form-label mqb-form-label" for={labelFor}>
    <span>{label}</span>
    {#if required}
      <span class="mqb-form-required">*</span>
    {/if}
  </label>
  <div class="wa-form-col mqb-form-col">
    {@render children?.()}
    {#if description}
      <div class="form-description mqb-form-description">{description}</div>
    {/if}
  </div>
</div>
