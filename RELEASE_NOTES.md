# Release Notes

## Important (macOS)

macOS may show "Soia is damaged and can't be opened" or say it cannot verify the app is free of malware.
This happens because the app is not yet signed with an Apple Developer ID certificate, so macOS may block it on first launch.

Workaround (Recommended):
1. Right-click Soia.app
2. Click "Open"
3. Click "Open" again in the dialog

If that doesn't work, run:
```bash
xattr -r -d com.apple.quarantine /Applications/Soia.app
```

You can also go to System Settings > Privacy & Security and click "Open Anyway" (it appears after a blocked launch attempt).

The app is open-source and its code is publicly available for anyone to inspect.

## [0.2.15] - 2026-12-12

### Highlights

* **Stream Blu-ray and DVD ISO images from your network**
  Open a supported ISO from an SMB share or WebDAV server and Soia plays the longest title without downloading the entire image first. WebDAV servers must support HTTP byte-range requests.

* **Dolby Vision on Linux**
  Soia now supports Dolby Vision rendering in Linux Wayland sessions.

* **Find and sort network connections on the desktop**
  Connection cards show which sources are online. Soia remembers whether you sort by online status, newest first, or name. SMB discovery now also uses NetBIOS to find more devices.

* **Browse large network folders more smoothly**
  The desktop app and browser-based Remote Controller render directory entries as you scroll. Both hide dotfiles in SMB and WebDAV folders. On desktop, breadcrumbs fit narrow windows and Back from a connection's root returns to the connection list.

* **Get more reliable streaming and casting**
  HLS playback and casting follow redirected playlists and resolve their segment and key URLs correctly. DLNA autoplay can advance when certain receivers get stuck near the end of a local file.

* **Return to your window after fullscreen playback**
  On Windows and Linux, stopping fullscreen playback restores the desktop window.

* **Updated desktop playback runtime**
  macOS, Windows, and Linux builds use mpv v0.41.0-r24. Linux `.deb` packages avoid bundling duplicate copies of runtime libraries.
