# Changelog

## [0.2.16] - 2026-12-27

### Features

- Added a DLNA Receiver on desktop and Android. Devices on the same local network can cast to Soia while the app is in the foreground. The receiver is off by default on desktop and on by default on Android. You can rename it in Settings.
- Added desktop downloads for individual YouTube and Bilibili videos and entire playlists using local yt-dlp. Track progress, retry failed items, and choose a download folder, maximum resolution, and preferred video codec per playlist.
- Added playlist imports for Bilibili multipart videos and collections. Playback starts at the linked part or episode even if you skip creating the playlist.

### Improvements

- Reduced YouTube buffering by tuning HTTP range sizes separately for video and audio, whether Multi-thread Download is on or off. Soia can resume interrupted transfers and automatically refreshes expired stream URLs while preserving the latest playback position and pause state.
- Playback and casting prefer verified local downloads. When deleting a playlist, you can move its downloaded files to Trash while keeping files shared with other playlists.
- Soia looks for yt-dlp on `PATH` when no executable is configured. On macOS, it also checks Homebrew locations and finds helpers such as FFmpeg and Deno more reliably.
- When receiving a DLNA cast, Soia can resume interrupted transfers if the source supports byte ranges. For on-demand media with a known duration, you can request the next item from the sender using Soia or the browser-based Remote Controller.
- Combined Soia and mpv messages in `soia.log`, with separate log levels for the file and terminal. Improved redaction of signed URLs, request headers, and network paths.

### Fixes

- Show yt-dlp errors when a YouTube link fails to load. Distinguish HLS recordings from live streams so Soia can resume seekable recordings and skip resume attempts on live streams.
- Fixed casting failures after CDN redirects and improved recovery when an audio stream fails. DLNA autoplay now handles receivers that stop during the final whole second of a track.
- Keep the playback position in sync after handing off to a cast device. Soia pauses DLNA receiver discovery while casting to another device.
- Restore the window within reach on macOS and Windows after a display is disconnected or its scaling changes.
- On Android, preserve the video's aspect ratio and rotation when the playback surface is recreated. Match the status and navigation bars to the selected theme.
- Corrected the FFmpeg version in Settings > About > Runtime on Windows and Linux. About Soia on macOS now shows the current app version.

## [0.2.15] - 2026-12-12

### Features

- Added direct streaming of Blu-ray and DVD ISO images from SMB and WebDAV. Soia detects the disc type and plays its longest title. WebDAV playback requires HTTP byte-range support.
- Added Dolby Vision rendering on Linux (Wayland).
- Redesigned the desktop Network Connections view with online indicators. The list defaults to online sources first and remembers the choice of online status, newest first, or alphabetical order in either direction.

### Improvements

- Desktop network browsing now shows the connection shortcut and folder breadcrumbs on separate rows. Hidden path segments stay accessible in an overflow menu on narrow windows. Back at the root returns to Network Connections.
- Large network directories render only the rows in and around the viewport in the desktop app and browser-based Remote Controller. Both hide SMB and WebDAV entries whose names start with a dot.
- SMB discovery uses NetBIOS alongside mDNS and matches rediscovered hosts to existing saved connections.
- Updated the default desktop mpv runtime to v0.41.0-r24 on macOS, Windows, and Linux. Linux runtime setup now also supports `.tar.xz` archives.

### Fixes

- Preserve the current directory when navigation fails, ignore results from superseded requests, and avoid duplicate connection status checks.
- Keep guest and authenticated SMB playback sessions separate and use the correct credentials when playing or casting a direct SMB URL.
- Detect more remote Blu-ray images by checking backup UDF anchors when the primary anchor cannot identify the disc.
- Resolve HLS segment and key URLs relative to the redirected playlist during playback and casting. Keep credentials and certificate pins scoped to their origin.
- Recover DLNA autoplay when a receiver stalls near the end of a completed local-file transfer and Soia can confirm the receiver is still playing that file.
- Restore the window when stopping fullscreen playback on Windows and Linux. The Esc shortcut now explicitly exits fullscreen.
- Disable automatic capitalization, autocorrect, and spellcheck in the playback address field, network connection forms, and selected settings fields.
- Deduplicate runtime libraries in Linux `.deb` packages.

## [0.2.14] - 2026-11-28

### Features

- Added automatic detection of local Blu-ray and DVD ISO images. Soia opens the longest title when you open a supported image.
- Added an Audio Effects panel with Movies, Music, and Gaming presets and controls for surround, ambience, clarity, bass boost, and dynamic boost. Effects can be set for individual media during the session or saved globally. They require decoded PCM audio.
- Added a Preferred Video Codec setting for yt-dlp with Auto, H.264, H.265, AV1, and VP9 options.
- Added a configurable range for the audio and subtitle delay sliders in Settings > General.
- The browser-based Remote Controller now remembers whether it was enabled across app restarts.

### Improvements

- Playlist entries load on demand. Cached pages and fewer duplicate refreshes keep large playlists responsive.
- DLNA and SMB discovery now run in parallel and retain results from either scan. DLNA browsing refreshes stale endpoints.
- WebDAV browsing reuses connections, combines duplicate directory requests, and preserves escaped filenames. Soia rechecks certificate trust before playing from unpinned HTTPS WebDAV servers.
- Improved player header contrast, including the cast button, over video and in light mode.

### Fixes

- Restore each video's selected audio and subtitle tracks when reopened, including previously selected external tracks.
- Show more specific playback and yt-dlp errors on the desktop and in the Remote Controller, with a retry option in the desktop player when applicable. Older requests no longer replace the current media selection or clear its loading indicator when switching media quickly.
- Fixed Chromecast and DLNA autoplay across receiver transitions. Soia checks the current receiver state before advancing and respects manual stops.
- Resume interrupted HTTP stream reads when possible and validate parallel byte ranges against the same media version.
- Keep playlist entries, counts, and revisions consistent during concurrent updates. Reduce database contention by keeping writes out of read operations and removing redundant playlist indexes.
- Make database upgrades and JSON writes atomic, preserve damaged settings files, and allow interrupted legacy playlist imports to be retried.
- Factory reset now clears user playlists and playback preferences and recreates an empty Favorites playlist while preserving installation identity.
- Keep the playback speed lock in sync with audio passthrough in macOS Picture-in-Picture.

## [0.2.13] - 2026-10-18

### Features

- Added network connection creation to the browser-based Remote Controller for WebDAV, SMB, and HTTP DLNA sources.
- Added automatic trust and certificate pinning for local HTTPS WebDAV servers, allowing private or self-signed certificates while rejecting unexpected certificate changes.

### Improvements

- WebDAV and HTTP DLNA addresses entered without a URL scheme now default to `http://`, including host-and-port addresses.
- Removed the community link from Settings > About.

### Fixes

- Fixed automatic audio track selection not being preserved after playback stops. ([#33](https://github.com/FengZeng/soia/issues/33))

## [0.2.12] - 2026-09-19

### Features

- Added support for loading a user mpv config file, selectable in Settings > General. Note that not every mpv option is fully compatible with Soia's rendering and playback pipeline.
- Added sorting options to the Network browser, supporting sort by name or date added in ascending or descending order, with folders kept at the top in every sort mode.
- Added Simplified Chinese localization, selectable via the new Language setting in Settings > General.

### Fixes

- Fixed incorrect HDR and Dolby Vision color and brightness on macOS by applying display-P3/PQ output hints and perceptual gamut mapping.

## [0.2.11] - 2026-08-29

### Features

- Added casting to DLNA media renderers and Chromecast devices for local files, DLNA/SMB/WebDAV media, and online streams.
- Casting uses Soia as the media relay, so Soia must remain running while a cast session is active.
- Added audio output device selection and passthrough support for supported formats.
- Added continuous playback speed control with 0.1-step increments.
- Added video zoom and crop controls, including non-distorting aspect-ratio crop presets.
- Added click-to-toggle play/pause on playback surfaces when Compact Mode is disabled.

### Improvements

- Improved YouTube/yt-dlp stream parsing and format selection, including handling for separate audio and video streams.
- Improved cast receiver discovery, playback handoff, receiver-driven controls, and natural next-item advancement at end of playback.
- Improved audio output device handling and retry behavior when changing passthrough routes.
- Updated the bundled mpv runtime to v0.41.0-r16.

### Fixes

- Fixed duplicate audio output devices appearing in the output selector.
- Hardened DLNA receiver recovery and error handling during casting.

## [0.2.10] - 2026-08-08

### Features

- Expanded the browser-based Remote Controller with playlist browsing and playback.
- Added network source browsing and playback to the Remote Controller, including shared last-folder navigation with the desktop app.

### Improvements

- Reworked playlist and playback services around the shared core, enabling consistent desktop and Remote Controller behavior.

### Fixes

- Fixed a Windows issue where the app window could become fully transparent when switching videos or leaving playback.

## [0.2.9] - 2026-07-25

### Features

- Added a browser-based Remote Controller for local-network playback control, including play/pause, seeking, volume, playlist navigation, and audio/subtitle track selection.
- Added a QR-code entry point for the Remote Controller in the playback context menu.
- Preserve subtitle track selection when moving between episodes in the same series.

### Improvements

- Reworked the playback architecture around a shared, transport-neutral core so desktop and remote clients use a unified playback command and state flow.

### Fixes

- Fixed HDR brightness adjustment to use the correct HDR transfer handling. Thanks to [@cjohnsto-nz](https://github.com/cjohnsto-nz) for the contribution.

## [0.2.8] - 2026-07-11

### Features

- Rewrote SMB stream proxy to use async pipeline reads with server-negotiated max_read_size for improved throughput.
- Added configurable max stream resolution setting for yt-dlp.
- Added cookies-from-browser setting for yt-dlp with automatic retry on permission errors.
- Added support for YouTube `/show/` playlist URLs.
- Preferred avc1 codec over vp9 in yt-dlp format selection for broader hardware decoding compatibility.

### Fixes

- Fixed video aspect ratio distortion when resizing the window while paused on macOS.
- Fixed AppImage failing to launch on Fedora by excluding bundled libpulse from the Linux package.
- Fixed playback speed resetting when switching between videos.
- Fixed playback history not being saved before switching tracks.
- Fixed stream proxy not honoring user-registered User-Agent header.
- Fixed SMB stream backend creating duplicate connections on repeated URL rewrites.

## [0.2.7] - 2026-06-27

### Features

- Added YouTube playlist support via yt-dlp: opening a YouTube playlist URL now resolves all entries and queues them as a playback playlist.
- Added online subtitle search via OpenSubtitles and SubSource providers, with search results cache and cache-clear controls in Settings.
- Added an online subtitle search button in the subtitle track menu header to trigger a provider search from the current file context.
- Routed SMB and WebDAV media streams through a local proxy to improve compatibility and buffering reliability.

### Fixes

- Improved pointer-event detection in playback controls to prevent ghost hover states from blocking interactions.
- Decoupled context menu close from track selection so the menu dismisses at the correct moment.
- Fixed macOS window appearance to stay in sync with the active app theme (light/dark).
- Fixed Android build to source runtime libs from the correct mpv Android directory.

## [0.2.6] - 2026-06-13

### Features

- Added a macOS-only transparent glass window background for a lighter native desktop feel.
- Added a built-in Favorites Playlist that stays at the top of the playlist drawer.
- Added a playback context menu with an Add to Favorites action during playback.
- Added right-click editing actions for the URL input, including copy, cut, paste, delete, and select all.

### Fixes

- Fixed excessive playback progress disk writes by staging progress in memory and flushing it on player lifecycle events.

## [0.2.5] - 2026-06-06

### Features

- Added optional parallel WebDAV stream downloads for improved network playback buffering. This is disabled by default and can be enabled in Settings > Network.
- Added touch drag support for frameless windows so the header drag region works with touch input.
- Added fallback update endpoints to make release update checks more resilient.

### Fixes

- Fixed the Linux startup window behavior so hidden startup windows remain disabled on Linux builds.

## [0.2.4] - 2026-05-30

### Features

- Added Live playback handling for IPTV/M3U sources, including a Live indicator in playback controls and hidden seek progress for live streams.
- Added improved M3U/M3U8 parsing with support for `tvg-logo`/`logo` icons, HLS metadata detection, playlist type, target duration, and relative URL/path resolution.
- Added a playlist creation prompt before automatically creating a playback playlist from imported playlist sources, including editable playlist names.
- Added an experimental local remote-control server scaffold with HTTP and WebSocket mpv command endpoints.

### Improvements

- Improved Network browser breadcrumb navigation with available-width collapsing and an overflow menu for hidden folders.
- Preserve parsed playlist entry titles when creating playback playlists from M3U/M3U8 files.
- Refined the macOS compact top bar icon styling.
- Updated the Settings navigation icon.

### Fixes

- Fixed deep Network browser paths overflowing the header on narrow widths.
- Persist live playback state in play history and restore it when replaying history entries.
- Hide the main app window until the frontend finishes its first render to avoid a transparent startup shell.

## [0.2.3] - 2026-05-22

### Features

- Added native Windows ARM64 build support with help from [@talynone](https://github.com/talynone).
- Added playback volume controls with persisted volume state and keyboard shortcut support.

### Improvements

- Optimized external subtitle loading so subtitle files are queued in the background without blocking the track menu.
- Optimized Windows and Linux dynamic library dependencies to reduce installer/package size.
- Added manual platform build workflows for macOS, Windows, and Linux release builds.
- Updated the bundled mpv runtime used by release builds.

## [0.2.2] - 2026-05-15

### Features

- Added yt-dlp powered web stream resolution with proxy playback support.
- Added Rust-side network-adjacent source resolution for smoother next/previous playback across network media.
- Added automatic fuzzy matching for sibling subtitle files.
- Enriched audio and subtitle track menus with clearer labels and metadata.

### Fixes

- Preserved resolved yt-dlp titles in playback and history.
- Preserved IPTV playlist titles when opening playlist items.

## [0.2.1] - 2026-05-12

### Hotfixes

- Fixed Windows/Linux SMB connection issues.
- Fixed Linux video rendering issues.

## [0.2.0] - 2026-05-10

### Features

- Added persistent advanced subtitle appearance controls for font, color, size, and position.
- Added separate primary and secondary subtitle position controls for dual subtitles.
- Added SMB/Samba network share discovery, browsing, and playback support.

### Improvements

- Network discovery now streams discovered connections into the Network panel during scans.

### Fixes

- Fixed the Network panel so the active playback item is revealed in the browser.
- Polished connection modal interactions for more reliable editing.

## [0.1.9] - 2026-05-04

### Features

- Improved macOS SDR Rendering: Optimized color accuracy for a more precise visual experience on macOS.
- DLNA Auto-Play: Added support for automatically playing the next item in the queue when streaming via DLNA.
- M3U (IPTV) Parsing: You can now import M3U files to automatically parse channels and generate organized playlists.

### Fixes

- Fixed incorrect play/pause button state.
- Fixed inability to manually play the next item.

## [0.1.8] - 2026-04-30

### Features

- Added a Disable Subtitles option to force subtitles off on file load.
- Added persistent manual window state restoration.

### Improvements

- Added current playback highlighting and folder path context in the Network panel.
- Added a global video settings toggle with persisted profile support and per-file local adjustments.
- Default compact mode remains enabled to reduce accidental window decorations.
- Improved sibling Auto-Play Next behavior for local media and WebDAV media.

## [0.1.7] - 2026-04-24

### Features

- Added M3U playlist parsing support.

### Improvements

- Expanded macOS compatibility and now support macOS 13+.
- Stabilized WebDAV playback authentication and URL handling.

## [0.1.6] - 2026-04-18

### Features

- Added DLNA support for device discovery, media browsing, and stream playback.
- Added Playback Title display modes, including the option to hide the top title bar for a cleaner playback UI.

### Improvements

- Improved network browser header with Home navigation and better DLNA browsing paths.
- Redesigned the Home panel UI.
- Modularized protocol stack and unified browse/load command flow.

### Fixes

- Fixed an issue where the screen could sleep during active video playback.
- Improved robustness of the update check process and fixed update flow issues.

## [0.1.5] - 2026-04-11

### Features

- Added experimental support for Windows Portable and Linux AppImage builds.
- Added Anime-specialized mode with automatic detection and automatic shader application.
- Added per-playback shader toggle and active shader display.
- Added Factory Reset to quickly clear local data and restore default state.

### Improvements

- Improved Custom Shader settings with mode-aware behavior and cleaner controls.
- On Windows, Update now uses different behavior for Portable vs Setup installs.

## [0.1.4] - 2026-04-05

### Features

- Added dual subtitles support.
- Added custom shader support.
- Added experimental Wallpaper mode on Windows.
- Added image playback support for common formats, including playlist playback and Wallpaper mode combinations.

### Fixes

- Fixed a potential crash when quitting the app during playback.

## [0.1.2] - 2026-03-30

### Fixes

- Fixed an issue where the video window could appear transparent or fail to render on certain macOS versions (including macOS Tahoe).
- Added MoltenVK Vulkan ICD manifest setup for both development and packaged app runtime to ensure stable video output.

## [0.1.1] - 2026-03-28

First official release.

### Features

- MPV-backed local media playback.
- Picture in Picture (PiP) support on macOS and Windows.
- Borderless window mode on macOS, Windows, and Linux (Ubuntu Wayland).
- HDR and Dolby Vision playback on compatible media/hardware (not supported on Linux).
- Playback history with resume position and pin-to-top support.
- Multiple playlist support with sort modes and loop/shuffle behaviors.
- WebDAV media browsing and streaming.
- Buffering progress bar for network video playback.
- Download speed display when network video buffering is paused.
- Playback preferences (seek step, default speed, auto-play, skip intro).
- macOS platform integrations for media keys, Now Playing metadata, and artwork capture.

### Platform Notes

- Linux builds currently target Ubuntu Wayland sessions only (`X11` is not supported).
