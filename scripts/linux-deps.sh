#!/usr/bin/env bash
# Prints the system packages the Linux port needs for this machine's package manager.
#
# Fedora:  sudo dnf install gtk4-devel gtk4-layer-shell-devel libxkbcommon-devel \
#              alsa-lib-devel pkgconf-pkg-config
# Debian/Ubuntu: sudo apt-get install libgtk-4-dev libgtk-layer-shell-dev \
#              libxkbcommon-dev libasound2-dev pkg-config
#
# gtk4-layer-shell's pkg-config name is gtk4-layer-shell-0 on Fedora and
# gtk4-layer-shell on Debian/Ubuntu; CI links the -0 name to the Ubuntu file.
set -euo pipefail

if command -v dnf >/dev/null 2>&1; then
    echo "sudo dnf install gtk4-devel gtk4-layer-shell-devel libxkbcommon-devel alsa-lib-devel pkgconf-pkg-config"
elif command -v apt-get >/dev/null 2>&1; then
    echo "sudo apt-get install libgtk-4-dev libgtk-layer-shell-dev libxkbcommon-dev libasound2-dev pkg-config"
else
    echo "Unsupported package manager; install gtk4, gtk4-layer-shell, libxkbcommon, alsa-lib and pkg-config." >&2
    exit 1
fi