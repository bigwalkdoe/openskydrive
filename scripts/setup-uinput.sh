#!/usr/bin/env bash
# Allow the current user to write /dev/uinput through a dedicated group.
#
# Writing to /dev/uinput lets a process inject input into any session, so this uses a
# dedicated group with 0660 access, not a world-writable device. It creates the group,
# adds the current user, and installs a narrow udev rule. Then log out and back in (or
# reboot) so the group membership applies.
set -euo pipefail

GROUP=openskydrive

if command -v groupadd >/dev/null 2>&1 && ! getent group "$GROUP" >/dev/null; then
    sudo groupadd "$GROUP"
fi
if ! id -nG | tr ' ' '\n' | grep -qx "$GROUP"; then
    sudo usermod -aG "$GROUP" "$USER"
fi

RULE='/etc/udev/rules.d/60-openskydrive-uinput.rules'
if [ ! -f "$RULE" ] || ! grep -q 'openskydrive' "$RULE"; then
    echo 'SUBSYSTEM=="misc", KERNEL=="uinput", GROUP="openskydrive", MODE="0660"' \
        | sudo tee "$RULE" >/dev/null
    sudo udevadm control --reload-rules
    sudo udevadm trigger --subsystem-match=misc --match-name=uinput
fi

echo "Added the $GROUP group and a udev rule for /dev/uinput."
echo "Log out and back in (or reboot) so the group membership applies, then check:"
echo "  id -nG           # should include $GROUP"
echo "  ls -l /dev/uinput  # group should be $GROUP, mode 0660"
