// The job list shared by the Queue and Review screens, kept up to date by `job-updated` events.

import { listJobs, onJobUpdated, type Job } from "./api";

/** Pages read or failed: the pages the worker has finished with. */
export function processed(job: Job): number {
  return job.pages.filter((p) => p !== "Pending").length;
}

export function failed(job: Job): number {
  return job.pages.filter((p) => typeof p === "object").length;
}

class Jobs {
  list = $state<Job[]>([]);
  /** Average seconds per page seen this session, for time estimates; `null` until measured. */
  secsPerPage = $state<number | null>(null);

  #started = false;
  /** Updates that arrive while the list loads. Applied after it, since they are newer. */
  #early: Job[] | null = null;
  /** Removed here, so a late event from the worker doesn't bring them back. */
  #removed = new Set<string>();
  /** Each job's last update: when, how many pages were finished, and whether it was paused. */
  #last = new Map<string, { at: number; processed: number; paused: boolean }>();
  /** The job that most recently finished a page. */
  #current = $state<string | null>(null);

  /** Loads the jobs and starts listening for updates. Safe to call more than once. */
  async init() {
    if (this.#started) return;
    this.#started = true;
    this.#early = [];
    await onJobUpdated((job) => (this.#early ? this.#early.push(job) : this.upsert(job)));
    try {
      this.list = await listJobs();
    } finally {
      const early = this.#early;
      this.#early = null;
      early.forEach((job) => this.upsert(job));
    }
  }

  /**
   * The job the worker is on, as far as the UI can tell: the one that last finished a page if
   * it's still running, otherwise the first unfinished one that isn't paused.
   */
  get active(): Job | undefined {
    const running = (job: Job) => job.output === null && job.paused === null;
    const current = this.list.find((job) => job.id === this.#current);
    return current && running(current) ? current : this.list.find(running);
  }

  get(id: string): Job | undefined {
    return this.list.find((job) => job.id === id);
  }

  upsert(job: Job) {
    if (this.#removed.has(job.id)) return;
    this.#measure(job);
    const index = this.list.findIndex((j) => j.id === job.id);
    if (index === -1) this.list.push(job);
    else this.list[index] = job;
  }

  forget(id: string) {
    this.#removed.add(id);
    this.list = this.list.filter((job) => job.id !== id);
  }

  async reload() {
    this.list = (await listJobs()).filter((job) => !this.#removed.has(job.id));
  }

  #measure(job: Job) {
    const now = Date.now();
    const count = processed(job);
    const last = this.#last.get(job.id);
    const paused = job.paused !== null;
    this.#last.set(job.id, { at: now, processed: count, paused });
    if (count <= (last?.processed ?? 0)) return;
    if (job.output === null && !paused) this.#current = job.id;
    // Timed only from one finished page to the next, so waiting in the queue, a pause or the
    // model loading doesn't count as reading time.
    if (!last || last.processed === 0 || last.paused || paused) return;
    const secs = (now - last.at) / 1000 / (count - last.processed);
    // A moving average, so one slow page (such as the model loading) doesn't dominate.
    this.secsPerPage = this.secsPerPage === null ? secs : 0.7 * this.secsPerPage + 0.3 * secs;
  }
}

export const jobs = new Jobs();
