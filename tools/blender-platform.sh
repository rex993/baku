#!/usr/bin/env bash
# Blender's precompiled library directory for native source builds.
set -euo pipefail
host="$(uname -s)-$(uname -m)"
case "$host" in
  Darwin-*) echo macos_arm64 ;;
  Linux-x86_64) echo linux_x64 ;;
  Linux-aarch64|Linux-arm64) echo linux_arm64 ;;
  *) echo "Unsupported Blender build host: $host" >&2; exit 1 ;;
esac
