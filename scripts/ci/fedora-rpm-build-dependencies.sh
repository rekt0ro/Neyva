#!/usr/bin/env bash
set -euo pipefail

packages=(
  git
  rpm-build
  binutils
  file
)

dnf --setopt=keepcache=True install -y "${packages[@]}"
