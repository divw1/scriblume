<!-- First-run setup, also used to change the model: choose → download → self-test → done. -->
<script lang="ts">
  import { onMount } from "svelte";
  import {
    getSetupState,
    onDownloadProgress,
    runSelfTest,
    startDownload,
    type Backend,
    type SetupState,
    type Tier,
    type TierState,
  } from "./api";
  import { engine } from "./engine.svelte";
  import { friendly } from "./errors";
  import { formatBytes, formatDuration } from "./format";
  import ProgressBar from "./ProgressBar.svelte";

  let { onDone, onCancel }: { onDone: () => void; onCancel?: () => void } = $props();

  type Step = "loading" | "choose" | "download" | "test" | "done";
  let step = $state<Step>("loading");
  let setup = $state<SetupState | null>(null);
  let tier = $state<Tier>("Light");
  let backend = $state<Backend | null>(null);
  let error = $state<string | null>(null);
  let progress = $state({ done: 0, total: 0 });
  let timeLeft = $state<string | null>(null);
  let sample = $state("");

  const BLURB: Record<Tier, string> = {
    Standard: "The most accurate. Best if this computer has enough memory.",
    Light: "Smaller and about three times faster, but makes more mistakes.",
  };

  let selected = $derived(setup?.tiers.find((t) => t.tier === tier));
  let ollamaModel = $derived(
    setup && typeof setup.ollama === "object" ? setup.ollama.Found : null,
  );

  onMount(load);

  async function load() {
    step = "loading";
    error = null;
    try {
      setup = await getSetupState();
      tier = setup.recommendation?.tier ?? "Light";
      step = "choose";
    } catch (e) {
      error = friendly(e);
    }
  }

  function useOllama(model: string) {
    backend = { Ollama: { model } };
    test();
  }

  function useTier(t: TierState) {
    backend = { Managed: t.tier };
    if (t.installed) test();
    else download(t.tier);
  }

  async function download(t: Tier) {
    step = "download";
    error = null;
    timeLeft = null;
    let first: { at: number; done: number } | null = null;
    const unlisten = await onDownloadProgress((p) => {
      progress = p;
      first ??= { at: Date.now(), done: p.done };
      const secs = (Date.now() - first.at) / 1000;
      const rate = (p.done - first.done) / secs;
      // Wait a few seconds so the estimate isn't wildly off.
      timeLeft = secs > 3 && rate > 0 ? formatDuration((p.total - p.done) / rate) : null;
    });
    try {
      await startDownload(t);
      await test();
    } catch (e) {
      error = friendly(e);
    } finally {
      unlisten();
    }
  }

  async function test() {
    if (!backend) return;
    step = "test";
    error = null;
    try {
      sample = await runSelfTest(backend);
      engine.started();
      step = "done";
    } catch (e) {
      error = friendly(e);
    }
  }
</script>

<main>
  {#if step === "loading"}
    {#if error}
      <div class="banner error" role="alert">
        <span>{error}</span>
        <button onclick={load}>Retry</button>
      </div>
    {:else}
      <p class="muted">Looking at this computer…</p>
    {/if}
  {:else if step === "choose" && setup}
    <h1>{onCancel ? "Change model" : "Welcome to Scriblume"}</h1>
    <p class="lead">
      The app reads your handwriting with an AI model that runs on this computer. Nothing is
      uploaded.
    </p>

    {#if ollamaModel}
      <section class="card ollama">
        <h2>Use Ollama</h2>
        <p>Ollama is running on this computer with <strong>{ollamaModel}</strong>. No download needed.</p>
        <button class="primary" onclick={() => useOllama(ollamaModel)}>Use Ollama</button>
      </section>
      <p class="muted">Or download a model for this app:</p>
    {:else if setup.ollama === "NoSuitableModel"}
      <p class="muted">
        Ollama is running, but has none of the models this app supports. Download one below instead.
      </p>
    {/if}

    <fieldset>
      <legend>Choose a model</legend>
      {#each setup.tiers as t (t.tier)}
        <label class={["card tier", { selected: tier === t.tier }]}>
          <input type="radio" name="tier" value={t.tier} bind:group={tier} />
          <span class="text">
            <span class="name">
              {t.tier}
              {#if setup.recommendation?.tier === t.tier}<span class="badge">Recommended</span>{/if}
              {#if t.installed}<span class="badge done">Downloaded</span>{/if}
            </span>
            <span>{BLURB[t.tier]}</span>
            <span class="muted">
              {formatBytes(t.download_bytes)} download · about {t.secs_per_page} s per page · needs
              {t.min_ram_gb} GB of memory
            </span>
          </span>
        </label>
      {/each}
      <p class="muted small">Speeds measured on a Mac with 16 GB of memory. Older computers are slower.</p>
    </fieldset>

    {#if setup.recommendation?.may_be_slow}
      <p class="banner" role="status">
        <span>This computer has less than 8 GB of memory. The Light model will work, but slowly.</span>
      </p>
    {:else if tier === "Standard" && setup.recommendation?.tier === "Light"}
      <p class="banner" role="status">
        <span>
          This computer has less memory than the Standard model needs. It may be very slow or fail
          to start. Try the Light model.
        </span>
      </p>
    {/if}

    <div class="actions">
      {#if selected}
        <button class="primary" onclick={() => selected && useTier(selected)}>
          {selected.installed
            ? `Use ${selected.tier}`
            : `Download ${selected.tier} (${formatBytes(selected.download_bytes)})`}
        </button>
      {/if}
      {#if onCancel}<button onclick={onCancel}>Cancel</button>{/if}
    </div>
  {:else if step === "download"}
    <h1>Downloading the {tier} model</h1>
    <p class="muted">This happens once. You can keep using your computer meanwhile.</p>
    <ProgressBar
      value={progress.total ? progress.done / progress.total : null}
      label="Download progress"
    />
    <p>
      {#if progress.total}
        {formatBytes(progress.done)} of {formatBytes(progress.total)}{#if timeLeft}, {timeLeft} left{/if}
      {:else}
        Starting the download…
      {/if}
    </p>
    {#if error}
      <div class="banner error" role="alert">
        <span>{error}</span>
        <button class="primary" onclick={() => download(tier)}>Retry</button>
        <button onclick={load}>Back</button>
      </div>
    {/if}
  {:else if step === "test"}
    <h1>Checking the model works</h1>
    {#if error}
      <div class="banner error" role="alert">
        <span>{error}</span>
        <button class="primary" onclick={test}>Retry</button>
        <button onclick={load}>Choose another model</button>
      </div>
    {:else}
      <p class="muted">
        Reading a sample page. The first time can take a minute while the model loads.
      </p>
      <ProgressBar label="Checking the model" />
    {/if}
  {:else if step === "done"}
    <h1>Ready</h1>
    <p>The model read the sample page:</p>
    <pre class="card sample">{sample}</pre>
    <div class="actions">
      <button class="primary" onclick={onDone}>{onCancel ? "Done" : "Start converting"}</button>
    </div>
  {/if}
</main>

<style>
  main {
    max-width: 40rem;
    margin: 0 auto;
    padding: 2.5rem 1.5rem;
    display: flex;
    flex-direction: column;
    gap: 1rem;
  }
  .lead {
    margin: 0;
    font-size: 1.05rem;
  }
  .ollama {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 0.5rem;
  }
  .ollama p {
    margin: 0;
  }
  fieldset {
    border: none;
    padding: 0;
    margin: 0;
    display: flex;
    flex-direction: column;
    gap: 0.6rem;
  }
  legend {
    font-weight: 600;
    margin-bottom: 0.6rem;
  }
  .tier {
    display: flex;
    gap: 0.75rem;
    align-items: flex-start;
    cursor: pointer;
  }
  .tier.selected {
    border-color: var(--accent);
    box-shadow: 0 0 0 1px var(--accent);
  }
  .tier input {
    margin-top: 0.3rem;
  }
  .text {
    display: flex;
    flex-direction: column;
    gap: 0.15rem;
  }
  .name {
    font-weight: 600;
  }
  .badge {
    font-size: 0.75rem;
    font-weight: 600;
    padding: 0.05rem 0.45rem;
    margin-left: 0.4rem;
    border-radius: 999px;
    background: var(--accent);
    color: var(--accent-fg);
  }
  .badge.done {
    background: var(--ok);
  }
  .small {
    font-size: 0.85rem;
    margin: 0;
  }
  .sample {
    white-space: pre-wrap;
    font-family: inherit;
    max-height: 16rem;
    overflow: auto;
    margin: 0;
  }
  p {
    margin: 0;
  }
</style>
