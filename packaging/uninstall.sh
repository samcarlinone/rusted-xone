#!/bin/bash
# Removes rusted-xone completely, including its settings and firmware.
set -u
[ "$(id -u)" = 0 ] || { echo "run this with sudo" >&2; exit 1; }

systemctl disable --now --quiet rusted-xone.service rusted-xone-sleep.service
rm -f /etc/systemd/system/rusted-xone.service /etc/systemd/system/rusted-xone-sleep.service \
    /etc/udev/rules.d/70-rusted-xone.rules /etc/modprobe.d/rusted-xone.conf \
    /etc/atomic-update.conf.d/rusted-xone.conf /etc/rusted-xone.conf
systemctl daemon-reload
udevadm control --reload
rm -rf /home/.rusted-xone
echo "rusted-xone is removed."
