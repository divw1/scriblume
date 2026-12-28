// Typed wrappers for the Rust commands and events in `src-tauri/src/commands.rs`.
// The types mirror the Rust types' serde JSON; keep them in step.

import { convertFileSrc, invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

/** The file types the app reads. Mirrors `FileType` in `source.rs`. */
export const FILE_TYPES = ["pdf", "note"];

export type Tier = "Standard" | "Light";

export type Backend = { Managed: Tier } | { Ollama: { model: string } };

export type Format = "Markdown" | "Text";

export interface Settings {
  /** `null` until setup has finished. */
  backend: Backend | null;
  /** `null` writes the output next to the source file. */
  output_dir: string | null;
  /** New and changed files here are converted automatically. Change it with `setWatchFolder`. */
  watch_dir: string | null;
  /** Kept by the app itself. */
  notes_seen: boolean;
  format: Format;
  frontmatter: boolean;
  /** Look for a new version of the app when it starts. */
  check_updates: boolean;
}

export type Detection = "NotRunning" | "NoSuitableModel" | { Found: string };

export interface Recommendation {
  tier: Tier;
  /** The machine has less RAM than even Light asks for. */
  may_be_slow: boolean;
}

export interface TierState {
  tier: Tier;
  model: string;
  download_bytes: number;
  min_ram_gb: number;
  /** Measured on a 16 GB Apple Silicon Mac. */
  secs_per_page: number;
  installed: boolean;
}

export interface SetupState {
  /** The backend that passed its self-test, or `null` until setup has finished. */
  backend: Backend | null;
  ollama: Detection;
  /** `null` if the machine's RAM can't be read. */
  recommendation: Recommendation | null;
  tiers: TierState[];
}

export interface Progress {
  done: number;
  total: number;
}

export type PageState = "Pending" | "Done" | { Failed: { reason: string } };

export interface Job {
  id: string;
  source: string;
  output_dir: string;
  format: Format;
  frontmatter: boolean;
  model: string;
  render_px: number;
  created: string;
  /** An earlier output of the same file, to be replaced unless it was changed since. */
  replaces: { path: string; sha256: string } | null;
  /** The user has saved text for a page. */
  edited: boolean;
  /** A newer version of the file took its place, or it was cleared. Such jobs aren't listed. */
  replaced: boolean;
  pages: PageState[];
  /** How many pages took over their text from the file's earlier version. */
  reused: number;
  /** Why the job stopped before finishing. Resuming clears it. */
  paused: string | null;
  /** Set once the output file is written. */
  output: { path: string; sha256: string } | null;
}

/** A newer version of the app. */
export interface UpdateInfo {
  version: string;
  /** The release notes. */
  notes: string | null;
}

/** What a failed command rejects with. */
export interface CommandError {
  message: string;
  /** The output file changed outside the app; save again with `force` to overwrite it. */
  conflict: boolean;
}

// Setup

export const getSetupState = () => invoke<SetupState>("get_setup_state");

/** Resolves once downloaded; progress comes through `onDownloadProgress`. */
export const startDownload = (tier: Tier) => invoke<void>("start_download", { tier });

/** Starts `backend`, reads the sample page and, if that gives text, saves the backend. */
export const runSelfTest = (backend: Backend) => invoke<string>("run_self_test", { backend });

/** Starts the saved backend, unless it is running already. */
export const startBackend = () => invoke<void>("start_backend");

// Jobs

export const addFile = (path: string) => invoke<Job>("add_file", { path });

export const listJobs = () => invoke<Job[]>("list_jobs");

export const getJob = (id: string) => invoke<Job>("get_job", { id });

/** A URL for an `<img>`, or `null` until the page is rendered. `index` is zero-based. */
export const pageImage = async (id: string, index: number) => {
  const path = await invoke<string | null>("page_image", { id, index });
  return path === null ? null : convertFileSrc(path);
};

/** The page's text, or `null` until it has some. `index` is zero-based. */
export const pageText = (id: string, index: number) =>
  invoke<string | null>("page_text", { id, index });

export const savePageEdit = (id: string, index: number, text: string, force = false) =>
  invoke<Job>("save_page_edit", { id, index, text, force });

export const removeJob = (id: string) => invoke<void>("remove_job", { id });

/** Opens the job's output file in its default app. */
export const openOutput = (id: string) => invoke<void>("open_output", { id });

export const clearFinished = () => invoke<void>("clear_finished");

export const resumeJob = (id: string) => invoke<void>("resume_job", { id });

// Settings

export const getSettings = () => invoke<Settings>("get_settings");

/** Changing the backend stops the running one; start the new one with `runSelfTest`. */
export const setSettings = (settings: Settings) => invoke<void>("set_settings", { settings });

/** Reads the settings, applies `change` and saves them, so screens can't undo each other's changes. */
export const updateSettings = async (change: Partial<Settings>) => {
  const settings = { ...(await getSettings()), ...change };
  await setSettings(settings);
  return settings;
};

/** How many notes in `dir` have never been converted. */
export const countUnconverted = (dir: string) => invoke<number>("count_unconverted", { dir });

/** Watches `dir`, or nothing if `null`. Files already there count as new if `convertExisting`. */
export const setWatchFolder = (dir: string | null, convertExisting: boolean) =>
  invoke<void>("set_watch_folder", { dir, convertExisting });

export const openLog = () => invoke<void>("open_log");

// Updates

/** Asks the release server for a newer version; `null` if this one is the newest. */
export const checkUpdate = () => invoke<UpdateInfo | null>("check_update");

/**
 * Downloads, verifies and installs the update `checkUpdate` found, then restarts the app, so it
 * only returns on failure. Progress comes through `onUpdateProgress`.
 */
export const installUpdate = () => invoke<void>("install_update");

// Events

export const onDownloadProgress = (handler: (progress: Progress) => void): Promise<UnlistenFn> =>
  listen<Progress>("download-progress", (event) => handler(event.payload));

/** Sent with a job's new state after each page, a pause and the output file. */
export const onJobUpdated = (handler: (job: Job) => void): Promise<UnlistenFn> =>
  listen<Job>("job-updated", (event) => handler(event.payload));

/** `total` is 0 if the server doesn't say how big the update is. */
export const onUpdateProgress = (handler: (progress: Progress) => void): Promise<UnlistenFn> =>
  listen<Progress>("update-progress", (event) => handler(event.payload));

export interface WatchScanned {
  /** Jobs were added or removed. */
  changed: boolean;
  /** The files, or the folder, that couldn't be handled. */
  problems: { path: string; message: string }[];
}

/** Sent when a check of the watch folder changed the jobs or failed. */
export const onWatchScanned = (handler: (scan: WatchScanned) => void): Promise<UnlistenFn> =>
  listen<WatchScanned>("watch-scanned", (event) => handler(event.payload));
