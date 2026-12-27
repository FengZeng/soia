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

## [0.2.16] - 2026-12-27

### Highlights

* **Cast to Soia from your phone**
  Turn on **Settings > DLNA Receiver** and choose a receiver name. Keep Soia visible, then select that name in a DLNA app on the same network. For supported videos, you can request the next item from Soia or the browser-based Remote Controller.

* **Smoother YouTube playback with less buffering**
  Soia now sizes HTTP range requests separately for video and audio to reduce buffering, whether **Multi-thread Download** is on or off. If a connection drops, Soia can resume from the last byte received. When a stream link expires, Soia refreshes it automatically and keeps your place, even if you pause or seek during recovery.

* **Download YouTube and Bilibili playlists on desktop**
  Save one video or a whole playlist with local yt-dlp. Choose the folder, maximum resolution, and preferred codec for each playlist. Soia uses verified downloads first for playback and casting. Bilibili downloads exclude previews, interactive videos, and videos that require joining multiple segments.

* **Open a Bilibili video at the right episode**
  Follow a link to a specific part or episode and start watching there. You can import the other parts or the full collection as a playlist, or just play the linked video.
