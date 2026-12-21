<!-- The newer version: what's new, and a button that installs it and restarts the app. -->
<script lang="ts">
  import ProgressBar from "./ProgressBar.svelte";
  import { updates } from "./updates.svelte";

  let { onLater }: { onLater?: () => void } = $props();
</script>

{#if updates.available}
  <div class="offer">
    <p><strong>Scriblume {updates.available.version} is available.</strong></p>
    {#if updates.available.notes}
      <details>
        <summary>What's new</summary>
        <div class="notes">{updates.available.notes}</div>
      </details>
    {/if}
    {#if updates.installing}
      <ProgressBar value={updates.progress} label="Downloading the update" />
      <p class="muted">Downloading. The app restarts when the update is installed; unfinished files carry on.</p>
    {:else}
      <div class="actions">
        <button class="primary" onclick={() => updates.install()}>Install and restart</button>
        {#if onLater}<button onclick={onLater}>Later</button>{/if}
      </div>
    {/if}
    {#if updates.error}
      <p class="error" role="alert">{updates.error}</p>
    {/if}
  </div>
{/if}

<style>
  .offer {
    display: flex;
    flex-direction: column;
    gap: 0.5rem;
    width: 100%;
  }
  p {
    margin: 0;
  }
  .notes {
    white-space: pre-wrap;
    max-height: 12rem;
    overflow-y: auto;
    margin-top: 0.4rem;
    font-size: 0.92rem;
  }
  .error {
    color: var(--danger);
  }
</style>
