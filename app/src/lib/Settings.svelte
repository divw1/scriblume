<!-- Model, output format, frontmatter, watch folder, tablet and updates. Changes are saved at once. -->
<script lang="ts">
  import { getVersion } from "@tauri-apps/api/app";
  import { open } from "@tauri-apps/plugin-dialog";
  import { onMount } from "svelte";
  import {
    countUnconverted,
    getSettings,
    openLog,
    setWatchFolder,
    updateSettings,
    type Backend,
    type Settings,
  } from "./api";
  import Dialog from "./Dialog.svelte";
  import { friendly } from "./errors";
  import Tablet from "./Tablet.svelte";
  import UpdateOffer from "./UpdateOffer.svelte";
  import { updates } from "./updates.svelte";

  let { onClose, onChangeModel }: { onClose: () => void; onChangeModel: () => void } = $props();

  let settings = $state<Settings | null>(null);
  let error = $state<string | null>(null);
  let version = $state("");
  /** A folder just chosen that holds notes, while asking whether to convert those. */
  let chosen = $state<{ dir: string; count: number } | null>(null);
  let savingFolder = $state(false);
  /** The tablet section shows its own question. */
  let askingTablet = $state(false);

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

  async function chooseWatchFolder() {
    error = null;
    savingFolder = true;
    try {
      const dir = await open({ directory: true, defaultPath: settings?.watch_dir ?? undefined });
      if (!dir) return;
      const count = await countUnconverted(dir);
      if (count > 0) chosen = { dir, count };
      else await watchFolder(dir, true);
    } catch (e) {
      error = friendly(e);
    } finally {
      savingFolder = false;
    }
  }

  function answer(convertExisting: boolean) {
    if (chosen) watchFolder(chosen.dir, convertExisting);
  }

  async function watchFolder(dir: string | null, convertExisting: boolean) {
    chosen = null;
    error = null;
    savingFolder = true;
    try {
      await setWatchFolder(dir, convertExisting);
      settings = await getSettings();
    } catch (e) {
      error = friendly(e);
    } finally {
      savingFolder = false;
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

<svelte:window onkeydown={(e) => e.key === "Escape" && !chosen && !askingTablet && onClose()} />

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
      <h2>Watch folder</h2>
      {#if settings.watch_dir}
        <p class="folder">{settings.watch_dir}</p>
      {/if}
      <p class="muted">
        New and changed PDFs and .note files (Supernote) in this folder and its subfolders are converted
        automatically while the app is open. An updated file replaces its earlier output. If you edited that
        output, the new version is saved beside it. If a folder holds a .note file and a PDF of the same name,
        only the .note file is converted. If you chose an output folder, it gets the same subfolders.
      </p>
      <div class="actions">
        <button onclick={chooseWatchFolder} disabled={savingFolder}>
          {settings.watch_dir ? "Change folder…" : "Choose folder…"}
        </button>
        {#if settings.watch_dir}
          <button onclick={() => watchFolder(null, false)} disabled={savingFolder}>Stop watching</button>
        {/if}
      </div>
      <label>
        <input
          type="checkbox"
          checked={settings.keep_running === true}
          onchange={(e) => update({ keep_running: e.currentTarget.checked })}
        />
        Keep running when I close the window
      </label>
      <p class="muted">
        New notes are still converted then. The icon in the menu bar or system tray opens the window again, or quits.
      </p>
    </section>

    <Tablet {settings} onChanged={(changed) => (settings = changed)} bind:asking={askingTablet} />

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

{#if chosen}
  <Dialog
    title={chosen.count === 1 ? "Convert the note already here?" : `Convert the ${chosen.count} notes already here?`}
    message="New and changed notes are converted either way. A large folder can take hours."
    buttons={[
      { label: "Convert", primary: true, onclick: () => answer(true) },
      { label: "Only new ones", onclick: () => answer(false) },
      { label: "Cancel", onclick: () => (chosen = null) },
    ]}
    oncancel={() => (chosen = null)}
  />
{/if}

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
  .folder {
    overflow-wrap: anywhere;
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
