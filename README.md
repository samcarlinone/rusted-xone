> **AI use disclaimer:** This project was written by an AI agent (Claude, by Anthropic) at the
> direction of a human: the code, tests, installer and documentation. It has been tested only
> against a simulated dongle, which the same AI wrote, and not yet on real hardware. It runs as
> root. Read the code before you rely on it, and use it at your own risk.

# rusted-xone

Use official Xbox One controllers with the Xbox Wireless Adapter (the small dongle, USB ID
`045e:02fe`) on SteamOS. It is an ordinary background program, not a kernel module, so there is
nothing to rebuild after a SteamOS update.

Works: buttons, sticks, triggers, rumble on all four motors, battery level, pairing with the
button on the dongle, up to 16 controllers, waking the machine from sleep.
Not supported: headset audio, the chatpad, Elite paddles.

**Status:** tested against a simulated dongle on a real Linux kernel. Not yet proven on real
hardware.

## Install

In desktop mode, open Konsole in the folder with the downloaded archive:

    tar xf rusted-xone-*.tar.gz
    cd rusted-xone-*/
    sudo ./install.sh

If SteamOS asks for a password you never set, set one with `passwd` first. The installer needs
internet access once, to get the dongle's firmware from Microsoft. Run it again to update, or if
a SteamOS update ever breaks something.

**Pair a controller:** press the button on the dongle (its light blinks), then hold the small
pair button on the controller until the Xbox button flashes quickly. Afterwards it reconnects by
itself. A controller remembers only one host, so pair again after using it with a console.

Remove everything with `sudo /home/.rusted-xone/uninstall.sh`.

## When something goes wrong

Each of these writes **one file** to your home folder. Give it to whoever (or whatever agent) is
helping you. It explains itself and contains no encryption keys. It does contain the hardware
addresses of the dongle and controllers.

    sudo /home/.rusted-xone/rusted-xone report     # it just happened: saves the last minutes
    sudo /home/.rusted-xone/rusted-xone debug      # record everything until Ctrl+C

Also useful: `/home/.rusted-xone/rusted-xone status`, and `help` for the rest. Settings are in
`/etc/rusted-xone.conf`.

## What it does about trouble

| Trouble | Reaction |
| --- | --- |
| Damaged packet | Logged and dropped |
| Lost packet | Sent again, a stalled handshake is restarted |
| Controller drops out | Buttons are released. Games keep the gamepad for 5 seconds, so a quick reconnect goes unnoticed |
| Dongle stops working | Noticed within about 15 seconds, firmware is loaded again, gamepads stay for 20 seconds |
| Errors repeat | Stronger resets with growing pauses, a USB reset last |
| Driver crashes or hangs | systemd restarts it |
| Sleep | Controllers are turned off, everything starts fresh on wake-up |

## For developers and agents

    cargo test                       # whole stack against a simulated dongle, in virtual time
    SEEDS=1000 cargo test --release bad_radio    # thorough run on a terrible radio link
    rusted-xone replay FILE          # feed a debug file through the driver
    packaging/package.sh             # build the archive (needs the musl target)
    cargo build --features sim       # rusted-xone-sim plugs the fake dongle into a kernel

`src/lib.rs` lists the layers. Rules worth keeping:

- Packets come from the air: never trust a length, never panic, drop and log instead.
- `Radio` order and delays come from drivers known to work. Change them only with evidence.
- Do not repeat the handshake on an encrypted link: the two sides can end up with different keys.
- Never write a session key to the log.
- When hardware contradicts the simulator, correct the simulator first, then the driver.

Protocol knowledge comes from [xow](https://github.com/medusalix/xow),
[xone](https://github.com/medusalix/xone) and
[xonedo](https://github.com/OpenGamingCollective/xonedo). License: GPL-2.0-or-later.
