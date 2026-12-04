<script lang="ts">
  import { saveWorkspace } from "../bootstrap";
  import { workspaceDirtyStore, workspaceSavingStore } from "../lib/stores";

  const idleLabel = "Save workspace";
  const dirtyLabel = "Save changes";

  const isMac = typeof navigator !== "undefined" && /Mac|iPhone|iPad/.test(navigator.platform);
  const shortcut = isMac ? "⌘S" : "Ctrl+S";

  function save() {
    void saveWorkspace(document.getElementById("workspace-save-button"));
  }

  function handleClick(event: MouseEvent) {
    void saveWorkspace(event.currentTarget as HTMLElement);
  }

  function handleKeydown(event: KeyboardEvent) {
    if (event.key?.toLowerCase() !== "s" || !(event.metaKey || event.ctrlKey) || event.altKey || event.shiftKey) return;
    event.preventDefault();
    // YAML fields and key renames commit on `change`, which a click fires by blurring; a shortcut does not.
    (document.activeElement as HTMLElement | null)?.blur?.();
    if (!$workspaceSavingStore) save();
  }
</script>

<svelte:window onkeydown={handleKeydown} />

<button
  id="workspace-save-button"
  type="button"
  class:dirty={$workspaceDirtyStore}
  class="header-save-button"
  data-icon-only="true"
  disabled={$workspaceSavingStore}
  title={`${$workspaceDirtyStore ? dirtyLabel : idleLabel} (${shortcut})`}
  aria-label={$workspaceDirtyStore ? dirtyLabel : idleLabel}
  onclick={handleClick}
>
  <svg class="save-icon" viewBox="0 0 16 16" width="24" height="18" aria-hidden="true">
  
  <path
    fill="currentColor"
    d="
      M13.9 4.6 11.4 2.1
      C11.3 2.1 11.1 2 11 2H3
      C2.4 2 2 2.4 2 3v10
      c0 .6.4 1 1 1h10
      c.6 0 1-.4 1-1V5
      c0-.1-.1-.3-.1-.4z
      M6 3h4v2H6V3z
      M10 13H6V9h4v4z
      M11 13V9
      c0-.6-.4-1-1-1H6
      c-.6 0-1 .4-1 1v4H3V3h2v2
      c0 .6.4 1 1 1h4
      c.6 0 1-.4 1-1V3.2l2 2V13h-2z
    "
  />
  </svg>
  <span>Save</span>
</button>

{#if $workspaceDirtyStore}
  <div class="save-bar mqb-floating-bar" role="status">
    <span class="save-bar__text">Unsaved changes</span>
    <button type="button" class="wa-native-button wa-native-button--brand" disabled={$workspaceSavingStore} onclick={save}>
      Save <kbd>{shortcut}</kbd>
    </button>
  </div>
{/if}

<style>
  .save-bar {
    position: fixed;
    right: 20px;
    bottom: 20px;
    z-index: 900;
    display: flex;
    padding-left: 14px;
    font-size: 12px;
    color: var(--text-primary);
  }

  .save-bar__text::before {
    content: "";
    display: inline-block;
    width: 8px;
    height: 8px;
    margin-right: 8px;
    border-radius: 50%;
    background: var(--accent-blue);
  }

  kbd {
    margin-left: 6px;
    padding: 0;
    border: 0;
    background: none;
    color: inherit;
    font-family: inherit;
    font-size: 11px;
    opacity: 0.8;
  }
</style>
