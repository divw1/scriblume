// Turns the Rust error messages into one sentence plus one suggested action.

import type { CommandError } from "./api";

/** The raw message of whatever a command rejected with. */
export function messageOf(e: unknown): string {
  if (typeof e === "object" && e !== null && "message" in e) {
    return String((e as CommandError).message);
  }
  return String(e);
}

/** The output file changed outside the app; saving again with `force` overwrites it. */
export function isConflict(e: unknown): boolean {
  return typeof e === "object" && e !== null && (e as CommandError).conflict === true;
}

/** Matched in order against the Rust error text (see the `#[error]` attributes). */
const RULES: [RegExp, string][] = [
  [
    /no answer from the tablet/,
    "Can't reach the tablet. Wake it up, check that its file server is on and that it's on the same Wi-Fi, then compare the address. If your Mac just asked for permission, allow it and try again. You can also do that under System Settings > Privacy & Security > Local Network.",
  ],
  [
    /not the address of a tablet/,
    "That isn't an address on your own network. Enter the one the tablet shows, such as 192.168.1.20:8089.",
  ],
  [/not a tablet's file server/, "There's no tablet at this address. Enter the one the tablet shows."],
  [/needs a watch folder/, "Choose a watch folder first. That's where the notes are copied to."],
  [
    /only part of .* came from the tablet|no longer on the tablet/,
    "A note changed or the connection dropped while it was copied. The next check tries again.",
  ],
  [
    /not a valid record of the tablet/,
    "The list of copied notes is damaged. Turn the tablet sync off and on again to start a new one.",
  ],
  [/ran out of memory/, "Not enough memory for this model. Try the Light model in Settings."],
  [
    /llama-server (stopped|was not ready)|could not start|could not load the pdfium/,
    "The model couldn't start. Try the Light model, or open the log file in Settings for details.",
  ],
  [/could not reach/, "Can't reach the model. If you use Ollama, check that it's running."],
  [/no answer within/, "The model took too long to answer. Try again, or switch to the Light model."],
  [/HTTP 404/, "Ollama doesn't have this model any more. Choose another model in Settings."],
  [/not enough disk space/, "Not enough disk space for the model. Free up some space, then retry."],
  [/checksum mismatch/, "The download was damaged. Retry to download it again."],
  [/download of .* (failed|stopped early)/, "The download stopped. Check your internet connection, then retry."],
  [
    /not a readable PDF|could not read .*\.pdf/i,
    "This file can't be read as a PDF. Export the note as a PDF and try again.",
  ],
  [
    /not a supported \.note file|damaged \.note file|could not read .*\.note/i,
    "This .note file can't be read. Export the note as a PDF and add that instead.",
  ],
  [/read no text/, "The model read no text from the sample page. Try the other model."],
  [/is not downloaded/, "The model isn't downloaded yet. Choose it in Settings to download it."],
  [/setup has not finished/, "No model is set up yet. Choose one in Settings."],
  [/model is not running/, "The model isn't running yet. Retry starting it."],
  [
    /update failed: .*read-only/i,
    "Scriblume can't update itself where it is. Move it to your Applications folder, open it from there, then try again.",
  ],
  [/update failed/, "The update failed. Check your internet connection, then try again."],
];

/** A message for people, not developers. Unknown errors keep their text and point to the log. */
export function friendly(e: unknown): string {
  const message = messageOf(e);
  for (const [pattern, text] of RULES) {
    if (pattern.test(message)) return text;
  }
  const sentence = message.charAt(0).toUpperCase() + message.slice(1).replace(/\.?$/, ".");
  return `${sentence} The log file in Settings may have details.`;
}

/** The first problem of a check of the tablet, and how many there were. `null` without any. */
export function describeSyncErrors(errors: string[]): string | null {
  if (errors.length === 0) return null;
  const more = errors.length > 1 ? ` (${errors.length} problems in total; see the log file.)` : "";
  return friendly(errors[0]) + more;
}
