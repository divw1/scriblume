# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

**Scriblume** is a cross-platform desktop app that converts handwritten PDFs (from writing tablets or any app with
digital handwriting) and `.note` files to Markdown with a vision model running locally.

Tauri v2 (Rust core in `app/src-tauri/`) with a Svelte + TypeScript UI. It bundles llama.cpp's `llama-server` and
pdfium, downloads one model on first run (Standard: Qwen3-VL 8B, Light: GLM-OCR), and can use an existing Ollama
instead.

- Design: `docs/specs/2026-12-20-desktop-app-design.md`
- Plan (milestones M0–M9): `docs/plans/2026-12-20-desktop-app.md`
- Model choices, render sizes, checksums: `docs/specs/2026-12-20-model-evaluation-results.md`

## Setup

In each checkout or worktree (the downloaded libraries are git-ignored):

```bash
cd app
scripts/fetch-deps.sh macos-arm64   # or windows-x64 / linux-x64
npm install
npm run tauri dev
```

Checks (all must pass before pushing; CI also runs `shellcheck` on every `*.sh` file, and runs on macOS only after
merging to `main`, not on PRs):

```bash
(cd app && npm run check)
(cd app/src-tauri && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test)
```

## Architecture

**Pipeline** (all in `app/src-tauri/src/`):
1. `source.rs`: file → per-page PNGs, at a fixed long-edge pixel size per model. It picks the reader: `pdf.rs` (pdfium)
   or `note.rs` (our own, for an undocumented format; check changes with a real file, which never goes in the repo).
2. `backend.rs`: each image → the managed `llama-server` (OpenAI-style API) or Ollama (native `/api/chat`), with the
   prompt from `prompt.txt`. A follow-up question then asks which headings and labels are printed (not for GLM-OCR,
   which can only transcribe). Asking that in the main prompt didn't work reliably.
3. `postprocess.rs`: `mark_printed` turns those into headings and bold labels. `merge_lines` joins lines that end
   mid-sentence (line doesn't end with punctuation), keeping list items (`→`, `①–⑳`, `-`, `•`, numbered) and blank
   lines. Expected behaviour is in `tests/fixtures/postprocess.json`; edit it by hand to change the behaviour.
4. `jobs.rs`: on-disk job queue (resume after quit, retries, review edits, conflict check by SHA-256), writes the
   output file. A new version of a file takes over the text of the pages that look the same (`fingerprints` in
   `source.rs`), so only the others are read. For that, "Clear finished" hides a file's latest job and "Remove" deletes it.

`watch.rs` checks the watch folder every minute, queues new and changed files, and keeps `watched.json` (which file
gave which output). With an output folder, outputs get the subfolders of the watch folder, and unedited ones move along
with their note (`move_output` in `jobs.rs`). A `.note` and a PDF of the same name share one output, and the `.note` is
the one converted.

`tablet.rs` checks a writing tablet's built-in file server every 5 minutes (GET requests only) and copies new and changed
notes to the watch folder, which does the rest. `tablet.json` keeps which versions were seen and where they were
saved, so that only a note's own earlier version is replaced. The server is undocumented; its format is described in the module.

`tray.rs` keeps the app running after its window is closed, if the user wants that (`keep_running` in the settings).
`unload_when_idle` in `app.rs` stops the model after 10 minutes without work; the next job starts it again.

`models.rs` holds the model catalogue and downloads, `settings.rs` the settings, `app.rs` the app state, and
`commands.rs` the thin Tauri command layer.

## Notes

- Rust is installed via Homebrew's `rustup`, which isn't on PATH by default. If `cargo` is missing, use `PATH="/opt/homebrew/opt/rustup/bin:$PATH"`.
- Keep the Tauri command layer thin: logic lives in plain Rust modules with unit tests.
- Render pages at a fixed long-edge pixel size, never by DPI (vector exports have huge pages).
- Releases: pushing a `v*` tag runs `.github/workflows/release.yml`, which attaches the installers to a draft GitHub Release.
- Updates: publishing the draft attaches `latest.json`, which the app reads from the newest published (non-pre-)release.
  Updates are signed, so `tauri build` needs `TAURI_SIGNING_PRIVATE_KEY` and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`
  (repo secrets); the app checks them against the public key in `tauri.conf.json`.
- Work is tracked in Linear team OCR. PR titles start with the ticket ID, e.g. `[OCR-3] ...`. The repo is public: reference tickets by ID only.
- `tools/eval_models.py` scores models and render sizes against hand-corrected pages in the git-ignored `eval/`
  folder, via Ollama or llama-server. It needs `pymupdf`. Personal handwriting and its OCR output never go in the repo.

## OCR Quality Notes

**Print handwriting vs cursive:** Print is dramatically better. Cursive causes frequent word substitutions (e.g. "Flakey"→"Flare", "Connect"→"Command", "team"→"stream") that prompting didn't fix. Print handwriting produces near-perfect output. Recommend writing in print. The cursive notes here come from earlier models. On one cursive page of about 205 words (2026-12-28), Standard got about 5 words wrong and Light about 25, including numbers and names. Both sometimes swap in a different word that still fits the sentence.

**Vector vs normal PDF export:** Tested both for print and cursive — zero quality difference in either case. Use normal export.

**Prompt changes that helped (cursive):**
- Preserving first-person "I" at the start of bullet points
- Capturing marginal/parenthetical annotations (e.g. "(especially)", "(coverage)")
- Keeping circled numbers (①②③) and arrows (→) intact
- Not normalising technical terms and file extensions

**Remaining cursive errors** (prompting didn't fix them):
- Visually similar cursive word substitutions
- Phantom characters added to words (e.g. "Architect" → "Architected")
- File extensions misread (e.g. `.xy` → `.txt`)
- Multi-line list structure occasionally garbled

## Output Format

Markdown with YAML frontmatter (values quoted, so any file name gives valid YAML), designed for Obsidian:
```yaml
---
title: "filename"
source: "filename.pdf"
created: YYYY-MM-DD
tags: [handwritten, ocr]
ocr_method: "Qwen3-VL 8B Instruct"
---

# filename

## Page 1
```
Single-page PDFs have no page headings. Plain-text output and no-frontmatter are settings.
