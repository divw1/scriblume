<!-- Fix OCR mistakes next to the page image. Saving rewrites the output file. -->
<script lang="ts">
  import { onMount } from "svelte";
  import { pageImage, pageText, savePageEdit, type Job } from "./api";
  import Dialog, { isDialogOpen, type DialogButton } from "./Dialog.svelte";
  import { friendly, isConflict } from "./errors";
  import { basename } from "./format";
  import { jobs } from "./jobs.svelte";

  let { jobId, onClose }: { jobId: string; onClose: () => void } = $props();

  const ZOOMS = [0.5, 0.75, 1, 1.5, 2, 3, 4];

  let listed = $derived(jobs.get(jobId));
  /** The job as last listed. A newer version of its file can replace it while it's open. */
  let last: Job | undefined;
  let job = $derived((last = listed ?? last));
  let index = $state(0);
  /** The page's text as saved, or `null` if the page hasn't been read yet. */
  let saved = $state<string | null>(null);
  let text = $state("");
  let zoom = $state(1);
  let thumbs = $state<(string | null)[]>([]);
  /** The page's image when it was opened. */
  let opened = $state<string | null>(null);
  let message = $state<{ text: string; error: boolean } | null>(null);
  let dialog = $state<{ title: string; message: string; buttons: DialogButton[] } | null>(null);
  /** The same image as the thumbnail, which also appears once it's rendered. */
  let image = $derived(thumbs[index] ?? opened);
  /** Numbers each load, so an older one that finishes late is ignored. */
  let loads = 0;

  let dirty = $derived(saved !== null ? text !== saved : text !== "");
  let page = $derived(job?.pages[index]);
  let failure = $derived(typeof page === "object" ? page.Failed.reason : null);

  onMount(() => {
    load(0);
  });

  // A page the worker finishes while open shows up, unless the user is already typing.
  $effect(() => {
    if (page !== undefined && page !== "Pending" && saved === null && !dirty) load(index);
  });

  // Thumbnails for pages read since the last update.
  $effect(() => {
    job?.pages.forEach((state, i) => {
      if (state !== "Pending" && !thumbs[i]) pageImage(jobId, i).then((url) => (thumbs[i] = url));
    });
  });

  async function load(i: number) {
    const ticket = ++loads;
    try {
      const [url, t] = await Promise.all([pageImage(jobId, i), pageText(jobId, i)]);
      if (ticket !== loads) return;
      index = i;
      opened = url;
      saved = t;
      text = t ?? "";
      message = null;
    } catch (e) {
      if (ticket === loads) message = { text: friendly(e), error: true };
    }
  }

  /** Saves the page; true if it was saved. Asks first if the output file changed elsewhere. */
  async function save(force = false): Promise<boolean> {
    try {
      const before = job?.output?.path;
      const updated = await savePageEdit(jobId, index, text, force);
      jobs.upsert(updated);
      saved = text;
      const path = updated.output?.path;
      message = { text: before && path && path !== before ? `Saved as ${basename(path)}` : "Saved", error: false };
      return true;
    } catch (e) {
      if (!isConflict(e)) {
        message = { text: friendly(e), error: true };
        return false;
      }
      return new Promise((resolve) => {
        const done = (result: Promise<boolean> | boolean) => {
          dialog = null;
          resolve(result);
        };
        dialog = {
          title: "Overwrite the file?",
          message:
            "This file was changed outside the app, for example in Obsidian. Saving replaces those changes.",
          buttons: [
            { label: "Overwrite", primary: true, onclick: () => done(save(true)) },
            { label: "Cancel", onclick: () => done(false) },
          ],
        };
      });
    }
  }

  /** Runs `then` once unsaved changes are saved or discarded. */
  function leave(then: () => void) {
    if (!dirty) return then();
    dialog = {
      title: `Save changes to page ${index + 1}?`,
      message: "Your changes to this page aren't saved yet.",
      buttons: [
        {
          label: "Save",
          primary: true,
          onclick: async () => {
            dialog = null;
            if (await save()) then();
          },
        },
        {
          label: "Don't save",
          onclick: () => {
            dialog = null;
            then();
          },
        },
        { label: "Cancel", onclick: () => (dialog = null) },
      ],
    };
  }

  function goTo(i: number) {
    if (!job || i < 0 || i >= job.pages.length || i === index) return;
    leave(() => load(i));
  }

  function zoomBy(step: number) {
    const i = ZOOMS.indexOf(zoom) + step;
    zoom = ZOOMS[Math.min(ZOOMS.length - 1, Math.max(0, i))];
  }

  function onkeydown(e: KeyboardEvent) {
    if (isDialogOpen()) return;
    const mod = e.metaKey || e.ctrlKey;
    // In the text box, arrows and Page Up/Down move the cursor, as usual.
    const paging = !(e.target instanceof HTMLTextAreaElement) && !mod && !e.altKey;
    let handled = true;
    if (mod && e.key === "s") {
      if (dirty) save();
    }
    else if (mod && (e.key === "=" || e.key === "+")) zoomBy(1);
    else if (mod && e.key === "-") zoomBy(-1);
    else if (mod && e.key === "0") zoom = 1;
    else if (paging && (e.key === "PageDown" || e.key === "ArrowRight")) goTo(index + 1);
    else if (paging && (e.key === "PageUp" || e.key === "ArrowLeft")) goTo(index - 1);
    else if (e.key === "Escape") leave(onClose);
    else handled = false;
    if (handled) e.preventDefault();
  }
</script>

<svelte:window {onkeydown} />

{#if job}
  <div class="review">
    <header>
      <button onclick={() => leave(onClose)}>← Files</button>
      <h1 title={job.source}>{basename(job.source)}</h1>
      <div class="actions">
        <button aria-label="Previous page" disabled={index === 0} onclick={() => goTo(index - 1)}>‹</button>
        <span>Page {index + 1} of {job.pages.length}</span>
        <button
          aria-label="Next page"
          disabled={index === job.pages.length - 1}
          onclick={() => goTo(index + 1)}>›</button
        >
      </div>
    </header>

    {#if !listed}
      <p class="banner replaced" role="status">
        A newer version of this note has replaced this one. If you save changes here, they go to a separate file.
      </p>
    {/if}

    <div class="panes">
      <section class="image" aria-label="Page image">
        <div class="zoom actions">
          <button aria-label="Zoom out" onclick={() => zoomBy(-1)}>−</button>
          <button onclick={() => (zoom = 1)}>{Math.round(zoom * 100)}%</button>
          <button aria-label="Zoom in" onclick={() => zoomBy(1)}>+</button>
        </div>
        <div class="scroll">
          {#if image}
            <img src={image} alt={`Page ${index + 1}`} style:width={`${zoom * 100}%`} />
          {:else}
            <p class="muted placeholder">This page hasn't been read yet.</p>
          {/if}
        </div>
      </section>

      <section class="text" aria-label="Page text">
        {#if failure}
          <p class="banner error">
            <span>This page couldn't be read. {friendly(failure)} You can type its text here.</span>
          </p>
        {/if}
        <textarea
          bind:value={text}
          aria-label={`Text of page ${index + 1}`}
          disabled={page === "Pending" && saved === null}
          placeholder={page === "Pending" ? "Waiting for this page to be read…" : ""}
          spellcheck="true"
        ></textarea>
        <div class="actions save">
          <span class={["message", { error: message?.error }]} role="status">
            {dirty ? "Unsaved changes" : (message?.text ?? "")}
          </span>
          <button class="primary" disabled={!dirty} onclick={() => save()}>Save</button>
        </div>
      </section>
    </div>

    <nav class="thumbs" aria-label="Pages">
      {#each job.pages as state, i}
        <button
          class={["thumb", { current: i === index, failed: typeof state === "object" }]}
          aria-label={`Page ${i + 1}`}
          aria-current={i === index ? "page" : undefined}
          onclick={() => goTo(i)}
        >
          {#if thumbs[i]}
            <img src={thumbs[i]} alt="" loading="lazy" />
          {/if}
          <span>{i + 1}</span>
        </button>
      {/each}
    </nav>
  </div>
{:else}
  <main class="gone">
    <p>This file is no longer in the list.</p>
    <button onclick={onClose}>← Files</button>
  </main>
{/if}

{#if dialog}
  <Dialog title={dialog.title} message={dialog.message} buttons={dialog.buttons} oncancel={() => dialog?.buttons.at(-1)?.onclick()} />
{/if}

<style>
  .review {
    height: 100vh;
    display: flex;
    flex-direction: column;
  }
  header {
    display: flex;
    align-items: center;
    gap: 1rem;
    padding: 0.6rem 1rem;
    border-bottom: 1px solid var(--border);
  }
  h1 {
    flex: 1;
    font-size: 1.1rem;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .replaced {
    margin: 0.6rem 1rem;
  }
  .panes {
    flex: 1;
    min-height: 0;
    display: grid;
    grid-template-columns: 1fr 1fr;
  }
  .image {
    position: relative;
    min-height: 0;
    border-right: 1px solid var(--border);
    display: flex;
    flex-direction: column;
  }
  .zoom {
    position: absolute;
    top: 0.5rem;
    right: 1.25rem;
    z-index: 1;
  }
  .scroll {
    flex: 1;
    overflow: auto;
    padding: 0.75rem;
  }
  .scroll img {
    display: block;
    max-width: none;
    background: white;
    box-shadow: 0 1px 4px rgb(0 0 0 / 0.25);
  }
  .placeholder {
    text-align: center;
    margin-top: 4rem;
  }
  .text {
    min-height: 0;
    display: flex;
    flex-direction: column;
    gap: 0.6rem;
    padding: 0.75rem;
  }
  .text .banner {
    margin: 0;
  }
  textarea {
    flex: 1;
    resize: none;
    font: inherit;
    font-size: 1rem;
    line-height: 1.55;
    padding: 0.75rem;
    color: var(--fg);
    background: var(--card);
    border: 1px solid var(--border);
    border-radius: var(--radius);
  }
  .save {
    justify-content: flex-end;
  }
  .message {
    color: var(--muted);
  }
  .message.error {
    color: var(--danger);
  }
  .thumbs {
    display: flex;
    gap: 0.5rem;
    overflow-x: auto;
    padding: 0.6rem 1rem;
    border-top: 1px solid var(--border);
  }
  .thumb {
    flex: none;
    width: 64px;
    height: 86px;
    padding: 0;
    position: relative;
    overflow: hidden;
  }
  .thumb img {
    width: 100%;
    height: 100%;
    object-fit: cover;
    object-position: top;
  }
  .thumb span {
    position: absolute;
    bottom: 2px;
    right: 4px;
    font-size: 0.75rem;
    background: var(--card);
    border-radius: 4px;
    padding: 0 0.25rem;
  }
  .thumb.current {
    border: 2px solid var(--accent);
  }
  .thumb.failed span {
    color: var(--danger);
    font-weight: 600;
  }
  .gone {
    padding: 2rem;
  }
</style>
