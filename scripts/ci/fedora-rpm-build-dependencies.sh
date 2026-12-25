#!/usr/bin/env bash
set -euo pipefail

packages=(
  git
  rpm-build
  binutils
  file
)

log_file="$(mktemp)"
trap 'rm -f "$log_file"' EXIT

for attempt in 1 2 3; do
  if dnf --refresh --setopt=retries=5 --setopt=timeout=30 install -y "${packages[@]}" 2>&1 | tee "$log_file"; then
    exit 0
  fi

  if ! grep -Eiq 'Usable URL not found|Could not resolve|Curl error|timed out|Timeout was reached|Connection refused|Temporary failure' "$log_file"; then
    exit 1
  fi

  if [[ "$attempt" -eq 3 ]]; then
    exit 1
  fi

  sleep "$((attempt * 15))"
done
