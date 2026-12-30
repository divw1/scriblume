<!-- A modal question, shown while it exists. Escape calls `oncancel`. -->
<script lang="ts" module>
  export interface DialogButton {
    label: string;
    primary?: boolean;
    onclick: () => void;
  }

  /** Whether a question is open, which then gets the keys instead of the screen behind it. */
  export const isDialogOpen = () => document.querySelector("dialog[open]") !== null;
</script>

<script lang="ts">
  import { onMount } from "svelte";

  let {
    title,
    message,
    buttons,
    oncancel,
  }: {
    title: string;
    message: string;
    buttons: DialogButton[];
    oncancel: () => void;
  } = $props();

  let dialog: HTMLDialogElement;

  onMount(() => dialog.showModal());
</script>

<dialog
  bind:this={dialog}
  aria-labelledby="dialog-title"
  oncancel={(e) => {
    e.preventDefault();
    oncancel();
  }}
>
  <h2 id="dialog-title">{title}</h2>
  <p>{message}</p>
  <div class="actions">
    {#each buttons as button}
      <button class={{ primary: button.primary }} onclick={button.onclick}>{button.label}</button>
    {/each}
  </div>
</dialog>

<style>
  dialog {
    background: var(--card);
    color: var(--fg);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    padding: 1.25rem 1.5rem;
    max-width: 28rem;
  }
  dialog::backdrop {
    background: rgb(0 0 0 / 0.35);
  }
  .actions {
    justify-content: flex-end;
  }
</style>
