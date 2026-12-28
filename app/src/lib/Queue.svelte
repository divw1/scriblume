<!-- The main screen: add files, choose where the output goes, and follow each file's progress. -->
<script lang="ts">
  import { getCurrentWebview } from "@tauri-apps/api/webview";
  import { open } from "@tauri-apps/plugin-dialog";
  import { onMount } from "svelte";
  import {
    addFile,
    FILE_TYPES,
    clearFinished,
    getSettings,
    openOutput,
    removeJob,
    resumeJob,
    syncTablet,
    updateSettings,
    type Job,
  } from "./api";
  import { engine } from "./engine.svelte";
  import { describeSyncErrors, friendly } from "./errors";
  import { basename, describeCopied, formatDuration } from "./format";
  import { failed, jobs, processed } from "./jobs.svelte";
  import ProgressBar from "./ProgressBar.svelte";
  import UpdateOffer from "./UpdateOffer.svelte";
  import { updates } from "./updates.svelte";

  let { onReview, onSettings }: { onReview: (id: string) => void; onSettings: () => void } =
    $props();

  let outputDir = $state<string | null>(null);
  let watchDir = $state<string | null>(null);
  /** Notes are copied from a tablet to the watch folder. */
  let hasTablet = $state(false);
  let syncing = $state(false);
  /** What the last click on "Sync now" did, shown for a few seconds. */
  let synced = $state<string | null>(null);
  let syncedTimer: ReturnType<typeof setTimeout> | undefined;
  let dragging = $state(false);
  /** One line per problem, until dismissed. */
  let problems = $state<string[]>([]);

  let anyFinished = $derived(jobs.list.some((job) => job.output !== null));

  onMount(() => {
    getSettings().then((s) => {
      outputDir = s.output_dir;
      watchDir = s.watch_dir;
      hasTablet = s.tablet !== null;
    }, report);
    const unlisten = getCurrentWebview().onDragDropEvent(({ payload }) => {
      if (payload.type === "enter") dragging = true;
      else if (payload.type === "leave") dragging = false;
      else if (payload.type === "drop") {
        dragging = false;
        add(payload.paths);
      }
    });
    return () => {
      unlisten.then((f) => f());
      clearTimeout(syncedTimer);
    };
  });

  function report(e: unknown, file?: string) {
    const text = friendly(e);
    problems.push(file ? `${basename(file)}: ${text}` : text);
  }

  async function pick() {
    const paths = await open({
      multiple: true,
      filters: [
        { name: "Notes and PDFs", extensions: FILE_TYPES.flatMap((ext) => [ext, ext.toUpperCase()]) },
      ],
    });
    if (paths) add(paths);
  }

  async function add(paths: string[]) {
    for (const path of paths) {
      if (!FILE_TYPES.some((ext) => path.toLowerCase().endsWith(`.${ext}`))) {
        problems.push(
          `${basename(path)}: Only PDF and .note files can be added. Export the note as a PDF first.`,
        );
        continue;
      }
      try {
        jobs.upsert(await addFile(path));
      } catch (e) {
        report(e, path);
      }
    }
    // A new version of a file takes the place of its unfinished job.
    await jobs.reload().catch((e) => problems.push(friendly(e)));
  }

  async function chooseFolder() {
    const dir = await open({ directory: true, defaultPath: outputDir ?? undefined });
    if (dir) await saveOutputDir(dir);
  }

  async function saveOutputDir(dir: string | null) {
    try {
      outputDir = (await updateSettings({ output_dir: dir })).output_dir;
    } catch (e) {
      report(e);
    }
  }

  async function act(action: () => Promise<void>) {
    try {
      await action();
    } catch (e) {
      report(e);
    }
  }

  function remove(job: Job) {
    act(async () => {
      await removeJob(job.id);
      jobs.forget(job.id);
    });
  }

  function clear() {
    act(async () => {
      await clearFinished();
      await jobs.reload();
    });
  }

  async function syncNow() {
    clearTimeout(syncedTimer);
    synced = null;
    syncing = true;
    await act(async () => {
      const sync = await syncTablet();
      if (!sync) return;
      const problem = describeSyncErrors(sync.errors);
      if (problem) problems.push(problem);
      if (problem && sync.copied === 0) return;
      synced = describeCopied(sync.copied);
      syncedTimer = setTimeout(() => (synced = null), 8000);
    });
    syncing = false;
  }

  function status(job: Job): string {
    const total = job.pages.length;
    const bad = failed(job);
    if (job.output) {
      const reused = job.reused ? `, ${job.reused} of ${total} pages reused` : "";
      return bad === 0
        ? `Done${reused}`
        : `Done${reused}, but ${bad} of ${total} pages couldn't be read`;
    }
    if (job.paused) return `Paused. ${friendly(job.paused)}`;
    if (job !== jobs.active) return "Waiting";
    if (engine.error) return "Waiting for the model";
    if (engine.starting) return "Starting the model…";
    const left = total - processed(job);
    if (left === 0) return "Saving…";
    const page = `Reading page ${processed(job) + 1} of ${total}`;
    return jobs.secsPerPage === null
      ? page
      : `${page}, ${formatDuration(left * jobs.secsPerPage)} left`;
  }
</script>

<main>
  <header>
    <h1>Scriblume</h1>
    <button onclick={onSettings}>Settings</button>
  </header>

  {#if engine.error}
    <div class="banner error" role="alert">
      <span>{engine.error}</span>
      <button onclick={() => engine.start()}>Retry</button>
      <button onclick={onSettings}>Settings</button>
    </div>
  {/if}

  {#if updates.available && !updates.dismissed}
    <div class="banner">
      <UpdateOffer onLater={() => (updates.dismissed = true)} />
    </div>
  {/if}

  {#if problems.length}
    <div class="banner error" role="alert">
      <ul>
        {#each problems as problem}<li>{problem}</li>{/each}
      </ul>
      <button onclick={() => (problems = [])}>Dismiss</button>
    </div>
  {/if}

  {#if jobs.watchProblems.length}
    <div class="banner error" role="alert">
      <div>
        Problems in the watch folder:
        <ul>
          {#each jobs.watchProblems as problem}<li>{problem}</li>{/each}
        </ul>
      </div>
      <button onclick={() => (jobs.watchProblems = [])}>Dismiss</button>
    </div>
  {/if}

  <section class={["drop", { dragging }]}>
    <p><strong>Drop handwritten PDFs or .note files here</strong></p>
    <p class="muted">or</p>
    <button class="primary" onclick={pick}>Add files…</button>
  </section>

  <div class="output">
    <span class="muted">Save Markdown to:</span>
    <span class="path" title={outputDir ?? undefined}>{outputDir ?? "The same folder as each file"}</span>
    <button class="link" onclick={chooseFolder}>Choose output folder…</button>
    {#if outputDir}
      <button class="link" onclick={() => saveOutputDir(null)}>Use each file's folder</button>
    {/if}
  </div>

  {#if watchDir}
    <div class="output">
      <span class="muted">Watching:</span>
      <span class="path" title={watchDir}>{watchDir}</span>
      {#if synced}<span class="muted synced" role="status">{synced}</span>{/if}
      <button class="link" onclick={onSettings}>Change in Settings…</button>
      {#if hasTablet}
        <button onclick={syncNow} disabled={syncing}>{syncing ? "Syncing…" : "Sync now"}</button>
      {/if}
    </div>
  {/if}

  <section class="jobs" aria-label="Files">
    <div class="jobs-head">
      <h2>Files</h2>
      <button onclick={clear} disabled={!anyFinished}>Clear finished</button>
    </div>
    {#if jobs.list.length === 0}
      <p class="muted">Files you add appear here. Their text is saved as Markdown when done.</p>
    {:else}
      <ul>
        {#each jobs.list as job (job.id)}
          <li class="card job">
            <div class="info">
              <span class="name" title={job.source}>{basename(job.source)}</span>
              <span class={["status", { error: job.paused }]}>{status(job)}</span>
              {#if !job.output}
                <ProgressBar
                  value={processed(job) / job.pages.length}
                  label={`Progress of ${basename(job.source)}`}
                />
              {/if}
            </div>
            <div class="actions">
              {#if job.paused}
                <button class="primary" onclick={() => act(() => resumeJob(job.id))}>Resume</button>
              {/if}
              {#if job.output}
                <button onclick={() => act(() => openOutput(job.id))}>Open</button>
              {/if}
              <button disabled={processed(job) === 0} onclick={() => onReview(job.id)}>Review</button>
              <button class="danger" aria-label={`Remove ${basename(job.source)}`} onclick={() => remove(job)}>
                Remove
              </button>
            </div>
          </li>
        {/each}
      </ul>
    {/if}
  </section>
</main>

<style>
  main {
    max-width: 52rem;
    margin: 0 auto;
    padding: 1.5rem;
    display: flex;
    flex-direction: column;
    gap: 1rem;
  }
  header,
  .jobs-head {
    display: flex;
    justify-content: space-between;
    align-items: center;
  }
  .banner ul {
    margin: 0;
    padding-left: 1.1rem;
  }
  .drop {
    border: 2px dashed var(--border);
    border-radius: var(--radius);
    padding: 2rem;
    text-align: center;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 0.4rem;
    transition:
      background 0.15s,
      border-color 0.15s;
  }
  .drop.dragging {
    border-color: var(--accent);
    background: color-mix(in srgb, var(--accent) 10%, transparent);
  }
  .drop p {
    margin: 0;
  }
  .output {
    display: flex;
    align-items: center;
    gap: 0.5rem;
  }
  .path {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .synced::first-letter {
    text-transform: uppercase;
  }
  .jobs {
    display: flex;
    flex-direction: column;
    gap: 0.6rem;
  }
  .jobs ul {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 0.5rem;
  }
  .job {
    display: flex;
    align-items: center;
    gap: 1rem;
    padding: 0.75rem 1rem;
  }
  .info {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 0.3rem;
  }
  .name {
    font-weight: 600;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .status {
    color: var(--muted);
    font-size: 0.92rem;
  }
  .status.error {
    color: var(--danger);
  }
</style>
