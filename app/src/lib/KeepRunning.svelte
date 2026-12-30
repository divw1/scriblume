<!-- Asks what closing the window should do, the first time it's closed with a watch folder set. -->
<script lang="ts">
  import { getCurrentWindow } from "@tauri-apps/api/window";
  import { onMount } from "svelte";
  import { onAskKeepRunning, updateSettings } from "./api";
  import Dialog from "./Dialog.svelte";
  import { friendly } from "./errors";

  /** `onChosen` is called once the choice is saved. */
  let { onChosen }: { onChosen: () => void } = $props();

  let asking = $state(false);
  let error = $state<string | null>(null);

  onMount(() => {
    const unlisten = onAskKeepRunning(() => {
      error = null;
      asking = true;
    });
    return () => unlisten.then((stop) => stop());
  });

  async function keepRunning() {
    try {
      await updateSettings({ keep_running: true });
      asking = false;
      onChosen();
      await getCurrentWindow().close(); // now hides the window
    } catch (e) {
      error = friendly(e);
    }
  }

  async function quit() {
    // If this can't be saved, the app asks again next time.
    await updateSettings({ keep_running: false }).catch(() => {});
    await getCurrentWindow().destroy();
  }
</script>

{#if asking}
  <Dialog
    title="Keep converting your notes?"
    message={error ??
      "Scriblume can keep running without its window, so new and changed notes in your watch folder are still converted. Its icon in the menu bar or system tray opens the window again, or quits. You can change this in Settings."}
    buttons={[
      { label: "Quit", onclick: quit },
      { label: "Keep running", primary: true, onclick: keepRunning },
    ]}
    oncancel={() => (asking = false)}
  />
{/if}
