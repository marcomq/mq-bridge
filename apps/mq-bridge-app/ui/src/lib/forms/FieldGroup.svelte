<script lang="ts">
  import type { Snippet } from "svelte";

  interface Props {
    label?: string;
    description?: string;
    /** Replaces the plain title, e.g. with an enabling checkbox. */
    title?: Snippet;
    actions?: Snippet;
    children?: Snippet;
    id?: string;
  }

  let { label = "", description = "", title, actions, children, id }: Props = $props();
</script>

<section class="mqb-group" {id}>
  {#if title || label || actions}
    <div class="mqb-group-head">
      {#if title}{@render title()}{:else}<span class="mqb-group-title">{label}</span>{/if}
      {#if actions}<div class="mqb-group-actions">{@render actions()}</div>{/if}
    </div>
  {/if}
  {#if description}<p class="mqb-group-description">{description}</p>{/if}
  {#if children}
    <div class="mqb-group-body">{@render children()}</div>
  {/if}
</section>
