#!/bin/bash
# Installs rusted-xone on SteamOS (also works on other systemd distributions).
# Run it again to update or repair. Nothing outside /home and /etc is touched.
set -euo pipefail

cd "$(dirname "$(readlink -f "$0")")"
HOME_DIR=/home/.rusted-xone
CDN=https://catalog.s.download.windowsupdate.com

die() { echo "error: $*" >&2; exit 1; }

[ "$(id -u)" = 0 ] || die "run this with sudo: sudo ./install.sh
(no password yet? Set one first with: passwd)"
[ "$(uname -m)" = x86_64 ] || die "this build is for x86_64 only"
[ -x ./rusted-xone ] || die "the rusted-xone program is missing next to this script"

if lsmod | grep -q '^xone_dongle\|^xone_gip'; then
    echo "note: the kernel driver xone is loaded. rusted-xone takes the dongle over from it,"
    echo "      but it is best to uninstall xone."
fi

sha() { sha256sum "$1" 2>/dev/null | cut -d' ' -f1; }

# Microsoft does not allow redistribution, so the firmware comes from Windows Update.
firmware() { # USB product, path on the server, checksum
    local target="$HOME_DIR/firmware/xone_dongle_$1.bin" tmp
    [ "$(sha "$target")" = "$3" ] && return 0
    tmp=$(mktemp -d)
    echo "Downloading firmware for dongle 045e:$1 from Microsoft..."
    if curl -fsSL --retry 3 --connect-timeout 15 -o "$tmp/fw.cab" "$CDN/$2" &&
        { bsdtar -xf "$tmp/fw.cab" -C "$tmp" FW_ACC_00U.bin 2>/dev/null ||
          cabextract -q -d "$tmp" -F FW_ACC_00U.bin "$tmp/fw.cab"; } &&
        [ "$(sha "$tmp/FW_ACC_00U.bin")" = "$3" ]; then
        install -m 644 "$tmp/FW_ACC_00U.bin" "$target"
        rm -rf "$tmp"
    else
        rm -rf "$tmp"
        echo "could not get the firmware for 045e:$1" >&2
        return 1
    fi
}

install -d -m 755 "$HOME_DIR" "$HOME_DIR/firmware"
fw_ok=yes
firmware 02fe c/msdownload/update/driver/drvs/2017/07/1cd6a87c-623f-4407-a52d-c31be49e925c_e19f60808bdcbfbd3c3df6be3e71ffc52e43261e.cab \
    48084d9fa53b9bb04358f3bb127b7495dc8f7bb0b3ca1437bd24ef2b6eabdf66 || fw_ok=no
# The large, older dongle. Not essential.
firmware 02e6 d/msdownload/update/driver/drvs/2017/03/2ea9591b-f751-442c-80ce-8f4692cdc67b_6b555a3a288153cf04aec6e03cba360afe2fce34.cab \
    080ce4091e53a4ef3e5fe29939f51fd91f46d6a88be6d67eb6e99a5723b3a223 || true

# Written under a new name first, so that a running program is never overwritten.
install -m 755 rusted-xone "$HOME_DIR/rusted-xone.new"
mv -f "$HOME_DIR/rusted-xone.new" "$HOME_DIR/rusted-xone"
install -m 755 uninstall.sh "$HOME_DIR/uninstall.sh"

install -D -m 644 rusted-xone.service /etc/systemd/system/rusted-xone.service
install -D -m 644 rusted-xone-sleep.service /etc/systemd/system/rusted-xone-sleep.service
install -D -m 644 70-rusted-xone.rules /etc/udev/rules.d/70-rusted-xone.rules
install -D -m 644 modprobe.conf /etc/modprobe.d/rusted-xone.conf
install -D -m 644 keep.conf /etc/atomic-update.conf.d/rusted-xone.conf
[ -e /etc/rusted-xone.conf ] || install -m 644 rusted-xone.conf /etc/rusted-xone.conf

udevadm control --reload
modprobe -r mt76x2u 2>/dev/null || true
systemctl daemon-reload
systemctl enable --quiet rusted-xone.service rusted-xone-sleep.service
systemctl restart rusted-xone.service

[ $fw_ok = yes ] || die "rusted-xone is installed, but cannot work without the firmware.
Check the internet connection and run this script again."
cat <<EOF

rusted-xone is installed and running.
  Pair a controller:   press the button on the dongle, then hold the pair button on the
                       controller until the Xbox button flashes quickly.
  Status:              $HOME_DIR/rusted-xone status
  Something is wrong:  sudo $HOME_DIR/rusted-xone report    (just after it happened)
                       sudo $HOME_DIR/rusted-xone debug     (record while you reproduce it)
  Settings:            /etc/rusted-xone.conf
  Remove:              sudo $HOME_DIR/uninstall.sh
EOF
