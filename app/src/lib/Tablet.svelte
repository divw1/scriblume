<!-- The Settings section for copying notes from a tablet over Wi-Fi. -->
<script lang="ts">
  import { onMount } from "svelte";
  import {
    getSettings,
    lastSync,
    onTabletSynced,
    setTablet,
    syncTablet,
    testTablet,
    type FoundTablet,
    type Settings,
    type TabletSync,
  } from "./api";
  import Dialog from "./Dialog.svelte";
  import { describeSyncErrors, friendly } from "./errors";
  import { countNotes, describeCopied } from "./format";

  let {
    settings,
    onChanged,
    asking = $bindable(false),
  }: {
    settings: Settings;
    onChanged: (settings: Settings) => void;
    /** Whether the question about existing notes is open. */
    asking?: boolean;
  } = $props();

  // svelte-ignore state_referenced_locally
  let address = $state(settings.tablet ?? "");
  /** The tablet that answered the last test. */
  let found = $state<FoundTablet | null>(null);
  let sync = $state<TabletSync | null>(null);
  let error = $state<string | null>(null);
  let busy = $state<"test" | "save" | "sync" | null>(null);

  onMount(() => {
    const unlisten = onTabletSynced((latest) => (sync = latest));
    lastSync()
      .then((latest) => (sync ??= latest))
      .catch((e) => (error = friendly(e)));
    return () => {
      unlisten.then((stop) => stop());
    };
  });

  async function run(what: "test" | "save" | "sync", action: () => Promise<void>) {
    error = null;
    busy = what;
    try {
      await action();
    } catch (e) {
      error = friendly(e);
    } finally {
      busy = null;
    }
  }

  const test = () =>
    run("test", async () => {
      found = null;
      found = await testTablet(address);
      address = found.address;
    });

  function start() {
    if (found && found.ask_about > 0) asking = true;
    else save(found?.address ?? null, true);
  }

  function answer(convertExisting: boolean) {
    if (found) save(found.address, convertExisting);
  }

  function save(to: string | null, convertExisting: boolean) {
    asking = false;
    return run("save", async () => {
      sync = null; // before the first check can report
      await setTablet(to, convertExisting);
      found = null;
      onChanged(await getSettings());
    });
  }

  const syncNow = () =>
    run("sync", async () => {
      sync = await syncTablet();
    });

  const time = (ms: number) => new Date(ms).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
</script>

<section class="card">
  <h2>Sync from tablet</h2>
  <p class="muted">
    Some tablets can show their files in a browser on the same Wi-Fi. Turn that on, then enter the address the tablet
    shows. New and changed notes are copied to your watch folder every 5 minutes while the app is open. Close a note
    on the tablet first, so that your latest writing is saved. Nothing on the tablet is changed.
  </p>
  <p class="muted">The connection isn't encrypted, so only use this on a network you trust.</p>

  {#if !settings.watch_dir}
    <p>
      {settings.tablet ? "Paused: choose" : "Choose"} a watch folder first. That's where the notes are copied to.
    </p>
  {/if}
  {#if settings.watch_dir || settings.tablet}
    <form
      class="actions"
      onsubmit={(e) => {
        e.preventDefault();
        test();
      }}
    >
      <input
        type="text"
        aria-label="The tablet's address"
        placeholder="192.168.1.20:8089"
        autocomplete="off"
        spellcheck="false"
        bind:value={address}
        oninput={() => (found = null)}
        disabled={busy !== null}
      />
      <button disabled={busy !== null || !address.trim()}>
        {busy === "test" ? "Connecting…" : "Test connection"}
      </button>
    </form>

    {#if found}
      <p role="status">Found a tablet with {countNotes(found.notes)}.</p>
    {/if}
    {#if error}
      <p class="error" role="alert">{error}</p>
    {:else if settings.tablet && sync}
      <p class="muted" role="status">
        Last checked at {time(sync.at_ms)}: {describeCopied(sync.copied)}.
      </p>
      {#if sync.errors.length > 0}
        <p class="error">{describeSyncErrors(sync.errors)}</p>
      {/if}
    {:else if settings.tablet && settings.watch_dir && busy === null}
      <p class="muted" role="status">Checking the tablet…</p>
    {/if}

    <div class="actions">
      {#if found && settings.watch_dir && found.address !== settings.tablet}
        <button class="primary" onclick={start} disabled={busy !== null}>
          {settings.tablet ? "Use this address" : "Start copying notes"}
        </button>
      {/if}
      {#if settings.tablet}
        {#if settings.watch_dir}
          <button onclick={syncNow} disabled={busy !== null}>{busy === "sync" ? "Syncing…" : "Sync now"}</button>
        {/if}
        <button onclick={() => save(null, false)} disabled={busy !== null}>Stop copying</button>
      {/if}
    </div>
  {/if}
</section>

{#if asking && found}
  <Dialog
    title={found.ask_about === 1
      ? "Convert the note already on the tablet?"
      : `Convert the ${found.ask_about} notes already on the tablet?`}
    message="New and changed notes are converted either way. A large number can take hours."
    buttons={[
      { label: "Convert", primary: true, onclick: () => answer(true) },
      { label: "Only new ones", onclick: () => answer(false) },
      { label: "Cancel", onclick: () => (asking = false) },
    ]}
    oncancel={() => (asking = false)}
  />
{/if}

<style>
  section {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 0.5rem;
  }
  p {
    margin: 0;
  }
  input {
    font: inherit;
    color: var(--fg);
    background: var(--bg);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 0.35rem 0.6rem;
    width: 17rem;
  }
  .error {
    color: var(--danger);
  }
</style>
