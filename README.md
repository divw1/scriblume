<p align="center"><img src="app/src-tauri/icons/128x128@2x.png" width="128" alt="Scriblume icon"></p>

# Scriblume

Turn handwritten notes into Markdown on your own computer, so you can search, edit and keep them in Obsidian. A model on
your machine reads your handwriting, and your notes are never uploaded.

- **PDFs** from a writing tablet, or from any other app that saves digital handwriting as PDF.
- **`.note` files** (Supernote), without exporting them first. Tested with a note from a Manta; other recent models
  should work too, but haven't been tested.
- **Automatic, if you like.** Scriblume can watch a folder and convert new and changed notes, and copy them from some
  writing tablets over Wi-Fi.
- **Easy to check.** Compare each page with its text side by side, and correct what the model got wrong.

## Download

Get the installer for your system from the [latest release](https://github.com/divw1/scriblume/releases/latest):

| System | File | Status |
|---|---|---|
| macOS 13.3 or later, Apple Silicon (M1 or newer) | `Scriblume_<version>_aarch64.dmg` | Tested |
| Windows 10 or 11, 64-bit | `Scriblume_<version>_x64-setup.exe` | Beta |
| Linux, 64-bit (Ubuntu 22.04 or similar) | `Scriblume_<version>_amd64.AppImage` | Beta |

**System requirements:**

- **Memory:** 8 GB RAM for the Light model, 16 GB for the Standard model. The app recommends one on first run.
- **Disk:** about 100 MB for the app, plus 1.4 GB (Light) or 5.8 GB (Standard) for the model.
- **GPU:** Apple Silicon on macOS. On Windows and Linux, a GPU with up-to-date Vulkan drivers; without one the app
  falls back to the CPU, which is much slower.

### First launch

The app isn't signed with an Apple or Microsoft developer certificate, so the first launch shows a warning. This is
expected for a free open-source app; you only have to do it once.

**macOS:**

1. Open the `.dmg` and drag Scriblume into Applications.
2. Double-click Scriblume. macOS says it can't verify the app: click **Done**.
3. Open **System Settings → Privacy & Security**, scroll down to the message about Scriblume and click
   **Open Anyway**. Confirm with your password or Touch ID.

On macOS 13 and 14 you can instead right-click (or Control-click) Scriblume in Applications, choose **Open**, then
**Open** again.

**Windows:** run the installer. If SmartScreen says "Windows protected your PC", click **More info**, then
**Run anyway**.

**Linux:** make the AppImage executable and run it:

```bash
chmod +x Scriblume_*.AppImage
./Scriblume_*.AppImage
```

If it complains about FUSE, install it with `sudo apt install libfuse2` (Ubuntu 22.04) or
`sudo apt install libfuse2t64` (Ubuntu 24.04).

## Using Scriblume

1. **Pick a model.** On first run the app suggests one for your computer and downloads it:
   - **Standard** (Qwen3-VL 8B): the most accurate. Needs 16 GB of RAM; about 30 seconds per page.
   - **Light** (GLM-OCR): about three times faster and fits in 8 GB, but makes more mistakes.

   Already running [Ollama](https://ollama.com) with `qwen3-vl:8b-instruct` or `glm-ocr`? The app offers to use it
   instead, with no download.
2. **Add PDFs or `.note` files.** Drop them on the window or click **Add files…**. They're processed one after another; you can quit
   at any time and the app picks up where it left off.
3. **Review.** Check each page next to its image and fix what the model got wrong. Saving updates the output file.

To convert notes without adding them by hand, choose a **watch folder** in **Settings**, such as the one your tablet
syncs to. While the app is open it checks that folder every minute and converts new and changed files. If a folder holds
a `.note` file and a PDF of the same name, only the `.note` file is converted.

Scriblume can keep doing that after you close its window. It asks the first time, and you can change it in **Settings**.
Its icon in the menu bar (macOS) or system tray (Windows, Linux) opens the window again, or quits. If your Linux desktop
doesn't show such icons, start Scriblume again to get the window back. After 10 minutes without work, the app unloads
the model from memory and loads it again for the next note.

Some writing tablets can show their files in a browser on the same Wi-Fi. Scriblume can copy new and changed notes from
such a tablet to your watch folder by itself, without a cloud service. Turn on the tablet's file server, then enter the
address it shows under **Sync from tablet** in **Settings**. The app checks the tablet every 5 minutes while both are on.
Close a note on the tablet first, so that your latest writing is saved.

Only the notes folder is copied, and nothing on the tablet is changed. If your watch folder already has a different file
with the same name, that file is kept and the tablet's note is saved beside it. The connection isn't encrypted, so only
use it on a network you trust. On a Mac, allow Scriblume to find devices on your local network when asked.

When a file changes, only its new and changed pages are read. The other pages keep their text, including your
corrections in the app, and the new version replaces the earlier output. If you edited that output outside the app, or a
page you corrected was changed or removed, your file is kept and the new version is saved beside it.

To reuse pages, the app keeps their text on your computer, also after **Clear finished**. **Remove** deletes it for that
file. If the file is no longer in the list, add it again first.

If the app can't read a `.note` file, for example after an update of the tablet, export the note as a PDF. Files from
the oldest devices, and `.note` files from other apps, aren't supported.

The output goes next to each file, or to a folder you choose. In that folder, notes from the watch folder keep their
subfolders: `Work/Plan.note` becomes `Work/Plan.md`. If you move a note to another subfolder, its output moves along,
unless you edited it outside the app. In **Settings** you can switch models, choose plain text instead of Markdown, and
turn the frontmatter off.

### Output

A Markdown file with YAML frontmatter, ready for Obsidian:

```markdown
---
title: "Meeting notes"
source: "Meeting notes.pdf"
created: 2026-12-20
tags: [handwritten, ocr]
ocr_method: "Qwen3-VL 8B Instruct"
---

# Meeting notes

## Page 1

…
```

Single-page notes have no page headings. A page the model couldn't read gets a `<!-- page N: OCR failed -->` marker
that you can fill in during review.

Printed headings on a page, such as those of a journal template, become Markdown headings, and printed labels such as
"Date" become bold. This needs the Standard model: Light can't tell print from handwriting.

### Tips for good results

- **Write in print.** Print handwriting comes out nearly perfect. Cursive works, but the models swap similar-looking
  words (for example "team" → "stream"), and no setting fixes that.
- **Use the normal PDF export.** Vector export gives the same results with much bigger files.

## Building from source

You need [Rust](https://rustup.rs) and [Node.js](https://nodejs.org). Then:

```bash
git clone https://github.com/divw1/scriblume
cd scriblume/app
scripts/fetch-deps.sh macos-arm64   # or windows-x64 / linux-x64: downloads llama.cpp and pdfium
npm install
npm run tauri dev
```

On Linux you also need the WebKitGTK development packages; see `.github/workflows/ci.yml` for the list.

Checks, as run in CI:

```bash
cd app && npm run check
cd app/src-tauri && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

`tools/eval_models.py` compares models and render sizes against hand-corrected pages; see the comment at its top.

## Acknowledgements

Scriblume is built with [Tauri](https://tauri.app) and [Svelte](https://svelte.dev), and bundles
[llama.cpp](https://github.com/ggml-org/llama.cpp) to run the models and [PDFium](https://pdfium.googlesource.com/pdfium/)
(builds by [pdfium-binaries](https://github.com/bblanchon/pdfium-binaries)) to read PDFs. The models are
[Qwen3-VL 8B Instruct](https://huggingface.co/Qwen/Qwen3-VL-8B-Instruct-GGUF) by the Qwen team at Alibaba and
[GLM-OCR](https://huggingface.co/ggml-org/GLM-OCR-GGUF) by Z.ai. Each is under its own license.

The `.note` reader was written with the help of [supernote-tool](https://github.com/jya-dev/supernote-tool) by jya-dev,
which documents much of the format in its code.

Scriblume itself is [MIT licensed](LICENSE).
