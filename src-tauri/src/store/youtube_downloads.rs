use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};

// This device-local index is independent of playlist sync. Renaming or deleting a
// playlist must not invalidate paths already used by playback and history.
pub(super) fn ensure_index(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS youtube_downloads (
             video_id TEXT NOT NULL,
             playlist_id TEXT NOT NULL,
             path TEXT NOT NULL,
             PRIMARY KEY (video_id, playlist_id)
         ) STRICT;",
    ).map_err(|error| error.to_string())
}

pub(crate) fn register(
    conn: &Connection,
    video_id: &str,
    playlist_id: &str,
    path: &Path,
) -> Result<(), String> {
    let path = path.to_str().ok_or("The video path is not valid UTF-8.")?;
    conn.execute(
        "INSERT INTO youtube_downloads (video_id, playlist_id, path) VALUES (?1, ?2, ?3)
         ON CONFLICT (video_id, playlist_id) DO UPDATE SET path = excluded.path",
        params![video_id, playlist_id, path],
    ).map(|_| ()).map_err(|error| error.to_string())
}

pub(crate) fn paths(
    conn: &Connection,
    video_id: &str,
    playlist_id: Option<&str>,
) -> Result<Vec<PathBuf>, String> {
    // A scoped lookup is for the drawer. Playback can also reuse another
    // playlist's copy if the original is gone or its drive is disconnected.
    let mut statement = conn.prepare_cached(
        "SELECT path FROM youtube_downloads
         WHERE video_id = ?1 AND (?2 IS NULL OR playlist_id = ?2)
         ORDER BY playlist_id = (SELECT playback_playlist_id FROM playlist_state WHERE singleton = 1) DESC",
    ).map_err(|error| error.to_string())?;
    let rows = statement.query_map(params![video_id, playlist_id], |row| {
        row.get::<_, String>(0).map(PathBuf::from)
    }).map_err(|error| error.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_playlist_scoped_and_prefer_the_playback_playlist() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::store::media_db::ensure_schema(&mut conn).unwrap();
        conn.execute(
            "INSERT INTO playlists (id, name, created_at, updated_at, order_index)
             VALUES ('one', 'Music', 1, 1, 1), ('two', 'Other', 1, 1, 2)",
            [],
        ).unwrap();
        conn.execute("UPDATE playlist_state SET playback_playlist_id = 'two' WHERE singleton = 1", []).unwrap();
        let first = Path::new("Music/First.mp4");
        let second = Path::new("Other/Second.mp4");
        register(&conn, "id", "one", first).unwrap();
        register(&conn, "id", "two", second).unwrap();
        ensure_index(&conn).unwrap();
        assert_eq!(paths(&conn, "id", None).unwrap(), [second, first]);
        assert_eq!(paths(&conn, "id", Some("one")).unwrap(), [first]);
        assert!(paths(&conn, "ID", None).unwrap().is_empty());
        let moved = Path::new("Downloads/New location.mp4");
        register(&conn, "id", "one", moved).unwrap();
        assert_eq!(paths(&conn, "id", Some("one")).unwrap(), [moved]);
    }
}
