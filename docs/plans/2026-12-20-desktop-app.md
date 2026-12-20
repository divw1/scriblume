# Plan: Sub-project 2 — Desktop app foundation

Spec: `docs/specs/2026-12-20-desktop-app-design.md`
Model decisions: `docs/specs/2026-12-20-model-evaluation-results.md`

## Ground rules

- Every milestone ends in a PR. Before each push, run the `code-review` skill and a simplicity check
  ("is this simple and clean, or can it be simpler?"), and report both.
- Pure logic is test-driven: test first, then the code.
- The app lives in `app/`. The Python tool stays untouched until milestone 9.
- No feature beyond the spec's v1 scope. Anything new goes into a "later" list, not into the code.

## Layout

```
app/
  package.json, vite.config.ts, src/          Svelte + TypeScript UI
  scripts/fetch-deps.sh                       downloads pinned llama.cpp + pdfium for a target
  src-tauri/
    Cargo.toml, tauri.conf.json
    resources/                                 (git-ignored) llama/, pdfium/, sample.pdf (committed)
    src/
      main.rs        Tauri setup, state, command registration
      commands.rs    thin Tauri command/event layer (no logic)
      settings.rs    settings.json load/save
      postprocess.rs line merging + document assembly (pure)
      pdf.rs         page count + render to PNG (pdfium)
      models.rs      catalogue, download (resume + sha256), RAM recommendation
      backend.rs     managed llama-server / external Ollama, ocr_page()
      jobs.rs        on-disk job store, sequential worker, retry, resume
    tests/fixtures/  postprocess cases, sample PDF
```

**Key crates:**
- `tauri` 2 and `tauri-plugin-dialog`, for folder and file pickers.
- `pdfium-render`, which loads the bundled pdfium library at runtime.
- `reqwest` (rustls) and `tokio`.
- `serde` and `serde_json`, `sha2`, `sysinfo` (for total RAM), and `tracing` with `tracing-appender` for the log file.
- `wiremock` (dev-only), as the fake HTTP server in tests.

**Sidecar choice:** llama.cpp's release ships `llama-server` together with its shared libraries.
Tauri's `externalBin` only bundles single binaries, so the whole extracted folder is bundled
as a **resource** (`resources/llama/`), and the app starts it with `std::process::Command`. That
needs no shell plugin and no capability rules for it.

## Milestones

### M0 — Scaffold and CI
1. `create-tauri-app` with Svelte + TS in `app/`, trimmed to a single blank window titled "Scriblume".
2. `app/scripts/fetch-deps.sh <target>` (targets: `macos-arm64`, `windows-x64`, `linux-x64`). It downloads:
   - llama.cpp `b13544`: `bin-macos-arm64`, `bin-win-vulkan-x64` or `bin-ubuntu-vulkan-x64`.
   - pdfium `chromium/8206`: `pdfium-mac-arm64`, `pdfium-win-x64` or `pdfium-linux-x64`.

   Each download is checked against its pinned SHA-256 and extracted to `src-tauri/resources/`.
   Add the resource paths to `tauri.conf.json`.
3. CI: add an `app` job (macOS, Windows, Ubuntu matrix): fetch deps, `cargo fmt --check`, `cargo clippy -D warnings`,
   `cargo test`, `npm run check`. Keep the existing Python lint job.
4. **Done when:** `npm run tauri dev` opens the blank window on the Mac, and CI is green on all three OSes.

### M1 — `postprocess` (pure)
1. `tools/make_postprocess_fixtures.py` runs the Python `merge_lines_into_sentences` over about 25 inputs.
   The inputs cover arrows, circled numbers, `-`/`•` bullets, numbered items, empty lines, mid-sentence
   breaks, and lines ending in punctuation. The script writes `tests/fixtures/postprocess.json`.
2. Port to `postprocess::merge_lines(&str) -> String`. The test iterates over the fixtures and must match exactly.
3. `postprocess::assemble(pages: &[PageText], opts: &OutputOptions, meta: &Meta) -> String`:
   - Markdown output: YAML frontmatter matching the CLI (`title`, `source`, `created`, `tags`, `ocr_method`) followed by a `# <title>` heading. `tags` drops the model name (`[handwritten, ocr]`) and `ocr_method` holds the model actually used, unless turned off, and
     `## Page N` headers only when there are several pages.
   - Text output: `--- Page N ---` separators, as in the CLI today.
   - Failed pages: `<!-- page N: OCR failed -->`.

   Unit tests cover each branch.
4. **Done when:** all tests are green.

### M2 — `pdf`
1. `pdf::Renderer::new(lib_dir)` binds to pdfium. `page_count(path)` returns the number of pages, and
   `render(path, page, long_edge_px) -> Vec<u8>` returns PNG bytes, with the long edge scaled to the given size.
2. Commit a small 2-page sample PDF (`resources/sample.pdf`, also used for the setup self-test).
3. Tests: page count is 2; the rendered PNG's long edge equals the requested size; a missing file returns an error.
4. **Done when:** tests are green on all three OSes in CI.

### M3 — `models` and `settings`
1. `models::CATALOGUE`: Standard (Qwen3-VL 8B, 2048 px, 16 GB) and Light (GLM-OCR, 1536 px, 8 GB). Each entry has
   both files' URLs, sizes and SHA-256 values from the results doc.
2. `models::recommend(total_ram) -> Tier`: Standard if RAM is at least 16 GB, otherwise Light. It also
   returns a "may be slow" flag for machines under 8 GB.
3. `models::download(tier, dir, progress_cb)`:
   - Writes to a `*.part` file and resumes with an HTTP `Range` request.
   - Checks the SHA-256, then renames the file into place.
   - On a checksum mismatch, deletes the part file and returns an error.
4. `settings.rs`: a `Settings { backend, output_dir, format, frontmatter }` stored in the app data folder as
   `settings.json`, with defaults and a round-trip test.
5. Tests with `wiremock`: full download; resume after a partial `.part` file (the `Range` header is sent);
   a checksum mismatch deletes the file and returns an error.
6. **Done when:** tests are green.

### M4 — `backend`
1. `Backend::ocr_page(png, prompt) -> Result<String>`, `temperature: 0`, 300 s timeout. Two request shapes:
   - Managed: `{base_url}/v1/chat/completions` with a base64 `image_url`.
   - Ollama: `localhost:11434/api/chat` with `images: [base64]`, `options.num_ctx: 8192` and `stream: false`. The prompt is the CLI's `OCR_PROMPT`, copied
   into `prompt.txt` and included at compile time.
2. `Managed::start(llama_dir, tier, models_dir)`:
   - Picks a free port and starts `llama-server -m … --mmproj … -c 8192 --host 127.0.0.1 --port …`.
   - Polls `/health` until it's ready, giving up after 120 s.
   - Sends stdout and stderr to the log file.
   - `Drop` kills the process, and the app's exit hook calls `stop()`.
3. `External::detect()`: `GET localhost:11434/api/tags`. Returns the first installed model from a known list
   (`qwen3-vl:8b-instruct`, `glm-ocr`, …), or none.
4. Tests:
   - `wiremock` as each chat endpoint: success, HTTP 500, timeout; the Ollama request carries `num_ctx`.
   - Detection with and without Ollama present.
   - An `#[ignore]` integration test that starts the real `llama-server` with the Light model, run by hand.
5. **Done when:** unit tests are green and the ignored test passes on the Mac.

### M5 — `jobs`
1. On-disk store: `jobs/<id>/job.json` (source, settings snapshot, model, per-page `Pending | Done | Failed(reason)`,
   output path, output mtime), plus `pages/NNN.png` and `pages/NNN.md`.
2. A single worker task processes jobs in order, one page at a time:
   - render, OCR, `merge_lines`, write `NNN.md`, update `job.json`;
   - on failure, retry once, then mark the page `Failed`;
   - if the backend is unreachable, pause the job;
   - send a `job-updated` event after each page.
3. When every page is `Done` or `Failed`, `assemble` the pages, write the output file, and record its mtime.
4. On app start, load all jobs and queue unfinished ones from their first page without an `NNN.md`.
5. `save_page_edit(job, page, text)`: write `NNN.md`, then re-assemble. If the output file's current mtime
   differs from the recorded one, return `Conflict` (the UI asks, then calls again with `force`).
6. `remove_job` deletes the job's folder; `clear_finished` removes all completed jobs.
7. Tests use a fake backend (a trait object) and the sample PDF:
   - all pages succeed and the output is written;
   - one page fails twice, so the output has the failure marker;
   - stopping the worker mid-job and restarting resumes at the right page;
   - an edit with an externally changed output file returns `Conflict`.
8. **Done when:** tests are green.

### M6 — Tauri command layer
Thin wrappers only. Each command maps one-to-one to a method of `App` (`app.rs`), which holds the
settings, the job store and the running backend with its worker. Typed TypeScript wrappers are in
`src/lib/api.ts`.
- **Setup:** `get_setup_state`, `start_download(tier)`, `run_self_test(backend)`, `start_backend`.
  The backend is saved only after its self-test passes, which also starts it; `start_backend` starts
  the saved one on later launches.
- **Jobs:** `add_file(path)`, `list_jobs`, `get_job(id)`, `page_image(id, n)` (a path for the asset
  protocol), `page_text(id, n)`, `save_page_edit(...)`, `remove_job`, `clear_finished`, `resume_job`.
- **Settings:** `get_settings`, `set_settings`, `open_log`.
- **Events:** `download-progress`, `job-updated`.

**Done when:** each command is used by a UI screen, or explicitly deferred.

### M7 — UI
1. **Setup wizard:**
   - Offers Ollama if detected.
   - Otherwise shows the recommended tier (with an honest speed note) and lets you pick the other tier.
   - Download progress with a retry button, then the self-test result, then the Queue.
2. **Queue:**
   - Drop zone plus an "Add files" button, and an output folder picker.
   - Per-job rows with page progress, status, and Open / Review / Remove buttons.
   - A "Clear finished" button.
3. **Review:**
   - Page image on the left (zoom/scroll), `<textarea>` on the right, page arrows and a thumbnail strip.
   - Save button, and a conflict dialog.
4. **Settings:** backend/model, output format, frontmatter toggle, open log.
5. Plain CSS, light and dark following the OS, and no UI framework.
6. **Done when:** the manual flow works on the Mac: setup, add a PDF, output written, review edit, save.

### M8 — Packaging
1. A `release.yml` workflow runs on `v*` tags. For each target it runs fetch-deps, then `tauri-action`, then
   uploads the `.dmg`, the NSIS `.exe` and the `.AppImage` to a draft GitHub Release.
2. App icon, bundle identifier and version, all set in `tauri.conf.json`.
3. README: a download section, the unsigned-app first-launch steps for macOS (right-click → Open) and
   Windows (SmartScreen: More info → Run anyway), and Windows/Linux marked beta.
4. **Done when:** a test tag produces the three installers, and the `.dmg` installs and runs on the Mac.

### M9 — Parity and retire the Python version
1. Run the manual release checklist: fresh setup (Light and Standard), a print page, a multi-page PDF, a
   vector-export PDF, review edit, quit mid-job and resume, Ollama mode.
2. Compare the output against the CLI on a private multi-page print sample. It should have the same structure and frontmatter
   keys; `tags`/`ocr_method` values and model noise may differ.
3. A separate PR moves the Python files to `legacy/`, updates the README and CLAUDE.md, and drops the
   Python CI job.

## Risks to watch

| Risk | Where | Response |
|---|---|---|
| macOS blocks the bundled `llama-server` or its dylibs (quarantine, unsigned) | M4/M8 | Test on a downloaded `.dmg`, not just a dev build. If it's blocked, start it with the dylib path set relative to the binary and document the fix. |
| llama.cpp Windows/Linux builds need a Vulkan runtime that the machine lacks | M8 | Detect the start-up failure and show "GPU driver missing, falling back to CPU (slow)". `llama-server` falls back to CPU itself. |
| An orphaned `llama-server` after a crash | M4 | Write a PID file. On start, kill a leftover process from that PID if it's still a llama-server. |
| pdfium-render API differences between versions | M2 | Pin crate and library versions together. |

## Later (not v1)
Watch folder, auto-update, `.note` import, per-page re-run, streaming, cloud backends, cursive re-check of the
Standard tier.
