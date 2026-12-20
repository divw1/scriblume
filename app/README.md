# Scriblume — desktop app

Tauri v2 (Rust core) with a Svelte + TypeScript UI. See `docs/specs/2026-12-20-desktop-app-design.md`.

## Development

Requirements: Rust (via [rustup](https://rustup.rs)), Node.js LTS. On Linux you also need the
[Tauri system libraries](https://v2.tauri.app/start/prerequisites/#linux).

```bash
cd app
scripts/fetch-deps.sh macos-arm64   # or windows-x64 / linux-x64: pinned llama.cpp + pdfium
npm install
npm run tauri dev
```

Checks (as in CI):

```bash
npm run check
cd src-tauri && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

## Releases

Pushing a version tag builds the macOS, Windows and Linux installers and attaches them to a draft GitHub Release
(`.github/workflows/release.yml`). The tag must match the version in `src-tauri/tauri.conf.json`, optionally with a
suffix:

```bash
git tag v0.1.0-rc.1 && git push origin v0.1.0-rc.1
```

Bump the version in `tauri.conf.json`, `Cargo.toml` and `package.json` together. The app icon is drawn by
`scripts/make-icon.py`.
