# Sony Alpha Webcam

[Download the Windows x64 ZIP (v0.1.0)](https://github.com/artembaechka/sony-alpha-webcam/releases/download/v0.1.0/sony-remote-0.1.0-windows-x64.zip) · [All releases](https://github.com/artembaechka/sony-alpha-webcam/releases)

## Demo

Use a Sony A6300 as a webcam in OBS over USB. Keep the live view open
and change ISO, shutter speed or aperture from the same window.

![Sony A6300 → OBS over USB](docs/assets/social-preview.png)

The A6300 typically sends **1024×576** JPEG frames. The app shows the
measured input frame rate and scales the picture for a **1280×720 NV12
virtual camera at 30 fps**. The extra pixels come from scaling.

## Quick start

1. Extract the ZIP. Keep `sony-remote.exe` and `sony_remote_vcam.dll` together.
2. Close Sony Imaging Edge Webcam. On the camera, choose **MENU → Setup → USB Connection → PC Remote**, then connect it with a USB data cable.
3. Run `sony-remote.exe`. Check the live view. If **Install webcam** appears, click it and approve the Windows administrator prompt.
4. Keep the app running. In OBS, add a **Video Capture Device** and select **Sony Camera (sony-remote)**. You can also select it in Zoom, Teams, Discord and browsers.

**Blank preview on the A6300 in Movie mode?** Leave USB connected and turn
the physical mode dial to **M** (still photos). Once live view starts, turn
the dial back to **Movie**. You can keep the app open throughout.

**Compatibility** — Tested on Sony ILCE-6300 (A6300), firmware 2.0, Windows 11.
Other models are unconfirmed.

**Permissions** — No USB driver swap. Live view uses the built-in Windows
driver. Registering the system-wide virtual camera requires administrator
rights once.

## Camera controls

Adjust exposure, white balance and focus while watching the preview.
Hold **Autofocus** to half-press the shutter. If you unplug the camera or
switch it off, the app automatically tries to reconnect.

## How it works

| Layer | What it does |
|---|---|
| `crates/sony-ptp` | Sony PTP "PC Remote" protocol: SDIO handshake (`0x9201`/`0x9202`), property dump (`0x9209`), property control (`0x9205`/`0x9207`), live view (`GetObject 0xFFFFC002`). OS independent, unit tested. |
| `crates/ptp-wpd` | Transport over Windows Portable Devices. In *PC Remote* mode Windows binds the camera to its inbox MTP driver; raw PTP (including Sony vendor operations) is sent with `WPD_COMMAND_MTP_EXT_*`. No WinUSB/libusb driver swap. |
| `crates/vcam-source` | Media Foundation media source DLL, registered with `MFCreateVirtualCamera` (Windows 11). Loaded by the Camera Frame Server service. |
| `crates/vcam-shared` | Frame exchange between the app and the DLL (`Global\` shared memory, seqlock triple buffer) and RGBA → NV12 conversion. |
| `app` | `sony-remote.exe`: egui GUI, headless mode and diagnostic CLI. |

Notes on the A6300 (see `fixtures/a6300` for raw dumps):

- Aperture, shutter, ISO and exposure compensation can only be changed in
  one-notch steps, and each step needs ~0.5 s before the camera accepts the
  next one. Jumping far (e.g. ISO 100 → 6400) therefore takes a few seconds.
- Use P/A/S/M for exposure control. ISO adjustment also works in Movie M.
- The A6300 does not offer remote manual focus; use the focus ring.

## Build

Requires Rust (MSVC toolchain, see `rust-toolchain.toml`) and Windows 11.

```
cargo build --workspace --release
```

Produces `target\release\sony-remote.exe` and `target\release\sony_remote_vcam.dll`
(keep them in the same folder).

## Usage

```
sony-remote                 # GUI
sony-remote serve           # no window: keep the virtual webcam fed
sony-remote vcam install    # install the virtual webcam (UAC prompt, once)
sony-remote vcam uninstall
sony-remote vcam status
```

`vcam install` copies the DLL to `C:\Program Files\sony-remote\` (the Frame
Server service cannot read user folders), registers its COM class in HKLM and
creates a system-wide virtual camera. The GUI offers the same through the
*Install webcam* button.

While no `sony-remote` is running, the virtual camera shows a dark
placeholder image.

## Diagnostics

```
sony-remote list                          # portable devices, Sony ones marked with *
sony-remote probe --dump fixtures\mycam   # device info + every property, raw dumps
sony-remote liveview --frames 100 --out frames
sony-remote set D21E up                   # step ISO; codes are hex
sony-remote set 5005 0x4                  # white balance = daylight
sony-remote raw 9209/r 1009:FFFFC002/r    # raw PTP transactions (hex)
sony-remote --log debug ...               # verbose logging
```

The DLL logs through `OutputDebugString` (view with Sysinternals DebugView,
"Capture Global Win32").

## License

[MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE)
