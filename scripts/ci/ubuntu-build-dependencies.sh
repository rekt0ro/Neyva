#!/usr/bin/env bash
set -euo pipefail

mode="${1:-install}"
archive_dir="${NEYVA_APT_ARCHIVE_DIR:-/tmp/neyva-apt-archives}"

case "$mode" in
  install|download-only)
    ;;
  *)
    printf 'Usage: %s [install|download-only]\n' "$0" >&2
    exit 2
    ;;
esac

packages=(
  binutils
  build-essential
  clang
  libadwaita-1-dev
  libasound2-dev
  libclang-dev
  libgdk-pixbuf-2.0-dev
  libgtk-4-dev
  libpango1.0-dev
  libpipewire-0.3-dev
  libsqlite3-dev
  pkg-config
)

mkdir -p "$archive_dir/partial"
sudo chown _apt:root "$archive_dir/partial"
sudo chmod 0700 "$archive_dir/partial"
sudo -u _apt test -x "$archive_dir/partial"
sudo -u _apt test -w "$archive_dir/partial"
sudo -u _apt touch "$archive_dir/partial/.apt-write-test"
sudo rm -f "$archive_dir/partial/.apt-write-test"

apt_options=(-o "Dir::Cache::archives=$archive_dir")
sudo apt-get "${apt_options[@]}" update

if [[ "$mode" == download-only ]]; then
  sudo apt-get "${apt_options[@]}" --download-only install --no-install-recommends -y "${packages[@]}"
else
  sudo apt-get "${apt_options[@]}" install --no-install-recommends -y "${packages[@]}"
fi

sudo chown -R "$(id -u):$(id -g)" "$archive_dir"
