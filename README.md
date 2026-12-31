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
| Controller seems lost | Its buttons are released and it is asked for a sign of life. If the news was wrong or late, it just carries on |
| Controller disappears without a word | Noticed after about 5 seconds of silence, if it is known to answer when asked |
| Rumble command gets lost | Repeated within a second. Motors never run longer than 2.5 seconds on one command |
| Controller drops out | Buttons are released. Games keep the gamepad for 5 seconds, so a quick reconnect goes unnoticed |
| Dongle stops working | Noticed within about 15 seconds, firmware is loaded again, gamepads stay for 20 seconds |
| Radio loses its settings | Compared every 5 seconds and written again |
| Errors repeat | Stronger resets with growing pauses, a USB reset last |
| Driver crashes or hangs | systemd restarts it |
| Sleep | Controllers are turned off, everything starts fresh on wake-up |

## For developers and agents

    cargo test                       # whole stack against a simulated dongle, in virtual time
    SEEDS=1000 cargo test --release bad_radio    # thorough run on a terrible radio link
    rusted-xone replay FILE          # feed a debug file through the driver
    cargo fmt && cargo clippy --all-targets --features sim -- -D warnings    # before every commit
    packaging/package.sh             # check and build the archive (needs the musl target)
    cargo build --features sim       # rusted-xone-sim plugs the fake dongle into a kernel

`src/lib.rs` lists the layers. Rules worth keeping:

- Every message can be lost, late, repeated or wrong. Keep as little state as possible and derive
  the rest from the latest evidence. Do not store what can be computed (`connected`, the light).
- Whatever matters only in one phase belongs inside that variant of the enum (`Phase` in
  `gip.rs` and `supervisor.rs`, `Listening`, `Health`), so impossible combinations cannot exist.
- Make things expire unless renewed (gamepads, rumble) instead of relying on a final message.
- A controller is identified by its address. The slot number in a frame is only a hint.
- News that a controller is gone is a suspicion (`Client::lost_at`) until silence confirms it.
- Use the types in `src/ids.rs` (`Mac`, `Slot`, `Key`) rather than bare bytes, so that mixing them
  up does not compile and a key cannot be printed.
- Packets come from the air: never trust a length, never panic, drop and log instead.
- `Radio` order and delays come from drivers known to work. Change them only with evidence.
- Do not repeat the handshake on an encrypted link: the two sides can end up with different keys.
- Never write a session key to the log.
- When hardware contradicts the simulator, correct the simulator first, then the driver.

Assumptions to check on real hardware, all visible in a debug file:

- Controllers acknowledge the ping (an LED command, `src/gip.rs`, `check_life`). If they never
  do, silence alone never disconnects them.
- Pings do not keep an idle controller from turning itself off.
- Renewing rumble once a second cannot be felt.
- The beacon can be read back from the chip. If not, the check turns itself off and says so.

Protocol knowledge comes from [xow](https://github.com/medusalix/xow),
[xone](https://github.com/medusalix/xone) and
[xonedo](https://github.com/OpenGamingCollective/xonedo). License: GPL-2.0-or-later.
