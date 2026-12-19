#!/usr/bin/env bash
# Give the current user access to /dev/uinput so the opt-in uinput backend can create
# virtual keyboards and pointers.
#
# Usage: ./scripts/setup-uinput.sh   (the script asks for sudo when needed)
#
# The udev rule grants the `input` group read/write access to /dev/uinput, and the script
# adds the invoking user to that group. A new login session (or `newgrp input`) is needed
# before the uinput backend can use the device.
#
# Idempotent: running it again changes nothing once the rule and group membership are in place.

set -euo pipefail

if [[ $(uname -s) != Linux ]]; then
    echo "This script is Linux-only." >&2
    exit 1
fi

if [[ ${EUID} -ne 0 ]]; then
    exec sudo --preserve-env=HOME "$0" "$@"
fi

INVOKING_USER="${SUDO_USER:-${USER}}"
if [[ -z "${INVOKING_USER}" || "${INVOKING_USER}" == "root" ]]; then
    echo "Run this as your normal user, e.g. ./scripts/setup-uinput.sh (it will ask for sudo)." >&2
    exit 1
fi

RULE_FILE=/etc/udev/rules.d/60-uinput.rules
RULE='KERNEL=="uinput", GROUP="input", MODE="0660"'

# Load the module if it is not already loaded; modprobe is a no-op when it is.
modprobe uinput 2>/dev/null || true

if [[ ! -f ${RULE_FILE} ]] || ! grep -qxF "${RULE}" "${RULE_FILE}"; then
    printf '%s\n' "${RULE}" | tee "${RULE_FILE}" >/dev/null
    udevadm control --reload-rules
    udevadm trigger --subsystem-match=uinput --action=change
    echo "Installed ${RULE_FILE}."
else
    echo "${RULE_FILE} already has the uinput rule."
fi

if id -nG "${INVOKING_USER}" | tr ' ' '\n' | grep -qx input; then
    echo "${INVOKING_USER} is already in the input group."
else
    usermod -aG input "${INVOKING_USER}"
    echo "Added ${INVOKING_USER} to the input group."
fi

echo
echo "Done."
echo "Log out and back in (or run 'newgrp input') before using the uinput backend."