<img src="assets/icon.svg" width="64" height="64" alt="">

# clippr

A replay-buffer clipper for Linux, along the lines of Medal or ShadowPlay. clippr keeps the last
minute or so of your screen in memory. Press a key and it saves that minute to a file.

The background recorder stays out of the way while you game or compile. Frames stay on the GPU
from capture to encode (PipeWire DMA-BUF into VAAPI). The ring buffer holds encoded video in RAM,
and the recorder has no polling loops. The GUI only runs while you have it open.

## Features

- Save the last 30 seconds with F8 by default. Add extra shortcuts with their own durations in
  Settings, such as F9 for 45 seconds or F7 for 5 minutes. The overlay and CLI also accept custom
  lengths.
- H.264, HEVC, or AV1 through VAAPI, with an x264 fallback. Quality presets or a custom bitrate,
  plus a resolution and frame-rate cap.
- Desktop audio and an optional microphone, with optional per-source audio tracks (focused app,
  other desktop audio, and microphone) that you can balance in the editor. Hot-plugged microphones
  reconnect without restarting video capture.
- A "Clip saved" popup in the screen corner with the clip's thumbnail and length. It draws above
  fullscreen games without taking focus.
- A tray icon that shows recording state, with a menu to save, pause, or open the app.
- A quick overlay (Alt+F8) to clip, pause, toggle audio sources, change quality, and rename the
  clip you just saved.
- A library window with thumbnails, search, app and favorite filters, sorting, and a right-click
  menu for quick actions.
- Each clip gets a title, tags, the app that was focused when you saved it, and the date.
- An editor for trimming, cutting, and mixing audio tracks. Split at the playhead, remove parts,
  drag part edges, adjust per-track volume, and undo. Export as an instant stream copy (snapping
  to keyframes) or a frame-accurate GPU re-encode, saved as a new clip or replacing the original.
- One-click "Share for Discord (<15 MB)" export in the editor, library menu, and CLI. It
  compresses the clip to fit under 15 MB with a combined audio track and copies the file to your
  clipboard.

## How it works

| Binary | Runs | Job |
|---|---|---|
| `clipprd` | always, as a systemd user service | capture, encode, ring buffer, hotkeys, tray icon, saving clips |
| `clippr` | on demand | CLI client |
| `clippr-gui` | on demand | library, settings, editor, and the `--overlay` panel |
| `clippr-toast` | on demand | "Clip saved" corner popup |

`clipprd` requests the screen through xdg-desktop-portal and stores the portal's restore
token, so you only pick a screen once. Hotkeys go through the GlobalShortcuts portal. Clips are
saved as `<id>.mp4` with a `<id>.json` sidecar, by default in `~/Videos/Clippr`. See
[ARCHITECTURE.md](ARCHITECTURE.md) for the details.

## Requirements

- A Wayland compositor with xdg-desktop-portal ScreenCast support (KDE Plasma 6 is the primary
  target). GlobalShortcuts portal support for hotkeys, or bind the CLI commands in your
  compositor instead.
- PipeWire, and GStreamer 1.24 or newer with the `pipewire`, `va`, `x264`, AAC and `mp4mux` plugins.
- GTK 4.20+ and libadwaita 1.8+.
- `ffmpeg` and `ffprobe` for thumbnails, editor export, and Discord sharing.
- Rust (stable) to build from source.

## Install

Build and install from source:

```sh
./scripts/install.sh
systemctl --user enable --now clipprd
```

This builds in release mode and installs `clipprd`, `clippr`, `clippr-gui`, and `clippr-toast` to
`~/.local/bin`, plus the systemd user unit, a desktop entry, and the icon. `./scripts/uninstall.sh`
removes them.

Prebuilt `x86_64` Linux release tarballs are also attached on the
[Releases](https://github.com/vvxcrystl/clippr/releases) page.

## Usage

```sh
clippr save               # save the short clip length
clippr save 45            # save the last 45 seconds
clippr status
clippr pause | resume | toggle
clippr overlay            # open or close the quick overlay
clippr open               # open the library
clippr list [--json]
clippr share <id> [out]   # compress a clip under 15 MB for Discord
clippr config path | show
clippr reset-source       # pick a different screen
```

Settings live in `~/.config/clippr/config.toml`. Change them in the app, or edit the file while
the daemon isn't running.

## Development

```sh
cargo build
cargo test --workspace
cargo clippy --workspace
```

See [AGENTS.md](AGENTS.md) for conventions.

## License

MIT. See [LICENSE](LICENSE).
