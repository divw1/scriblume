# Scriblume Desktop App — Design

Date: 2026-12-20
Status: Approved design, pending spec review

## Goal

Replace the Python CLI/Tkinter tool with a self-contained, cross-platform desktop app that a
non-technical writing-tablet owner can download, open, and use: no conda, no poppler, no separate
Ollama install required. Notes never leave the machine.

## Sub-projects

This work is split into three sub-projects, each with its own spec → plan → implementation cycle:

1. **Model evaluation** (do first). Compare candidate models on real handwritten pages. Outputs:
   the Standard and Light model picks, the render size, and confirmation that llama.cpp runs
   the chosen models with image input.
2. **App foundation** (this spec). Everything in "v1 scope" below.
3. **Polish & distribution.** Watch folder, auto-update, and any signing that becomes possible
   later. Direct `.note` import and per-page re-run are possible later additions.

## Decisions

| Topic | Decision |
|---|---|
| Backends | Bundled llama.cpp by default; an existing Ollama install can be used optionally. No cloud APIs in v1. |
| Stack | Tauri v2, Rust core, Svelte + TypeScript UI. |
| Platforms | macOS arm64, Windows x64 and Linux x64 from v1. Windows/Linux labelled beta. |
| Signing | None. No Apple Developer account. macOS users must allow the app once (right-click → Open, or Privacy & Security), and the README and release notes explain this. Windows shows a SmartScreen warning. |
| Location | New app lives in `app/` in this repo. The Python version stays until the app reaches feature parity, then moves to `legacy/` or is removed. |

## v1 scope

**In:**
- First-run setup: use Ollama if one is found with a suitable model; otherwise recommend a model tier from total RAM, download it (progress, resume, checksum check), and run a self-test on a bundled sample page.
- Drag-and-drop of PDFs or folders into a queue, with per-page progress.
- Output folder choice. Markdown with YAML frontmatter matching the CLI (`title`, `source`, `created`, `tags`, `ocr_method`) followed by a `# <title>` heading. `tags` drops the model name (`[handwritten, ocr]`) and `ocr_method` holds the model actually used. Plain-text and no-frontmatter options.
- Review view: page image beside its editable text.
- Settings: backend/model choice, output defaults, open log file.

**Out (deferred):** streaming OCR text, GPU detection, rich-text or diff editor, re-running a single page, watch folder, `.note` import, cloud backends, auto-update, code signing.

## Architecture

```
Svelte UI  ──Tauri commands/events──  Rust core  ──HTTP chat API──────────────  llama-server (sidecar)
                                                                                  └─ or Ollama (localhost:11434)
```

The core sends each page to one of two endpoints, sharing the prompt, the image encoding and the
error handling:
- **llama-server:** OpenAI-compatible `/v1/chat/completions`. The context size is set by the app
  when it starts the server (`-c 8192`).
- **Ollama:** its native `/api/chat` with `options.num_ctx: 8192`. Ollama's OpenAI-compatible
  endpoint can't set the context size per request, and the default context is too small for page
  images (see the CLI's context-size fix).

The backends differ only in request shape, base URL, and whether the app manages the process.

### Rust modules

| Module | Responsibility | Depends on |
|---|---|---|
| `pdf` | Render PDF pages to PNG with pdfium (bundled dynamic library per platform). Page count; render with the long edge scaled to the model's pixel size (never DPI-based, since vector exports have huge pages). | pdfium |
| `backend` | `Backend { base_url, model, lifecycle }`. *Managed*: spawn `llama-server` on a free port with the model files, wait for its health endpoint, kill it on app exit. *External*: Ollama, checked for reachability and model availability. `ocr_page(png, prompt) -> Result<String>`. | `models` (paths) |
| `models` | Built-in catalogue of exactly two tiers (Standard, Light): name, Hugging Face URLs (GGUF + mmproj), SHA-256, size, minimum RAM, render size. Resumable download into the app data dir, checksum check, RAM-based recommendation. | — |
| `postprocess` | Rust port of `merge_lines_into_sentences`; Markdown/plain-text assembly with frontmatter. Pure functions. | — |
| `jobs` | Queue and per-page state machine, persistence, retry, progress events to the UI. | `pdf`, `backend`, `postprocess` |

The OCR prompt is carried over unchanged from `native_qwen_ocr.py`.

### UI screens

Setup wizard → Queue → Review → Settings.

## Data flow

1. Adding a PDF creates a job in the app data dir:
   `jobs/<id>/job.json` (source path, settings, per-page state), `pages/NNN.png`, `pages/NNN.md`.
2. Pages are processed **sequentially** (the GPU is the bottleneck). For each page: render → OCR →
   postprocess → write `NNN.md` → update `job.json`. On restart, unfinished jobs resume from the
   first page without a `NNN.md`.
3. When all pages are done, the pages are assembled into the output file and written to the output
   folder **automatically**. Reviewing is optional.
4. On save, the review view writes the edited page text to `NNN.md` and re-assembles the output file.
   If the output file's modification time differs from what the app last wrote, the app asks before
   overwriting.
5. Jobs stay listed until removed. Removing a job deletes its folder. "Clear finished" removes all
   completed jobs.

## Review view

- Left: the page image, zoomable and scrollable. Right: a plain `<textarea>` holding that page's
  post-processed text (what is edited is exactly what is saved).
- Page navigation via arrows and a thumbnail strip.

## Error handling

Each failure shows one clear message and one suggested action. Details go to a log file, which
can be opened from Settings.

| Failure | Behaviour |
|---|---|
| Page OCR fails or times out | One automatic retry. If that fails, the page is marked failed with its reason, the job continues, and the output contains `<!-- page N: OCR failed -->`. |
| `llama-server` won't start, or runs out of memory | Message suggesting the Light model. |
| Download interrupted or checksum mismatch | Resume; on mismatch, delete and re-download. |
| Ollama becomes unreachable mid-job | The current page fails and the job pauses until it is resumed. |
| Low RAM for the chosen tier | Warning before download, with an estimated speed. |

## Testing

- **`postprocess`:** run the existing Python `merge_lines_into_sentences` over a set of inputs and save
  the results as reference fixtures. The Rust port must match them exactly.
- **`pdf`:** render a small committed sample PDF and check page count and image size.
- **`backend` / `jobs`:** run against a fake local HTTP server returning canned responses. Cover
  success, failed page then retry, and quitting mid-job then resuming.
- **`models`:** download from a local fake server, covering resume and checksum mismatch.
- **CI:** all of the above on macOS, Windows and Linux.
- **Real models:** a short manual checklist before each release (setup, one print page, one cursive
  page, review edit and save).

## Build & distribution

- `llama-server` prebuilt binaries are pinned to one llama.cpp release. CI downloads them per
  target (macOS arm64 Metal, Windows x64 Vulkan, Linux x64 Vulkan) and bundles them as a Tauri sidecar.
- pdfium prebuilt libraries are pinned and bundled the same way.
- GitHub Actions with `tauri-action` builds a `.dmg`, a Windows installer and an `.AppImage` on
  version tags and publishes them to GitHub Releases.
- Existing CI (shellcheck etc.) stays while the Python version exists.

## Dependencies on sub-project 1 (model evaluation)

Resolved. See `2026-12-20-model-evaluation-results.md` for the data, exact files and checksums.
- **Standard:** Qwen3-VL 8B Instruct (Q4_K_M + Q8_0 mmproj, 5.8 GB, 16 GB RAM), rendered at a 2048 px long edge.
  Provisional for cursive, since no cursive pages were tested.
- **Light:** GLM-OCR (Q8_0 + Q8_0 mmproj, 1.4 GB, 8 GB RAM), rendered at a 1536 px long edge. The render size is
  set per model in the catalogue, not globally.
- **llama.cpp:** pinned to build `b13544`. Both models were verified with image input through `/v1/chat/completions`,
  with the same accuracy and speed as Ollama.
- **Thinking:** not applicable, because neither model is a thinking model.

## Risks

- **No macOS signing:** first launch is a hurdle for non-technical users. Mitigated with clear
  instructions; revisit if the user base grows.
- **llama.cpp vision support** varies by model. This is verified in sub-project 1 before it is relied on.
- **Windows/Linux GPU variety:** Vulkan covers most GPUs, but CPU-only machines will be slow. The
  app sets expectations up front rather than failing.
