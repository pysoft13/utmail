#!/usr/bin/env bash
# Construit le paquet Debian (.deb) de Mail Rust pour Droidian (Pixel 3a = arm64).
#
# Prérequis sur l'ordinateur de développement : Rust (rustup) et Docker ou Podman.
# La compilation se fait dans un conteneur (outil « cross ») : le binaire reste compatible
# avec les versions de Debian utilisées par Droidian (pas de dépendance à votre glibc).
set -euo pipefail

TARGET="aarch64-unknown-linux-gnu"
cd "$(dirname "$0")"

if ! command -v docker >/dev/null && ! command -v podman >/dev/null; then
    echo "Erreur : Docker ou Podman est nécessaire (sudo apt install docker.io)." >&2
    exit 1
fi
command -v cross >/dev/null || cargo install cross --locked
command -v cargo-deb >/dev/null || cargo install cargo-deb --locked

echo "==> Compilation (release, $TARGET)"
cross build --release --target "$TARGET"

echo "==> Création du paquet .deb"
# Le binaire est déjà allégé (strip = true dans [profile.release]).
cargo deb --no-build --no-strip --target "$TARGET"

echo
DEB="$(find target -name 'mail-rust_*_arm64.deb' -printf '%T@ %p\n' | sort -n | tail -1 | cut -d' ' -f2-)"
echo "Paquet prêt : $DEB ($(du -h "$DEB" | cut -f1))"
echo
echo "Installation sur le téléphone (adaptez l'adresse) :"
echo "  scp \"$DEB\" droidian@<adresse-ip>:~/"
echo "  ssh droidian@<adresse-ip> 'sudo apt install ./$(basename "$DEB")'"
