#!/bin/sh
# Installs the recorder icon for the current user, so the desktop shows it for the
# window (on Wayland the window is matched to recorder.desktop by its app id).
set -e
here=$(dirname "$0")
data=${XDG_DATA_HOME:-$HOME/.local/share}
install -Dm644 "$here/recorder.svg" "$data/icons/hicolor/scalable/apps/recorder.svg"
install -Dm644 "$here/recorder-small.svg" "$data/icons/hicolor/32x32/apps/recorder.svg"
install -Dm644 "$here/recorder-small.svg" "$data/icons/hicolor/24x24/apps/recorder.svg"
install -Dm644 "$here/recorder-small.svg" "$data/icons/hicolor/16x16/apps/recorder.svg"
install -Dm644 "$here/recorder.desktop" "$data/applications/recorder.desktop"
gtk-update-icon-cache -q "$data/icons/hicolor" 2>/dev/null || true
update-desktop-database -q "$data/applications" 2>/dev/null || true
echo "Ikona zainstalowana w $data"
