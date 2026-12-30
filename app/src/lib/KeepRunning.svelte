<!-- Asks what closing the window should do, the first time it's closed with a watch folder set. -->
<script lang="ts">
  import { getCurrentWindow } from "@tauri-apps/api/window";
  import { onMount } from "svelte";
  import { onAskKeepRunning, updateSettings } from "./api";
  import Dialog from "./Dialog.svelte";
  import { friendly } from "./errors";

  let asking = $state(false);
  let error = $state<string | null>(null);

  onMount(() => {
    const unlisten = onAskKeepRunning(() => {
      error = null;
      asking = true;
    });
    return () => unlisten.then((stop) => stop());
  });

  async function answer(keepRunning: boolean) {
    try {
      await updateSettings({ keep_running: keepRunning });
      asking = false;
      await getCurrentWindow().close(); // now hides the window or quits
    } catch (e) {
      error = friendly(e);
    }
  }
</script>

{#if asking}
  <Dialog
    title="Keep converting your notes?"
    message={error ??
      "Scriblume can keep running without its window, so new and changed notes in your watch folder are still converted. Its icon in the menu bar or system tray opens the window again, or quits. You can change this in Settings."}
    buttons={[
      { label: "Quit", onclick: () => answer(false) },
      { label: "Keep running", primary: true, onclick: () => answer(true) },
    ]}
    oncancel={() => (asking = false)}
  />
{/if}
