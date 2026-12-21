// A newer version of the app, shared by the notice on the Files screen and Settings.

import { checkUpdate, installUpdate, onUpdateProgress, type UpdateInfo } from "./api";
import { engine } from "./engine.svelte";
import { friendly } from "./errors";

class Updates {
  /** The newer version the last check found. */
  available = $state<UpdateInfo | null>(null);
  /** The notice on the Files screen was closed. Settings still offers the update. */
  dismissed = $state(false);
  checking = $state(false);
  /** A check asked for in Settings found nothing newer. */
  upToDate = $state(false);
  installing = $state(false);
  /** The download's progress from 0 to 1, or `null` if its size is unknown. */
  progress = $state<number | null>(null);
  error = $state<string | null>(null);

  /** The check on start is `quiet`: being offline is no reason for an error message. */
  async check(quiet = false) {
    this.checking = true;
    this.error = null;
    this.upToDate = false;
    try {
      this.available = await checkUpdate();
      this.upToDate = !quiet && this.available === null;
    } catch (e) {
      if (!quiet) this.error = friendly(e);
    } finally {
      this.checking = false;
    }
  }

  /** Resolves only on failure: on success the app restarts into the new version. */
  async install() {
    this.installing = true;
    this.progress = null;
    this.error = null;
    const unlisten = await onUpdateProgress(({ done, total }) => {
      this.progress = total > 0 ? done / total : null;
    });
    try {
      await installUpdate();
    } catch (e) {
      this.error = friendly(e);
      // Installing stops the model; this starts it again, or does nothing if it still runs.
      engine.start();
    } finally {
      unlisten();
      this.installing = false;
    }
  }
}

export const updates = new Updates();
