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
