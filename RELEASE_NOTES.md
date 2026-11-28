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

## [0.2.14] - 2026-11-28

### Highlights

* **Play local Blu-ray and DVD ISO images**
  Open or drop an ISO image into Soia to detect the disc type and play its longest title.

* **Tune your audio with presets and custom effects**
  Choose a Movies, Music, or Gaming preset, or adjust Surround, Ambience, Clarity, Bass Boost, and Dynamic Boost in the Audio Effects panel. Use the Global switch to save your settings for all media. Audio effects require decoded PCM output.

* **Keep your playback preferences**
  Soia restores the audio and subtitle tracks you selected for each video. You can also set the audio and subtitle delay slider range and choose a preferred video codec for yt-dlp.

* **Get clearer playback errors**
  The desktop player and browser-based Remote Controller offer more specific messages when media fails to open. When Retry is available, you can try opening the media again from the desktop error message.

* **Cast with more reliable autoplay**
  Chromecast and DLNA sessions advance more reliably when a video ends and respect manual stops on the receiver.

* **Browse playlists and network sources faster**
  Playlists load entries as needed, DLNA and SMB devices are discovered in parallel, and WebDAV directory browsing reuses connections. Interrupted HTTP streams can resume when the server supports it.
