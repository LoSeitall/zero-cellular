# Zero Cellular

**English** | [简体中文](README.zh-CN.md)

Standalone native 4G LTE **Phone, SMS, Mobile Data, and Modem Debug** application for **M5Stack CardputerZero** (QDC507 4G LTE module), designed and packaged according to the official [CardputerZero App Development Specification](https://cardputer.cc/#/documents/cp0-dev).

Pure-Rust native application — renders directly to `/dev/fb_lcd` (320×170 RGB565) via `mmap` with FreeType-hinted system fonts (`DejaVu Sans` + `Noto Sans CJK SC Medium`) and reads the TCA8418C keyboard directly via Linux `evdev`.

> **Fork build.** This branch fixes the "module always offline" startup path
> (IPC-first daemon, tty + raw USB AT transport, verified USB/ADB setup).
> The UI and keyboard interaction are unchanged from upstream. Prebuilt
> `arm64` package: [v1.0.2-1 release](https://github.com/LoSeitall/zero-cellular/releases/tag/v1.0.2-1).

## Manual installation (prebuilt `.deb`)

Download `zero-cellular_1.0.2-1_arm64.deb` from the
[v1.0.2-1 release](https://github.com/LoSeitall/zero-cellular/releases/tag/v1.0.2-1)
and verify it:

```sh
sha256sum zero-cellular_1.0.2-1_arm64.deb
# SHA-256: see the v1.0.2-1 release notes
```

Install over ADB from a Mac/Linux host:

```sh
adb push zero-cellular_1.0.2-1_arm64.deb /tmp/
adb shell "sudo dpkg -i /tmp/zero-cellular_1.0.2-1_arm64.deb"
```

Or over SSH:

```sh
scp zero-cellular_1.0.2-1_arm64.deb pi@cardputer:/tmp/
ssh pi@cardputer 'sudo dpkg -i /tmp/zero-cellular_1.0.2-1_arm64.deb'
```

The package post-install script creates `/var/lib/zero-cellular`, enables
and restarts `zero-cellular-daemon.service`, and reloads the udev rules.
If you installed without maintainer scripts, run these once:

```sh
sudo install -d -o pi -g dialout -m 0755 /var/lib/zero-cellular
sudo systemctl daemon-reload
sudo systemctl enable --now zero-cellular-daemon
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=tty --subsystem-match=usb
```

Notes:

- Dependencies: `libc6`, `fonts-dejavu-core`. Voice-call audio additionally
  needs the Debian `adb` package (`sudo apt install adb`); SMS, AT
  diagnostics and mobile data work without it.
- A factory `2ca3:4006` module is supported: open `Dbg → 3.Setup` and run
  the setup steps. Normal startup never writes USB/ADB configuration.
- Uninstall with `sudo dpkg -r zero-cellular`. Runtime data (SMS DB,
  logs, backups) stays in `/var/lib/zero-cellular`; remove it manually
  if you really want a clean slate.

## SMS in CardDock / mobile mode (DJOneHub agent)

Some QDC507 builds are left in the DJOneHub **mobile (iPhone / iPad)** USB
profile (`diag,ecm,ffs,usb_mbim`). That profile removes the USB serial AT
interface, so the AT-based path cannot start — but the DJOneHub agent is
still running on the module and exposes SMS/telemetry over HTTP.

When AT is unavailable, `zero-cellular-daemon` automatically uses that agent:

- it runs `adb forward tcp:17575 tcp:7575` on the CardputerZero;
- the SMS tab (`sms.list`, `sms.send`, `sms.delete_address`, live receive)
  is served from `/api/sms` and `/api/sms/ack`;
- the top-bar operator/band/signal comes from `/api/status`.

Requirements:

- the Debian `adb` package on the CardputerZero (`sudo apt install adb`);
- the module in mobile mode with its ADB interface online (the udev rules in
  this package grant the daemon access);
- no ECM network service is needed or enabled on the host.

Diagnose it with:

```sh
/usr/bin/zero-cellular-daemon --agent-probe
```

This is read-only and prints the agent health, modem status and SMS count.
Calls/VoLTE audio still require the phone target profile (`2c7c:0125` with
UAC); SMS, conversations and signal telemetry work in mobile mode without
changing the module.

## Features

- **VoLTE Voice Calls (`Phone`)**: Outgoing dialer, recent call history, incoming call ringtone & alert, live `MM:SS` timer, DTMF tones, instant software mic mute, speaker volume & mic gain controls, powered by `zero-cellular-daemon` with a 16-tap Blackman-sinc `RateBridge`, USB 1 ms zero-packet drop PLC, and PipeWire audio routing.
- **SMS Messaging (`SMS`)**: Thread list with unread badges, wrapped chat bubbles (full Latin + CJK support), inline reply composer, and multi-part GSM-7 / UCS-2 SMS composer with character & segment counter.
- **LTE Telemetry & Settings (`Set`)**: Live operator, LTE band, RSRP signal bars, battery & clock in top bar; toggle `usb0` mobile data cleanly via NetworkManager without interrupting VoLTE/SMS; configure speaker volume, mic gain, daemon status, and auto-start/stop behavior.
- **Modem Debug & Factory Setup (`Dbg`)**:
  - `1.Status`: 7-point readiness checklist (USB ID `2c7c:0125`, `/dev/cell-at` & SIM, VoLTE/IMS, ECM `usb0`, Root ADB, UAC `Baiwang`, Voice PCM `00-04`).
  - `2.AT Cmd`: Interactive AT command console with built-in preset commands.
  - `3.Setup`: One-click or step-by-step setup for brand-new factory `2ca3:4006` QDC507-GL modules (IMS/VoLTE activation, `QADBKEY` Root ADB unlock, `2c7c:0125` + ECM + UAC configuration, and `/tmp` voice driver injection).
- **CardputerZero Spec Compliance**:
  - Unprivileged UI binary (`/usr/bin/zero-cellular`, runs as `pi`, never root)
  - Background systemd service (`zero-cellular-daemon.service`, running as unprivileged `User=pi`) declared via `permissions.background_service: true`
  - User configuration stored in `$HOME/.config/zero-cellular/config.json`
  - Full-bleed 256×256 square PNG icon (`assets/images/zero-cellular.png`) + 320×170 PNG Store screenshots
  - `CP0_keys.md` controls: `F/Z/X/C` arrow navigation in non-text modes, short `Esc` back / long-press `Esc` exit to APPLaunch, `Fn+H` (or `?`) help overlay, `Fn+U/I` brightness, `Fn+S/D/A` volume/mute.

## Keyboard Shortcuts

| Key | Action |
|---|---|
| `Tab` | Switch tabs: `Phone` → `SMS` → `Set` → `Dbg` |
| `F / X / Z / C` (or `Fn + F/X/Z/C`) | Up / Down / Left / Right in navigation modes |
| `0–9`, `+`, `*`, `#` | Type dialer digits (Phone) or send DTMF (Active Call) |
| `Enter` | Dial / Answer / Open Thread / Send / Toggle Setting |
| `Esc` (short press) | Back / Clear / Reject or Hangup Call |
| `Esc` (long press 0.85s) | Exit back to APPLaunch |
| `N` (SMS tab) | Compose new SMS |
| `D` / `Del` | Delete selected recent call or SMS conversation |
| `M` / `Space` (In-Call) | Toggle microphone mute |
| `Fn + H` or `?` | Toggle in-app shortcuts help |
| `Fn + D / S / A` | Speaker volume + / - / Mute |
| `Fn + U / I` | Screen brightness - / + |

## Building & Packaging

```bash
# Run unit tests
cargo test

# Cross-compile for CardputerZero (arm64)
cargo build --release --target aarch64-unknown-linux-gnu

# Package zero-cellular_1.0.2-1_arm64.deb.
# Uses dpkg-deb when present; otherwise packaging/make-deb.py builds the
# same ar/tar layout on macOS without dpkg.
./packaging/build-deb.sh
```

## Troubleshooting: the UI says the module is offline

The daemon now binds its IPC socket immediately, even while the QDC507 is
still enumerating, so the UI shows the real module state instead of a
permanent "Daemon offline". It tries the kernel tty corresponding to the
AT USB interface first and falls back to the raw USB bulk interface used
by the field-proven DJOneHub implementation.

Run the read-only probe on the device (stop the daemon first so it does
not hold the USB interface):

```sh
sudo systemctl stop zero-cellular-daemon
/usr/bin/zero-cellular-daemon --probe
```

The report lists the USB devices, the active configuration, every
interface/endpoint, the selected AT interface, the tty mapping and the
raw `ATI` / `USBCFG?` / `usbnet?` / `QADBKEY?` responses. It does not
write any module configuration. Then check:

```sh
journalctl -u zero-cellular-daemon -b --no-pager
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=tty --subsystem-match=usb
```

The daemon also appends its log to `/var/lib/zero-cellular/daemon.log`
(falling back to `/tmp/zero-cellular-daemon.log`) because a daemon
started by the UI has its stderr discarded.

Voice-call audio injection additionally needs the Debian `adb` package
(`sudo apt install adb`). SMS, AT diagnostics and mobile data work without
it; a call without `adb` can still dial but has no module-side audio route.

Normal startup never writes USB/ADB configuration. The `Dbg → Setup`
steps remain the only place that changes the module's USB profile, and
they now back up the original profile, read it back, verify `usbnet`,
and roll back on failure.

## License

- Application & daemon (`zero-cellular`, `zero-cellular-daemon`): **MPL-2.0** (see [LICENSE](LICENSE))
- Bundled QDC507 voice kernel modules (`assets/voice-runtime/`): **GPL-2.0** (see [COPYING-GPL-2.0](assets/voice-runtime/COPYING-GPL-2.0))
