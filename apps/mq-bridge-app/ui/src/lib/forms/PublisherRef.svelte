<script lang="ts">
  interface Props {
    id: string;
    value: string;
    suggestions: string[];
    onChange: (name: string) => void;
    label?: string;
  }

  let { id, value, suggestions, onChange, label }: Props = $props();
</script>

<input
  {id}
  class="field-input mqb-publisher-ref"
  type="text"
  spellcheck="false"
  placeholder="Publisher name"
  aria-label={label}
  {value}
  list={suggestions.length > 0 ? `${id}-publishers` : undefined}
  oninput={(event) => onChange(event.currentTarget.value.trim())}
/>
{#if suggestions.length > 0}
  <datalist id={`${id}-publishers`}>
    {#each suggestions as suggestion (suggestion)}
      <option value={suggestion}></option>
    {/each}
  </datalist>
{/if}
