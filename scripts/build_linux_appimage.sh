#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT/windows"

# AppImage tools can run without FUSE; this keeps the build usable in a
# locked-down user session while still allowing callers to override the value.
export APPIMAGE_EXTRACT_AND_RUN="${APPIMAGE_EXTRACT_AND_RUN:-1}"

# sherpa-onnx-sys's build script uses ureq without SOCKS proxy support. When a SOCKS
# proxy is configured locally, pre-fetch the static archive via curl into SHERPA_ONNX_ARCHIVE_DIR.
if [[ -z "${SHERPA_ONNX_ARCHIVE_DIR:-}" && -z "${SHERPA_ONNX_LIB_DIR:-}" ]]; then
  proxy_env="${HTTPS_PROXY:-${https_proxy:-${ALL_PROXY:-${all_proxy:-}}}}"
  if [[ "$proxy_env" == socks* ]]; then
    SHERPA_ONNX_VERSION="${SHERPA_ONNX_VERSION:-2.0.3}"
    SHERPA_ARCHIVE_NAME="sherpa-onnx-v${SHERPA_ONNX_VERSION}-linux-x64-static-lib.tar.bz2"
    SHERPA_CACHE_DIR="$ROOT/windows/src-tauri/target/sherpa-onnx-archive"
    mkdir -p "$SHERPA_CACHE_DIR"
    if [[ ! -f "$SHERPA_CACHE_DIR/$SHERPA_ARCHIVE_NAME" ]]; then
      echo "检测到 SOCKS 代理，使用 curl 预下载 $SHERPA_ARCHIVE_NAME ..."
      curl -fSL --retry 3 \
        "https://github.com/k2-fsa/sherpa-onnx/releases/download/v${SHERPA_ONNX_VERSION}/${SHERPA_ARCHIVE_NAME}" \
        -o "$SHERPA_CACHE_DIR/${SHERPA_ARCHIVE_NAME}.tmp"
      mv -f "$SHERPA_CACHE_DIR/${SHERPA_ARCHIVE_NAME}.tmp" "$SHERPA_CACHE_DIR/$SHERPA_ARCHIVE_NAME"
    fi
    export SHERPA_ONNX_ARCHIVE_DIR="$SHERPA_CACHE_DIR"
  fi
fi

if [[ ! -d node_modules || "${1:-}" == "--ci" ]]; then
  npm ci --no-audit --no-fund
fi
# Avoid mistaking an older version for the current build when the same bundle
# is rebuilt after VERSION changes.
bundle_dir="$ROOT/windows/src-tauri/target/release/bundle/appimage"
if [[ -d "$bundle_dir" ]]; then
  find "$bundle_dir" -maxdepth 1 -type f -iname '*.AppImage' -delete
fi
npm run build:linux

mapfile -t APPIMAGES < <(find "$bundle_dir" \
  -maxdepth 1 -type f -iname '*.AppImage' -print | sort)
if [[ "${#APPIMAGES[@]}" -ne 1 || ! -x "${APPIMAGES[0]}" ]]; then
  echo "未生成唯一的 Linux AppImage" >&2
  printf '发现：%s\n' "${APPIMAGES[@]:-（无）}" >&2
  exit 1
fi

VERSION="$(tr -d '[:space:]' < "$ROOT/VERSION")"
DIST_DIR="$ROOT/dist-linux"
OUT_NAME="MenuBarMijia-${VERSION}-linux-x86_64.AppImage"
OUT_PATH="$DIST_DIR/$OUT_NAME"
mkdir -p "$DIST_DIR"
cp "${APPIMAGES[0]}" "$OUT_PATH"
chmod 0755 "$OUT_PATH"
(
  cd "$DIST_DIR"
  sha256sum "$OUT_NAME" > "${OUT_NAME}.sha256"
)

echo "已生成：${APPIMAGES[0]}"
echo "已归档：$OUT_PATH"
echo "校验文件：${OUT_PATH}.sha256"
