<!-- Model, output format, frontmatter and updates. Changes are saved at once. -->
<script lang="ts">
  import { getVersion } from "@tauri-apps/api/app";
  import { onMount } from "svelte";
  import { getSettings, openLog, updateSettings, type Backend, type Settings } from "./api";
  import { friendly } from "./errors";
  import UpdateOffer from "./UpdateOffer.svelte";
  import { updates } from "./updates.svelte";

  let { onClose, onChangeModel }: { onClose: () => void; onChangeModel: () => void } = $props();

  let settings = $state<Settings | null>(null);
  let error = $state<string | null>(null);
  let version = $state("");

  onMount(async () => {
    try {
      version = await getVersion();
      settings = await getSettings();
    } catch (e) {
      error = friendly(e);
    }
  });

  function describe(backend: Backend | null): string {
    if (!backend) return "None yet";
    if ("Managed" in backend) return `${backend.Managed} (downloaded by this app)`;
    return `${backend.Ollama.model} (in Ollama)`;
  }

  async function update(change: Partial<Settings>) {
    error = null;
    try {
      settings = await updateSettings(change);
    } catch (e) {
      error = friendly(e);
    }
  }

  async function showLog() {
    error = null;
    try {
      await openLog();
    } catch (e) {
      error = friendly(e);
    }
  }
</script>

<svelte:window onkeydown={(e) => e.key === "Escape" && onClose()} />

<main>
  <header>
    <button onclick={onClose}>← Files</button>
    <h1>Settings</h1>
  </header>

  {#if error}
    <div class="banner error" role="alert"><span>{error}</span></div>
  {/if}

  {#if settings}
    <section class="card">
      <h2>Model</h2>
      <p>{describe(settings.backend)}</p>
      <button onclick={onChangeModel}>Change model…</button>
    </section>

    <section class="card">
      <fieldset>
        <legend><h2>Output</h2></legend>
        <label>
          <input
            type="radio"
            name="format"
            checked={settings.format === "Markdown"}
            onchange={() => update({ format: "Markdown" })}
          />
          Markdown (.md), for Obsidian and other notes apps
        </label>
        <label>
          <input
            type="radio"
            name="format"
            checked={settings.format === "Text"}
            onchange={() => update({ format: "Text" })}
          />
          Plain text (.txt)
        </label>
        <label class={["indent", { muted: settings.format !== "Markdown" }]}>
          <input
            type="checkbox"
            checked={settings.frontmatter}
            disabled={settings.format !== "Markdown"}
            onchange={(e) => update({ frontmatter: e.currentTarget.checked })}
          />
          Add properties at the top (title, date, tags)
        </label>
      </fieldset>
      <p class="muted">Changes apply to files you add from now on.</p>
    </section>

    <section class="card">
      <h2>Updates</h2>
      <p>This is version {version}.</p>
      {#if updates.available}
        <UpdateOffer />
      {:else}
        <button onclick={() => updates.check()} disabled={updates.checking}>
          {updates.checking ? "Checking…" : "Check for updates"}
        </button>
        {#if updates.upToDate}<p class="muted">This is the newest version.</p>{/if}
        {#if updates.error}<p class="error" role="alert">{updates.error}</p>{/if}
      {/if}
      <label>
        <input
          type="checkbox"
          checked={settings.check_updates}
          onchange={(e) => update({ check_updates: e.currentTarget.checked })}
        />
        Check for updates when the app starts
      </label>
    </section>

    <section class="card">
      <h2>Troubleshooting</h2>
      <p class="muted">The log file records what the model did, which helps when something fails.</p>
      <button onclick={showLog}>Open log file</button>
    </section>
  {/if}
</main>

<style>
  main {
    max-width: 40rem;
    margin: 0 auto;
    padding: 1.5rem;
    display: flex;
    flex-direction: column;
    gap: 1rem;
  }
  header {
    display: flex;
    align-items: center;
    gap: 1rem;
  }
  section {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 0.5rem;
  }
  section p {
    margin: 0;
  }
  fieldset {
    border: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 0.4rem;
  }
  legend {
    padding: 0;
    margin-bottom: 0.4rem;
  }
  label {
    display: flex;
    gap: 0.5rem;
    align-items: center;
  }
  .error {
    color: var(--danger);
  }
  .indent {
    margin-left: 1.6rem;
  }
</style>
