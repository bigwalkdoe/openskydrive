#!/usr/bin/env bash
# Prints the system packages the Linux port needs for this machine's package manager.
#
# Fedora:  sudo dnf install gtk4-devel gtk4-layer-shell-devel libxkbcommon-devel \
#              alsa-lib-devel pipewire-devel pkgconf-pkg-config
# Debian/Ubuntu: sudo apt-get install libgtk-4-dev libgtk4-layer-shell-dev \
#              libpipewire-0.3-dev libxkbcommon-dev libasound2-dev pkg-config
#
# gtk4-layer-shell's pkg-config name is gtk4-layer-shell-0 on Fedora and
# gtk4-layer-shell on Debian/Ubuntu; cargo build scripts must probe both.
set -euo pipefail

if command -v dnf >/dev/null 2>&1; then
    echo "sudo dnf install gtk4-devel gtk4-layer-shell-devel libxkbcommon-devel alsa-lib-devel pipewire-devel pkgconf-pkg-config clang"
elif command -v apt-get >/dev/null 2>&1; then
    echo "sudo apt-get install libgtk-4-dev libgtk4-layer-shell-dev libpipewire-0.3-dev libxkbcommon-dev libasound2-dev pkg-config clang"
else
    echo "Unsupported package manager; install gtk4, gtk4-layer-shell, libxkbcommon, alsa-lib, pkg-config and clang." >&2
    exit 1
fi