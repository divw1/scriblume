<!-- Switches between the screens. Setup runs first until a model passes its self-test. -->
<script lang="ts">
  import "#lib/app.css";
  import { onMount } from "svelte";
  import { getSettings } from "#lib/api.ts";
  import { engine } from "#lib/engine.svelte.ts";
  import { friendly } from "#lib/errors.ts";
  import { jobs } from "#lib/jobs.svelte.ts";
  import KeepRunning from "#lib/KeepRunning.svelte";
  import Queue from "#lib/Queue.svelte";
  import Review from "#lib/Review.svelte";
  import Settings from "#lib/Settings.svelte";
  import Setup from "#lib/Setup.svelte";
  import { updates } from "#lib/updates.svelte.ts";

  type Screen =
    | { name: "loading" }
    | { name: "setup"; fromSettings: boolean }
    | { name: "queue" }
    | { name: "review"; id: string }
    | { name: "settings" };

  let screen = $state<Screen>({ name: "loading" });
  let error = $state<string | null>(null);
  /** Goes up when a setting changes outside the Settings screen, which then loads them again. */
  let settingsVersion = $state(0);
  let fromSettings = $derived(screen.name === "setup" && screen.fromSettings);

  /** A failed self-test may have left no model running, so start the saved one again. */
  function cancelSetup() {
    engine.start();
    screen = { name: "settings" };
  }

  onMount(async () => {
    try {
      await jobs.init();
      await engine.init();
      const settings = await getSettings();
      if (settings.check_updates) updates.check(true);
      if (settings.backend) {
        screen = { name: "queue" };
        engine.start();
      } else {
        screen = { name: "setup", fromSettings: false };
      }
    } catch (e) {
      error = friendly(e);
    }
  });
</script>

<KeepRunning onChosen={() => settingsVersion++} />

{#if error}
  <div class="banner error" role="alert"><span>{error}</span></div>
{:else if screen.name === "setup"}
  <Setup
    onDone={() => (screen = fromSettings ? { name: "settings" } : { name: "queue" })}
    onCancel={fromSettings ? cancelSetup : undefined}
  />
{:else if screen.name === "queue"}
  <Queue
    onReview={(id) => (screen = { name: "review", id })}
    onSettings={() => (screen = { name: "settings" })}
  />
{:else if screen.name === "review"}
  <Review jobId={screen.id} onClose={() => (screen = { name: "queue" })} />
{:else if screen.name === "settings"}
  {#key settingsVersion}
    <Settings
      onClose={() => (screen = { name: "queue" })}
      onChangeModel={() => (screen = { name: "setup", fromSettings: true })}
    />
  {/key}
{/if}
