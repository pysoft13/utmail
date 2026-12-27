#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

PKG_NAME="proton-rust"
BIN_NAME="proton_rust"
APP_NAME="Proton Rust"
BIN_SRC="build/aarch64-linux-gnu/app/install/lib/aarch64-linux-gnu/bin/${BIN_NAME}"
ICON_SRC="assets/logo.svg"
MAINTAINER="${MAINTAINER:-Thierry Durand <vous@example.com>}"
DEPENDS="libc6, libgcc-s1, libegl1, libgles2, libgl1, libwayland-client0, libwayland-cursor0, libwayland-egl1, libxkbcommon0"

REBUILD=0
CUSTOM_VERSION=""

for arg in "$@"; do
  case "$arg" in
    --rebuild|-r)
      REBUILD=1
      ;;
    -h|--help)
      echo "Usage : $0 [--rebuild] [version]"
      echo "  --rebuild, -r  Lance 'clickable build --arch arm64' avant de créer le .deb"
      echo "  version        Force le numéro de version (ex: 0.5.1)"
      exit 0
      ;;
    *)
      if [ -z "$CUSTOM_VERSION" ]; then
        CUSTOM_VERSION="$arg"
      else
        echo "Erreur : argument inconnu '$arg'" >&2
        exit 1
      fi
      ;;
  esac
done

if [ "$REBUILD" -eq 1 ]; then
  echo "=== 1. Compilation arm64 avec Clickable ==="
  if [ -w /var/run/docker.sock ]; then
    clickable build --arch arm64
  else
    sg docker -c "clickable build --arch arm64"
  fi
fi

if [ ! -f "$BIN_SRC" ]; then
  echo "Erreur : binaire arm64 introuvable : $BIN_SRC" >&2
  echo "Lancez '$0 --rebuild' ou 'clickable build --arch arm64' d'abord." >&2
  exit 1
fi

if command -v readelf >/dev/null 2>&1; then
  if ! LC_ALL=C readelf -h "$BIN_SRC" | grep -q 'AArch64'; then
    echo "Erreur : '$BIN_SRC' n'est pas un binaire AArch64 (arm64)." >&2
    exit 1
  fi
fi

VERSION="$CUSTOM_VERSION"
if [ -z "$VERSION" ] && [ -f "Cargo.toml" ]; then
  VERSION="$(awk '
    /^\[package\]/ { in_pkg=1; next }
    /^\[/ { in_pkg=0 }
    in_pkg && /^[[:space:]]*version[[:space:]]*=[[:space:]]*"/ {
      sub(/^[^"]*"/, "")
      sub(/".*$/, "")
      print
      exit
    }
  ' Cargo.toml)"
fi
if [ -z "$VERSION" ] && [ -f "manifest.json" ]; then
  VERSION="$(sed -nE 's/.*"version"[[:space:]]*:[[:space:]]*"([^"]+)".*/\1/p' manifest.json | head -n1)"
fi
VERSION="${VERSION:-0.1.0}"

if ! printf '%s' "$VERSION" | grep -qE '^[0-9][0-9A-Za-z.+:~-]*$'; then
  echo "Erreur : numéro de version Debian invalide : '$VERSION'" >&2
  exit 1
fi

OUT_DEB="${SCRIPT_DIR}/${PKG_NAME}_${VERSION}_arm64.deb"
STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGE_DIR"' EXIT

echo "=== 2. Préparation du paquet ${PKG_NAME} (${VERSION}, arm64) ==="
mkdir -p "$STAGE_DIR/DEBIAN" \
         "$STAGE_DIR/usr/bin" \
         "$STAGE_DIR/usr/share/applications"

cp "$BIN_SRC" "$STAGE_DIR/usr/bin/${BIN_NAME}"
chmod 755 "$STAGE_DIR/usr/bin/${BIN_NAME}"

if [ -f "$ICON_SRC" ]; then
  mkdir -p "$STAGE_DIR/usr/share/icons/hicolor/scalable/apps"
  cp "$ICON_SRC" "$STAGE_DIR/usr/share/icons/hicolor/scalable/apps/${BIN_NAME}.svg"
  chmod 644 "$STAGE_DIR/usr/share/icons/hicolor/scalable/apps/${BIN_NAME}.svg"
else
  echo "Avertissement : icône '$ICON_SRC' introuvable, paquet généré sans icône." >&2
fi

cat <<EOF > "$STAGE_DIR/usr/share/applications/${BIN_NAME}.desktop"
[Desktop Entry]
Name=${APP_NAME}
Exec=/usr/bin/${BIN_NAME}
Icon=${BIN_NAME}
Terminal=false
Type=Application
Categories=Network;Email;
X-Purism-FormFactor=Workstation;Mobile;
EOF
chmod 644 "$STAGE_DIR/usr/share/applications/${BIN_NAME}.desktop"

cat <<EOF > "$STAGE_DIR/DEBIAN/control"
Package: ${PKG_NAME}
Version: ${VERSION}
Section: utils
Priority: optional
Architecture: arm64
Depends: ${DEPENDS}
Maintainer: ${MAINTAINER}
Description: Client e-mail Rust (eframe/egui) pour Droidian
 Version arm64 emballee pour Phosh.
EOF
chmod 755 "$STAGE_DIR/DEBIAN"
chmod 644 "$STAGE_DIR/DEBIAN/control"

echo "=== 3. Construction de ${OUT_DEB} ==="
dpkg-deb --build --root-owner-group "$STAGE_DIR" "$OUT_DEB"

DEB_FILE="$(basename "$OUT_DEB")"
echo ""
echo "SUCCÈS : $(ls -lh "$OUT_DEB")"
echo "Installation sur Droidian :"
echo "  scp ${DEB_FILE} droidian@IP_TELEPHONE:~/"
echo "  ssh droidian@IP_TELEPHONE \"sudo dpkg -i ./${DEB_FILE} || sudo apt install -f -y\""
