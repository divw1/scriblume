// Whether the OCR model is running, shared by the screens that show it.

import { startBackend } from "./api";
import { friendly } from "./errors";

class Engine {
  starting = $state(false);
  /** Why the model didn't start, for a banner with a Retry button. */
  error = $state<string | null>(null);

  async start() {
    this.starting = true;
    this.error = null;
    try {
      await startBackend();
    } catch (e) {
      this.error = friendly(e);
    } finally {
      this.starting = false;
    }
  }

  /** A self-test passed, which starts the model. */
  started() {
    this.starting = false;
    this.error = null;
  }
}

export const engine = new Engine();
