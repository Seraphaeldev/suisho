<p align="center">
  <img src="assets/mark.png" alt="Suisho logo" width="120" />
</p>

<h1 align="center">Suisho</h1>

<p align="center">
  <strong>Music, clearly.</strong><br/>
  A native desktop music player for Linux and macOS, built with Rust.
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue.svg" alt="License: Apache-2.0" /></a>
  <a href="https://github.com/Seraphaeldev/suisho/releases"><img src="https://img.shields.io/badge/platform-Linux%20%7C%20macOS-lightgrey" alt="Platform" /></a>
</p>

<p align="center">
  <img src="docs/screenshot.png" alt="Suisho screenshot" width="900" />
</p>

## Features

- **YouTube search & playback** — search music on YouTube and play audio via `yt-dlp` + `rodio` (no browser, no ads).
- **Synced lyrics** — time-synced lyrics from LRCLIB with active-line follow.
- **Fast native UI** — lightweight Rust/`egui` desktop app with artwork, caching, and smooth playback controls.
- **Personal library** — favourites, previous/next, shuffle/repeat, and resume where you left off.
- **Private by default** — API key stored locally (`0600` config), with no key logging.

## Requirements

- **Runtime:** `yt-dlp`, `ffmpeg`, and a working audio output (PipeWire/ALSA on Linux, CoreAudio on macOS)
- **Build:** Rust toolchain (`cargo`)
- **YouTube search:** a YouTube Data API v3 key

## Install

### macOS (Homebrew)

```bash
brew install yt-dlp ffmpeg
brew tap Seraphaeldev/suisho https://github.com/Seraphaeldev/suisho
brew install --HEAD suisho
```

Or build from source (see below).

### Arch Linux

```bash
sudo pacman -S --needed yt-dlp ffmpeg base-devel rust pkgconf libxkbcommon
```

Then build from source:

```bash
git clone https://github.com/Seraphaeldev/suisho.git
cd suisho
cargo run --release
```

Binary: `target/release/suisho`

### Build from source (Linux/macOS)

```bash
git clone https://github.com/Seraphaeldev/suisho.git
cd suisho
cargo build --release
```

Run:

```bash
./target/release/suisho
```

### Linux desktop install (local user)

```bash
install -Dm755 target/release/suisho        ~/.local/bin/suisho
install -Dm644 packaging/suisho.desktop     ~/.local/share/applications/suisho.desktop
install -Dm644 assets/icon.png              ~/.local/share/icons/hicolor/512x512/apps/suisho.png
update-desktop-database ~/.local/share/applications 2>/dev/null || true
gtk-update-icon-cache -f -t ~/.local/share/icons/hicolor 2>/dev/null || true
```

## Setup (YouTube API key)

1. Create/enable a **YouTube Data API v3** project in Google Cloud Console.
2. Create an API key.
3. Open Suisho → **Settings** → paste the key and save.

The key is stored at `~/.config/suisho/config.json` (mode `0600`) and is never shown back in the UI.

You can also run with:

```bash
YOUTUBE_API_KEY="AIza..." suisho
```

## Usage

| Action | How |
| --- | --- |
| Search | `Ctrl+K`, type query, press Enter |
| Play / pause | `Space` or the play button |
| Next / previous | Transport controls |
| Seek | Drag/click progress bar |
| Favourite | Star button on the player |
| Toggle lyrics | `L` |

## Troubleshooting

- **`yt-dlp` missing**: install it (`sudo pacman -S yt-dlp` / `brew install yt-dlp`) and keep it updated.
- **No sound**: check your default output device (PipeWire/ALSA on Linux, CoreAudio on macOS).
- **YouTube bot/sign-in errors**: sign in to YouTube in a browser and restart Suisho with:
  ```bash
  SUISHO_YTDLP_COOKIES_BROWSER=firefox suisho
  ```
- **Slow search/downloads on Linux**: Suisho prefers IPv4 when available to avoid broken IPv6 routes.

## Development

```bash
cargo check
cargo clippy
cargo test
```

## Contributing

Issues and pull requests are welcome. Please keep changes focused and include what you tested.

## License

Licensed under the [Apache License 2.0](LICENSE).

Inter font files are bundled under the [SIL Open Font License](assets/fonts/OFL-Inter.txt).
