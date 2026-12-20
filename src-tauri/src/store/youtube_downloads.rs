use rusqlite::{params, Connection, OptionalExtension};
use std::path::{Path, PathBuf};
pub(crate) use super::file_stamp::file_stamp;

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlaylistDownloadSettings {
    pub(crate) directory: Option<String>,
    pub(crate) max_height: Option<u32>,
    pub(crate) video_codec: Option<String>,
}

// This device-local index is independent of playlist sync. Renaming or deleting a
// playlist must not invalidate paths already used by playback and history.
pub(super) fn ensure_index(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS youtube_downloads (
             video_id TEXT NOT NULL,
             playlist_id TEXT NOT NULL,
             path TEXT NOT NULL,
             format_key TEXT,
             file_stamp TEXT,
             PRIMARY KEY (video_id, playlist_id)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS playlist_download_settings (
             playlist_id TEXT PRIMARY KEY REFERENCES playlists(id) ON DELETE CASCADE,
             directory TEXT,
             max_height INTEGER,
             video_codec TEXT
         ) STRICT;",
    ).map_err(|error| error.to_string())?;
    // Older downloads remain playable but their original format selection is unknown.
    for column in ["format_key", "file_stamp"] {
        let exists: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('youtube_downloads') WHERE name = ?1)",
            [column],
            |row| row.get(0),
        ).map_err(|error| error.to_string())?;
        if !exists {
            conn.execute(&format!("ALTER TABLE youtube_downloads ADD COLUMN {column} TEXT"), [])
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

pub(crate) fn load_settings(
    conn: &Connection,
    playlist_id: &str,
) -> Result<PlaylistDownloadSettings, String> {
    conn.query_row(
        "SELECT directory, max_height, video_codec FROM playlist_download_settings WHERE playlist_id = ?1",
        [playlist_id],
        |row| Ok(PlaylistDownloadSettings {
            directory: row.get(0)?,
            max_height: row.get(1)?,
            video_codec: row.get(2)?,
        }),
    ).optional().map(Option::unwrap_or_default).map_err(|error| error.to_string())
}

pub(crate) fn save_settings(
    conn: &Connection,
    playlist_id: &str,
    settings: &PlaylistDownloadSettings,
) -> Result<(), String> {
    if settings == &PlaylistDownloadSettings::default() {
        return conn.execute("DELETE FROM playlist_download_settings WHERE playlist_id = ?1", [playlist_id])
            .map(|_| ()).map_err(|error| error.to_string());
    }
    if let Some(directory) = &settings.directory {
        if !Path::new(directory).is_absolute() || directory.contains('\0') {
            return Err("Choose an absolute download folder.".to_string());
        }
    }
    if !matches!(settings.max_height, None | Some(4320 | 2160 | 1440 | 1080 | 720 | 480 | 360 | 240 | 144)) {
        return Err("Choose a supported download resolution.".to_string());
    }
    if let Some(codec) = &settings.video_codec {
        if crate::ytdlp::YtdlpVideoCodec::from_setting(codec).setting_value() != codec {
            return Err("Choose a supported video codec.".to_string());
        }
    }
    conn.execute(
        "INSERT INTO playlist_download_settings (playlist_id, directory, max_height, video_codec)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (playlist_id) DO UPDATE SET
             directory = excluded.directory, max_height = excluded.max_height, video_codec = excluded.video_codec",
        params![playlist_id, settings.directory, settings.max_height, settings.video_codec],
    ).map(|_| ()).map_err(|error| error.to_string())
}

#[cfg(test)]
pub(crate) fn register(
    conn: &Connection,
    video_id: &str,
    playlist_id: &str,
    path: &Path,
    format_key: Option<&str>,
) -> Result<(), String> {
    let stamp = std::fs::symlink_metadata(path).ok().and_then(|meta| file_stamp(&meta));
    write_entry(conn, video_id, playlist_id, path, format_key, stamp.as_deref())
}

// Callers supply the identity captured before publication or in the original
// index entry. Never take ownership by stamping whatever now occupies the path.
pub(crate) fn write_entry(
    conn: &Connection,
    video_id: &str,
    playlist_id: &str,
    path: &Path,
    format_key: Option<&str>,
    stamp: Option<&str>,
) -> Result<(), String> {
    let path = path.to_str().ok_or("The video path is not valid UTF-8.")?;
    conn.execute(
        "INSERT INTO youtube_downloads (video_id, playlist_id, path, format_key, file_stamp) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (video_id, playlist_id) DO UPDATE SET
            path = excluded.path, format_key = excluded.format_key, file_stamp = excluded.file_stamp",
        params![video_id, playlist_id, path, format_key, stamp],
    ).map(|_| ()).map_err(|error| error.to_string())
}

pub(crate) struct IndexedDownload {
    pub video_id: String,
    pub path: PathBuf,
    pub stamp: Option<String>,
}

fn indexed_download(row: &rusqlite::Row<'_>) -> rusqlite::Result<IndexedDownload> {
    Ok(IndexedDownload {
        video_id: row.get(0)?,
        path: PathBuf::from(row.get::<_, String>(1)?),
        stamp: row.get(2)?,
    })
}

#[cfg(desktop)]
pub(crate) fn for_playlist(conn: &Connection, playlist_id: &str) -> Result<Vec<IndexedDownload>, String> {
    let mut statement = conn.prepare(
        "SELECT video_id, path, file_stamp FROM youtube_downloads WHERE playlist_id = ?1 ORDER BY video_id",
    ).map_err(|error| error.to_string())?;
    let rows = statement.query_map([playlist_id], indexed_download).map_err(|error| error.to_string())?;
    rows.collect::<Result<_, _>>().map_err(|error| error.to_string())
}

#[cfg(desktop)]
pub(crate) fn other_paths(conn: &Connection, playlist_id: &str) -> Result<Vec<String>, String> {
    let mut statement = conn.prepare(
        "SELECT path FROM youtube_downloads d JOIN playlists p ON p.id = d.playlist_id WHERE d.playlist_id != ?1
         UNION ALL SELECT path FROM playlist_entries WHERE playlist_id != ?1 AND
           (path LIKE '/%' OR path LIKE 'file:%' OR path LIKE '_:%' OR substr(path, 1, 1) = char(92))",
    ).map_err(|error| error.to_string())?;
    let rows = statement.query_map([playlist_id], |row| row.get(0)).map_err(|error| error.to_string())?;
    rows.collect::<Result<_, _>>().map_err(|error| error.to_string())
}

#[cfg(desktop)]
pub(crate) fn forget(conn: &Connection, playlist_id: &str, entry: &IndexedDownload) -> Result<(), String> {
    conn.execute(
        "DELETE FROM youtube_downloads WHERE (playlist_id = ?1 OR playlist_id NOT IN (SELECT id FROM playlists))
         AND video_id = ?2 AND path = ?3",
        params![playlist_id, entry.video_id, entry.path.to_str()],
    ).map(|_| ()).map_err(|error| error.to_string())
}

pub(crate) fn candidates(
    conn: &Connection,
    video_id: &str,
    playlist_id: Option<&str>,
    format_key: Option<&str>,
) -> Result<Vec<IndexedDownload>, String> {
    // A scoped lookup is for the drawer. Playback can also reuse another
    // playlist's copy if the original is gone or its drive is disconnected.
    let mut statement = conn.prepare_cached(
        "SELECT video_id, path, file_stamp FROM youtube_downloads
         WHERE video_id = ?1 AND (?2 IS NULL OR playlist_id = ?2)
           AND (?3 IS NULL OR format_key = ?3)
         ORDER BY playlist_id = (SELECT playback_playlist_id FROM playlist_state WHERE singleton = 1) DESC",
    ).map_err(|error| error.to_string())?;
    let rows = statement.query_map(params![video_id, playlist_id, format_key], indexed_download)
        .map_err(|error| error.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|error| error.to_string())
}

#[cfg(test)]
fn paths(
    conn: &Connection,
    video_id: &str,
    playlist_id: Option<&str>,
    format_key: Option<&str>,
) -> Result<Vec<PathBuf>, String> {
    Ok(candidates(conn, video_id, playlist_id, format_key)?.into_iter().map(|entry| entry.path).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_db() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        crate::store::media_db::ensure_schema(&mut conn).unwrap();
        conn.execute(
            "INSERT INTO playlists (id, name, created_at, updated_at, order_index)
             VALUES ('one', 'Music', 1, 1, 1), ('two', 'Other', 1, 1, 2)",
            [],
        ).unwrap();
        conn
    }

    #[test]
    fn overrides_follow_the_playlist_through_rename_and_clear_on_reset_or_delete() {
        let conn = test_db();
        let inherit = PlaylistDownloadSettings::default();
        let custom = PlaylistDownloadSettings {
            directory: Some(std::env::temp_dir().join("音乐 Videos ").to_str().unwrap().to_owned()),
            max_height: Some(2160),
            video_codec: Some("AV1".to_string()),
        };
        save_settings(&conn, "one", &custom).unwrap();
        conn.execute("UPDATE playlists SET name = 'New name' WHERE id = 'one'", []).unwrap();
        assert_eq!(load_settings(&conn, "one").unwrap(), custom);
        assert_eq!(load_settings(&conn, "two").unwrap(), inherit);

        let codec_only = PlaylistDownloadSettings { video_codec: Some("Auto".to_string()), ..Default::default() };
        save_settings(&conn, "one", &codec_only).unwrap();
        assert_eq!(load_settings(&conn, "one").unwrap(), codec_only);
        save_settings(&conn, "one", &inherit).unwrap();
        assert_eq!(load_settings(&conn, "one").unwrap(), inherit);
        save_settings(&conn, "two", &custom).unwrap();
        conn.execute("DELETE FROM playlists WHERE id = 'two'", []).unwrap();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM playlist_download_settings", [], |row| row.get(0)).unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn invalid_download_settings_leave_the_previous_values_untouched() {
        let conn = test_db();
        let saved = PlaylistDownloadSettings { max_height: Some(720), ..Default::default() };
        save_settings(&conn, "one", &saved).unwrap();
        for invalid in [
            PlaylistDownloadSettings { directory: Some("relative".to_string()), ..Default::default() },
            PlaylistDownloadSettings { max_height: Some(721), ..Default::default() },
            PlaylistDownloadSettings { video_codec: Some("Unknown".to_string()), ..Default::default() },
        ] {
            assert!(save_settings(&conn, "one", &invalid).is_err());
            assert_eq!(load_settings(&conn, "one").unwrap(), saved);
        }
    }

    #[test]
    fn upgrading_existing_downloads_keeps_playback_but_excludes_unknown_formats_from_reuse() {
        let mut conn = test_db();
        conn.execute_batch(
            "ALTER TABLE youtube_downloads DROP COLUMN format_key;
             ALTER TABLE youtube_downloads DROP COLUMN file_stamp;
             INSERT INTO youtube_downloads (video_id, playlist_id, path) VALUES ('id', 'one', 'old.mp4');",
        ).unwrap();
        crate::store::media_db::ensure_schema(&mut conn).unwrap();
        assert_eq!(paths(&conn, "id", None, None).unwrap(), [Path::new("old.mp4")]);
        assert!(paths(&conn, "id", None, Some("720:AV1")).unwrap().is_empty());
    }

    #[test]
    fn paths_are_playlist_scoped_and_prefer_the_playback_playlist() {
        let conn = test_db();
        conn.execute("UPDATE playlist_state SET playback_playlist_id = 'two' WHERE singleton = 1", []).unwrap();
        let first = Path::new("Music/First.mp4");
        let second = Path::new("Other/Second.mp4");
        register(&conn, "id", "one", first, Some("720:AV1")).unwrap();
        register(&conn, "id", "two", second, Some("1080:AV1")).unwrap();
        ensure_index(&conn).unwrap();
        assert_eq!(paths(&conn, "id", None, None).unwrap(), [second, first]);
        assert_eq!(paths(&conn, "id", Some("one"), None).unwrap(), [first]);
        assert_eq!(paths(&conn, "id", None, Some("720:AV1")).unwrap(), [first]);
        assert!(paths(&conn, "id", Some("one"), Some("1080:AV1")).unwrap().is_empty());
        assert!(paths(&conn, "ID", None, None).unwrap().is_empty());
        let moved = Path::new("Downloads/New location.mp4");
        register(&conn, "id", "one", moved, Some("1080:AV1")).unwrap();
        assert_eq!(paths(&conn, "id", None, Some("1080:AV1")).unwrap(), [second, moved]);
        assert!(paths(&conn, "id", None, Some("720:AV1")).unwrap().is_empty());
    }
}
