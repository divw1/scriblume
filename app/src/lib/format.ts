// Small formatting helpers for paths, sizes and durations.

/** The file name of a macOS, Linux or Windows path. */
export function basename(path: string): string {
  return path.split(/[\\/]/).pop() ?? path;
}

export function formatBytes(bytes: number): string {
  if (bytes >= 1e9) return `${(bytes / 1e9).toFixed(1)} GB`;
  return `${Math.max(1, Math.round(bytes / 1e6))} MB`;
}

/** A rough, honest duration: "under a minute", "about 4 min", "about 1 h 20 min". */
export function formatDuration(seconds: number): string {
  if (seconds < 60) return "under a minute";
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return `about ${minutes} min`;
  const h = Math.floor(minutes / 60);
  const m = minutes % 60;
  return m === 0 ? `about ${h} h` : `about ${h} h ${m} min`;
}

export const countNotes = (count: number) => (count === 1 ? "1 note" : `${count} notes`);

/** What a check of the tablet did. */
export const describeCopied = (count: number) =>
  count === 0 ? "no new or changed notes" : `${countNotes(count)} copied`;
