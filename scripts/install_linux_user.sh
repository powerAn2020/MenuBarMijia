#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
if [[ $# -gt 0 ]]; then
  APPIMAGE="$1"
else
  mapfile -t APPIMAGES < <(find "$ROOT/windows/src-tauri/target/release/bundle/appimage" \
    -maxdepth 1 -type f -iname '*.AppImage' -print | sort)
  if [[ "${#APPIMAGES[@]}" -eq 0 && -d "$ROOT/dist-linux" ]]; then
    mapfile -t APPIMAGES < <(find "$ROOT/dist-linux" \
      -maxdepth 1 -type f -iname '*.AppImage' -print | sort)
  fi
  if [[ "${#APPIMAGES[@]}" -ne 1 ]]; then
    echo "请传入 AppImage 路径，或确保构建目录中只有一个 AppImage" >&2
    printf '发现：%s\n' "${APPIMAGES[@]:-（无）}" >&2
    exit 1
  fi
  APPIMAGE="${APPIMAGES[0]}"
fi
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
APP_DIR="$DATA_HOME/MenuBarMijia"
BIN="$APP_DIR/MenuBarMijia.AppImage"
APP_ICON="$APP_DIR/MenuBarMijia.png"
DESKTOP_DIR="$DATA_HOME/applications"
DESKTOP="$DESKTOP_DIR/menubarmijia.desktop"
ICONS_DIR="$ROOT/windows/src-tauri/icons"
HICOLOR_DIR="$DATA_HOME/icons/hicolor"

if [[ ! -f "$APPIMAGE" ]]; then
  echo "找不到 AppImage：$APPIMAGE" >&2
  exit 1
fi

mkdir -p "$APP_DIR" "$DESKTOP_DIR"
BIN_TMP="$APP_DIR/.MenuBarMijia.AppImage.tmp.$$"
install -m 0755 "$APPIMAGE" "$BIN_TMP"
mv -f "$BIN_TMP" "$BIN"

install_hicolor_icon() {
  local size="$1"
  local src="$2"
  if [[ -f "$src" ]]; then
    local dest_dir="$HICOLOR_DIR/${size}/apps"
    mkdir -p "$dest_dir"
    install -m 0644 "$src" "$dest_dir/menubarmijia.png"
  fi
}

install_hicolor_icon "32x32" "$ICONS_DIR/32x32.png"
install_hicolor_icon "128x128" "$ICONS_DIR/128x128.png"
install_hicolor_icon "512x512" "$ICONS_DIR/icon.png"

if [[ -f "$ICONS_DIR/icon.png" ]]; then
  install -m 0644 "$ICONS_DIR/icon.png" "$APP_ICON"
elif [[ -f "$ICONS_DIR/128x128.png" ]]; then
  install -m 0644 "$ICONS_DIR/128x128.png" "$APP_ICON"
else
  TMP_EXTRACT="$(mktemp -d)"
  if (cd "$TMP_EXTRACT" && APPIMAGE_EXTRACT_AND_RUN=1 "$BIN" --appimage-extract MenuBarMijia.png >/dev/null 2>&1) \
    && [[ -f "$TMP_EXTRACT/squashfs-root/MenuBarMijia.png" ]]; then
    install -m 0644 "$TMP_EXTRACT/squashfs-root/MenuBarMijia.png" "$APP_ICON"
    install_hicolor_icon "512x512" "$APP_ICON"
  fi
  rm -rf "$TMP_EXTRACT"
fi

if [[ -f "$APP_ICON" ]]; then
  ICON_LINE="Icon=$APP_ICON"
else
  ICON_LINE="Icon=menubarmijia"
fi

cat > "$DESKTOP" <<EOF
[Desktop Entry]
Type=Application
Name=MenuBarMijia
Comment=米家与 Home Assistant 桌面控制中心
Exec="$BIN"
Terminal=false
Categories=Utility;
StartupWMClass=menubarmijia-windows
X-GNOME-UsesNotifications=true
$ICON_LINE
EOF
chmod 0644 "$DESKTOP"
if command -v gtk-update-icon-cache >/dev/null 2>&1 && [[ -d "$HICOLOR_DIR" ]]; then
  gtk-update-icon-cache -f -t "$HICOLOR_DIR" >/dev/null 2>&1 || true
fi
if command -v desktop-file-validate >/dev/null 2>&1; then
  desktop-file-validate "$DESKTOP"
fi
if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$DESKTOP_DIR" >/dev/null 2>&1 || true
fi
echo "已安装到用户目录：$BIN"
echo "桌面文件：$DESKTOP"
