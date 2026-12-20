#!/usr/bin/env bash
# Download the pinned llama.cpp server and pdfium library for one target into src-tauri/resources/.
# Usage: scripts/fetch-deps.sh <macos-arm64|windows-x64|linux-x64>
set -euo pipefail

LLAMA_BUILD=b13544
PDFIUM_BUILD=chromium/8206

case "${1:-}" in
  macos-arm64)
    llama_asset="llama-$LLAMA_BUILD-bin-macos-arm64.tar.gz"
    llama_sha=16a5f91dcf31f1941d7e24ede420409e88072ee3c41b217eec767e380012693e
    pdfium_asset=pdfium-mac-arm64.tgz
    pdfium_sha=ff8b91a67548f723170700a4b6ca68d4facf40c12996b503f33b7a8b440fbc45
    pdfium_lib=lib/libpdfium.dylib ;;
  windows-x64)
    llama_asset="llama-$LLAMA_BUILD-bin-win-vulkan-x64.zip"
    llama_sha=4c2326b435808cb7735df249c524d0ffd97653654bdd6f478c93d69dc18986c3
    pdfium_asset=pdfium-win-x64.tgz
    pdfium_sha=6b24b1d1247e2471ef90042546ec8500bffc3d6948b03c367bc148e87dd45489
    pdfium_lib=bin/pdfium.dll ;;
  linux-x64)
    llama_asset="llama-$LLAMA_BUILD-bin-ubuntu-vulkan-x64.tar.gz"
    llama_sha=f71977bed9f09681a2b99891d34a46053f6a5b34a760cf4fb1e237dea433dd2d
    pdfium_asset=pdfium-linux-x64.tgz
    pdfium_sha=d9a0530e58ba813240eb699ad47c1c699e4dd6f967941b4a76ca1e9e61f38d89
    pdfium_lib=lib/libpdfium.so ;;
  *)
    echo "usage: $0 <macos-arm64|windows-x64|linux-x64>" >&2
    exit 1 ;;
esac

resources="$(cd "$(dirname "$0")/.." && pwd)/src-tauri/resources"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# fetch <url> <sha256> <file>: download and verify a checksum
fetch() {
  curl -fsSL -o "$3" "$1"
  local actual
  actual="$( (sha256sum "$3" 2>/dev/null || shasum -a 256 "$3") | cut -d' ' -f1)"
  if [[ "$actual" != "$2" ]]; then
    echo "checksum mismatch for $1: got $actual" >&2
    exit 1
  fi
}

# llama.cpp: keep the folder that holds llama-server (it ships with its shared libraries)
fetch "https://github.com/ggml-org/llama.cpp/releases/download/$LLAMA_BUILD/$llama_asset" "$llama_sha" "$work/$llama_asset"
mkdir -p "$work/llama"
case "$llama_asset" in
  *.zip)
    if command -v unzip >/dev/null; then
      unzip -q "$work/$llama_asset" -d "$work/llama"
    else
      # Git Bash on Windows has no unzip; Windows' own tar.exe (bsdtar) extracts zip files
      /c/Windows/System32/tar.exe -xf "$(cygpath -m "$work/$llama_asset")" -C "$(cygpath -m "$work/llama")"
    fi ;;
  *) tar -xzf "$work/$llama_asset" -C "$work/llama" ;;
esac
server="$(find "$work/llama" -name 'llama-server' -o -name 'llama-server.exe' | head -n 1)"
rm -rf "$resources/llama"
mkdir -p "$resources"
mv "$(dirname "$server")" "$resources/llama"
# drop the other llama.cpp tools; keep llama-server, shared libraries and the license
find "$resources/llama" -type f ! -name 'llama-server*' ! -name '*.dylib' ! -name '*.so*' ! -name '*.dll' ! -name 'LICENSE*' -delete
find "$resources/llama" -name '*-impl.*' ! -name '*llama-server-impl.*' -delete
# The bundler copies a symlink as a full file. Drop the links used only at build time (libggml.dylib ->
# libggml.1.dylib), then turn each link the binaries load (libggml.1.dylib -> libggml.1.3.0.dylib) into the file.
find "$resources/llama" -type l | while read -r link; do
  if [[ -L "$(dirname "$link")/$(readlink "$link")" ]]; then rm "$link"; fi
done
find "$resources/llama" -type l | while read -r link; do
  mv "$(dirname "$link")/$(readlink "$link")" "$link"
done

# pdfium: keep only the shared library and its licenses
fetch "https://github.com/bblanchon/pdfium-binaries/releases/download/$PDFIUM_BUILD/$pdfium_asset" "$pdfium_sha" "$work/$pdfium_asset"
mkdir -p "$work/pdfium"
tar -xzf "$work/$pdfium_asset" -C "$work/pdfium"
rm -rf "$resources/pdfium"
mkdir -p "$resources/pdfium"
mv "$work/pdfium/$pdfium_lib" "$work/pdfium/LICENSE" "$work/pdfium/licenses" "$resources/pdfium/"

echo "llama.cpp $LLAMA_BUILD and pdfium $PDFIUM_BUILD ready in $resources"
