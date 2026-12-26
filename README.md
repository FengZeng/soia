<h1 align="center">
  <img src="./src-tauri/icons/icon.png" alt="Soia" width="128" />
  <br>
  Soia
  <br>
</h1>

<p align="center">
🎬 HDR & Dolby Vision · 🌐 WebDAV + DLNA + SMB Streaming · 📱 Web Remote Controller
</p>

<p align="center">
<b><a href="https://github.com/FengZeng/soia/releases">⬇️ Download Latest Release</a> · <a href="https://github.com/FengZeng/soia/issues">🐞 Report a Bug</a></b>
</p>

English · [简体中文](README.zh-CN.md)

![Soia App Preview](docs/assets/screenshots/Soia.webp)

**Soia** is a cross-platform media player built on mpv, focused on video rendering and network playback, with features such as browser-based remote control and casting.

---

## Why Soia?

### 1. Dolby Vision rendering on macOS, Windows, and Linux (Wayland)

Soia uses tone mapping to adapt Dolby Vision video to the brightness range of the display.

### 2. Enhanced online video support (YouTube, Bilibili, and more)

- In **Settings → Tools → Video Download Tool (yt-dlp)**, choose a local executable or a trusted LAN YtResolver. Press Enter to select a suggested gray server address, or type another address and press Enter. Soia remembers the selection and uses the server’s default route to resolve public page URLs. Downloads still use local yt-dlp.
- Import a YouTube playlist into Soia as a native playlist.
- Open a Bilibili video link to import its parts or collection. Playback starts at the linked part or episode, even if you skip creating the playlist.
- On desktop, download individual YouTube videos, Bilibili episodes or parts, or an entire playlist. Playback and casting prefer verified local copies. Bilibili previews, interactive videos and videos that require joining multiple segments are unsupported for download.
- Some links that do not play in other mpv-based players may still work in Soia.
- Parallel downloads help keep online playback smooth, especially on less stable connections.

### 3. Stream from your network library

Browse and play video streams from DLNA, SMB/Samba, and WebDAV sources without first downloading them to your computer.

In the desktop Network panel, an online indicator marks reachable connections. Sort connections by online status, date added, or name. Soia remembers your choice. Click a folder in the path bar to jump back to it.

### 4. Cast what you are watching

Cast the currently playing video — whether it is a local file or an online or network stream from DLNA, SMB, WebDAV, or YouTube — to a DLNA receiver or Chromecast device.

> **Note:** Keep Soia running while casting. Soia relays the media stream between the source and the receiver.

### 5. A browser-based remote controller

Scan a QR code to connect a phone or another browser in seconds. The remote controller supports:

- Basic playback controls such as play, pause, seek, and volume
- Playlist browsing and playback
- Network browsing and playback
- Audio and subtitle track selection

Enable Remote Controller in Settings, then show its QR code there or from the playback context menu to pair and connect. Multiple remote devices can control the same player together.

![Web Remote Controller](docs/assets/screenshots/remote-controller.webp)

#### Under the hood

The desktop app and web remote are two independent clients of the same playback backend.

![Shared Backend Architecture](docs/assets/diagrams/shared-backend.webp)

## More playback tools

- Automatic playback of the longest title in supported Blu-ray and DVD ISO images
- Picture in Picture (PiP) on macOS and Windows
- Dual subtitles for bilingual viewing
- Fuzzy subtitle matching
- Online subtitle search via OpenSubtitles and SubSource
- Advanced subtitle appearance controls for font, color, size, and position
- Custom shaders for high-quality scaling and rendering
- M3U (IPTV) parsing and playback
- Smart buffering with real-time speed indicators
- Resume playback with history tracking

---

## Install

Download from the [release page](https://github.com/FengZeng/soia/releases). See the [release notes](RELEASE_NOTES.md) and [changelog](CHANGELOG.md) for version details.

On macOS, you can install it with Homebrew:

```bash
brew tap FengZeng/soia
brew install --cask soia
```

On Windows, you can install it with WinGet:

```powershell
winget install soia
```

Or you can build it yourself. Soia supports macOS 13+, Windows, and Linux.
> **Note:** The Linux build supports Wayland only and has been tested on Ubuntu and Fedora under Wayland.

## FAQ

Q: macOS says "Soia is damaged and can't be opened" or cannot verify it is free of malware.

A: This happens because the app is not yet signed with an Apple Developer ID certificate, so macOS may block it on first launch.

Easy fix (recommended):
1. Right-click Soia.app
2. Click "Open"
3. Click "Open" again in the dialog

If that doesn't work, run:
```bash
xattr -r -d com.apple.quarantine /Applications/Soia.app
```

You can also go to System Settings -> Privacy & Security and click "Open Anyway" (it appears after a blocked launch attempt).

The app is open-source and its code is publicly available for anyone to inspect.

## Tech Stack

- Frontend: Vue 3 + TypeScript + Vite
- App runtime: Tauri v2
- Backend: Rust
- Playback engine: libmpv
- Persistence: SQLite (`media.db`) + JSON state files

## Getting Started

1. Prerequisites

   Ensure you have the following installed:

   - Node.js 18+ & pnpm 10.x
   - Rust (stable toolchain)
   - Tauri build prerequisites for your specific platform

2. Setup

   ```bash
   # Automatically prepares runtime libs
   pnpm install
   ```

3. Run

   ```bash
   # Launches with auto-injected library paths
   pnpm tauri dev
   ```

## Build and Bundle

Common release build commands:

```bash
pnpm bundle:mac:release
pnpm bundle:linux:release
pnpm bundle:win:release
```

## Keyboard Shortcuts

- `Space`: play/pause
- `Left / Right`: seek backward/forward (step from settings)
- `I`: toggle playback info panel
- Double-click video area: toggle fullscreen
- Middle-click during playback: hide or show controls; mouse movement stays suppressed for 3 seconds after hiding

## Data Storage

App data is stored in Tauri's local app data directory and includes:

- `media.db`: playlists, playlist entries, playback history, and local installation/device metadata
- `state.json`: UI state and preferences
- `network_connections.json`: saved network connections
- `thumbnails/`: captured artwork for Now Playing

## Security Note

Saved network credentials are currently persisted in `network_connections.json` as plain text. Avoid using sensitive production credentials on shared machines.

## Troubleshooting

- If a Linux build fails with `glib-2.0` / `gdk-3.0` / `*.pc` not found, install the Ubuntu dependencies:

```bash
sudo apt update
sudo apt install -y \
    build-essential \
    curl \
    wget \
    file \
    libgtk-3-dev \
    libayatana-appindicator3-dev \
    librsvg2-dev \
    pkg-config \
    libwebkit2gtk-4.1-dev
```

- If Soia fails to launch on Linux, check that your desktop session uses Wayland.

- If build fails with `Cannot find libmpv`, run:

```bash
pnpm setup:libs
```

- If `pnpm setup:libs` fails, check that you can access the [default mpv release, v0.41.0-r24](https://github.com/FengZeng/mpv/releases/tag/v0.41.0-r24), used on macOS, Linux, and Windows. The tags are set in the [mpv runtime configuration](scripts/runtime_libs_release_config.env).

  To override automatic asset selection, set `MPV_RELEASE_ASSET_URL` to the direct download URL for your platform and architecture, then rerun `pnpm setup:libs`.

- If Linux/Windows bundle scripts report missing runtime manifest, generate it on the target platform:

```bash
pnpm sync:runtime:linux
pnpm sync:runtime:win
```

- If you have a local bundled `mpv + dependencies` directory for dev testing, use:

```bash
pnpm setup:libs /absolute/path/to/mpv-bundle
```

---

## License

This project is licensed under the GNU General Public License v3.0 only (`GPL-3.0-only`).
See [`LICENSE`](LICENSE) for the full text.
