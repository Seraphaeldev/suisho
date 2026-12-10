# Suisho

**Music, clearly.**

A crystal-clear desktop music player for **Arch Linux**, written in Rust.
Search YouTube, play audio, and read along with synced lyrics in a native
`egui` interface — blurred artwork stage, focused now-playing panel, and lyrics
that stay in step with the song.

![Suisho screenshot](docs/screenshot.png)

## Features

- **Now Playing** — the Figma player frame: 440 px artwork with depth shadow,
  title/artist, progress with remaining time, transport, volume, and a lyrics
  column where the active line stays sharp and the rest fall away.
- **YouTube search** — press `Ctrl+K` (or the close/dots control) to open the
  library. Suisho searches YouTube Data API v3 (music category) and fetches
  audio through `yt-dlp`.
- **Audio playback** — `yt-dlp` fetches the best M4A/AAC stream; `rodio` plays
  it through PipeWire or ALSA. No browser, no ads, no video decode.
- **Lyrics** — LRCLIB lookup with smart title/channel cleanup, preferring
  time-synced LRC. The active line tracks playback; scrolling the lyrics pauses
  auto-follow for a moment.
- **Next / previous** — next follows the search results (or shuffles); previous
  walks back through what you actually played this session.
- **Favourites** — tap the star on the player to keep a song. Open the library
  and switch to **Favourites** to see the list; favourites survive restarts.
- **Picks up where you left off** — the last track, its position, and whether it
  was playing are saved. Reopening Suisho reloads the cached audio at that exact
  spot instead of showing a placeholder.
- **Fast by default** — artwork, thumbnails and lyrics are cached on disk,
  network work runs in parallel off the UI thread, and the first frame no longer
  waits for a texture blur or a `yt-dlp` version check.
- **Small and native** — one Rust binary, `eframe`/`egui` on OpenGL (`glow`), no
  Electron, no web view.

## Controls

- `Space` — play / pause
- `Ctrl+K` — open search
- `L` — show / hide lyrics
- `Esc` — return to the player from the library
- Drag the top edge to move the window; double-click to maximize.

## Requirements

Runtime:

```bash
sudo pacman -S --needed yt-dlp ffmpeg
```

- **Audio output** — PipeWire (`pipewire`, `pipewire-pulse`) or plain ALSA.
- **`ffmpeg`** — used by `yt-dlp` when a stream needs remuxing/merging.
- **`yt-dlp`** — keep it current (`yt-dlp -U` or `sudo pacman -Syu`); YouTube
  changes its player often.

Build:

```bash
sudo pacman -S --needed base-devel rust pkgconf libxkbcommon
```

A GPU/driver with working OpenGL is needed at runtime (Mesa is fine on Intel,
AMD and NVIDIA).

## Build and run

```bash
git clone https://github.com/Seraphaeldev/suisho.git
cd suisho
cargo run --release
```

The release binary is `target/release/suisho`.

### Install for the current user

```bash
install -Dm755 target/release/suisho        ~/.local/bin/suisho
install -Dm644 packaging/suisho.desktop     ~/.local/share/applications/suisho.desktop
install -Dm644 assets/icon.png              ~/.local/share/icons/hicolor/512x512/apps/suisho.png
update-desktop-database ~/.local/share/applications 2>/dev/null || true
gtk-update-icon-cache -f -t ~/.local/share/icons/hicolor 2>/dev/null || true
```

Suisho should then appear in the application launcher as **Suisho**.

`~/.local/bin` must be on your `PATH` to run `suisho` from a terminal. Add it to
your shell profile once:

```bash
# ~/.bashrc, ~/.zshrc, or ~/.profile
export PATH="$HOME/.local/bin:$PATH"
```

Then open a new terminal (or `source` the file). The desktop entry uses the
absolute path `/home/<you>/.local/bin/suisho`, so the launcher works even when
`PATH` does not include `~/.local/bin`.

## Add your YouTube API key

1. Open the [Google Cloud Console](https://console.cloud.google.com/).
2. Create (or pick) a project, then **APIs & Services → Library → YouTube Data
   API v3 → Enable**.
3. **APIs & Services → Credentials → Create credentials → API key**.
4. Optionally restrict the key to the YouTube Data API v3.
5. Launch Suisho, click **Add API key** in the header (or the sliders icon), paste
   the key, and save.

The key is stored in `~/.config/suisho/config.json` with mode `0600`. It is
written once and never rendered back into the interface: after saving, Settings
shows only **API key (saved, hidden)** with a **Remove key** button. Suisho also
never sends the key to the web UI or logs it. You can instead start Suisho with
the environment variable set:

```bash
YOUTUBE_API_KEY="AIza..." suisho
```

Search costs 100 quota units per request; the free daily quota is 10,000 units,
so roughly 100 searches per day.

## Using Suisho

| Action | How |
| --- | --- |
| Search | Type in the header field, press **Enter** |
| Play a result | Click a row in the results list |
| Play / pause | The round button, or **Space** |
| Seek | Click or drag the progress bar |
| Previous / next | Transport arrows; previous replays your session history, next follows search results |
| Favourite | The star on the player; see all of them under the library's **Favourites** tab |
| Volume | Slider in the transport row |
| Shuffle / repeat | Transport toggles; repeat re-plays the current track |
| Lyrics | Scroll the lyrics card; synced lines follow playback |

Played tracks are cached as M4A in `~/.cache/suisho/`, so replaying a track is
instant. Artwork (`art/`), search thumbnails (`thumbs/`) and lyrics (`lyrics/`)
are cached alongside it, so a song you have played once repaints and reopens
without touching the network.

## Files

| Path | Purpose |
| --- | --- |
| `~/.config/suisho/config.json` | API key, volume, favourites and the last track (mode `0600`) |
| `~/.cache/suisho/<video-id>.m4a` | Downloaded audio cache |
| `~/.cache/suisho/art/`, `thumbs/`, `lyrics/` | Artwork, thumbnail and lyric caches |

## Architecture

```
src/
  main.rs    eframe entry point, window and icon
  app.rs     application state, layout, panels, interactions
  theme.rs   palette, bundled type, gradients, droplet mark, hand-drawn icons
  net.rs     YouTube search, thumbnails, yt-dlp download, LRCLIB lyrics
  audio.rs   rodio device sink / player wrapper
  config.rs  config file, permissions, cache directory
assets/
  fonts/     Inter 400–700 (SIL OFL)
  icon.png   app icon
  album.png  brand artwork from the design board
docs/
  preview.png  screenshot of the Now Playing screen
  design/      crops recovered from the brand-board export
```

Threads: network work runs on `std::thread` workers and reports back over an
`mpsc` channel, so searching, downloading and lyric lookup never block the UI.
Audio starts as soon as its file is ready; artwork and lyrics arrive on their
own threads afterwards and fill in without interrupting playback. Thumbnail
requests are capped so a 20-result page cannot flood the network.

## Design language

Recovered from the Suisho brand board:

| Token | Value | Use |
| --- | --- | --- |
| Stage | `#0A0F17` | the Now Playing background |
| White | `#FFFFFF` at 6–100% | type and controls, by opacity |
| Danger | `#FF6B63` | destructive actions and errors |
| Traffic lights | `#FF5E57` / `#FFBD2E` / `#29C740` | frameless window controls |

No colour accent is used for chrome: hierarchy comes from white opacity over the
near-black stage. A single cool gradient is reserved for the app mark and the
fallback tile behind search results.

Type is **Inter** throughout — four bundled weights, matching the Figma design.
The mark is a single water droplet: music, clearly.

## Troubleshooting

**`suisho: command not found`** — `~/.local/bin` is not on your `PATH`. Add
`export PATH="$HOME/.local/bin:$PATH"` to `~/.bashrc`, `~/.zshrc`, or
`~/.profile`, then open a new terminal. The desktop launcher is unaffected
because it calls the binary by absolute path.

**Search or downloads are slow** — usually a broken IPv6 route to Google. At
startup Suisho probes IPv4 and, whenever it is reachable, pins all requests to
IPv4; that took a first search from ~28 s to under 2 s on an affected network.
Restart Suisho after changing networks.

**"Sign in to confirm you're not a bot" / downloads fail** — YouTube sometimes
refuses anonymous `yt-dlp` requests. Sign in to YouTube once in Firefox, Chromium,
Brave, or Chrome on this machine, then restart Suisho with an explicit opt-in to
use that browser session:

```bash
SUISHO_YTDLP_COOKIES_BROWSER=firefox suisho
```

Supported values are `firefox`, `chromium`, `brave`, and `chrome`. Keep `yt-dlp`
current (`yt-dlp -U` or `sudo pacman -Syu`).

**"yt-dlp is not installed"** — `sudo pacman -S yt-dlp`. If playback still
fails, update it: `yt-dlp -U` (or `sudo pacman -Syu`).

**No sound** — check that PipeWire or ALSA is running and that the default sink
is correct. `wpctl status` and `pactl info` help. Suisho opens the default output
device on first play.

**"YouTube API: quotaExceeded"** — the free daily quota is spent. Wait for the
Pacific-time reset, use another key, or request a quota increase.

**"YouTube API: API key not valid"** — re-paste the key in Settings; make sure
the YouTube Data API v3 is enabled for that project.

**No lyrics** — LRCLIB is community-sourced; not every track is there. The panel
says `TEXT` for plain lyrics and `SYNCED` when timestamps are available. Tracks
with no match show an explanatory empty state.

**`xkbcommon: ... No Compose file for locale ...`** — harmless keyboard-layout
warning from the compositor; it does not affect Suisho.

## Development

```bash
cargo check
cargo clippy
cargo test                 # offline unit tests (LRC parsing, title cleanup)
cargo test -- --ignored    # live checks: YouTube API, yt-dlp download, LRCLIB lyrics
```

The ignored network tests need `yt-dlp` on `PATH` and a working connection.

## Notes on the design

The interface follows the Suisho brand board: a near-black stage, white type by
opacity, Inter throughout, and one cool gradient reserved for the app mark and
the fallback artwork tile. Fresh installs open on the library so there is no
placeholder track or invented lyrics; once you play something, Suisho restores
that song and position on the next launch.

## Contributing

Issues and pull requests are welcome.

Before opening a PR:

```bash
cargo fmt
cargo clippy
cargo test
```

Please keep changes focused and include a short note on what was tested.

## License

This project is licensed under the [MIT License](LICENSE).

Inter is bundled under the [SIL Open Font License](assets/fonts/OFL-Inter.txt).
