use crate::store::media_db;
use crate::store::play_history::{history_key, PlayHistoryEntry};
use rusqlite::{params, params_from_iter, OptionalExtension, Transaction};

const RESUME_FROM_START_THRESHOLD: f64 = 0.99;

fn resolve_resume_position_from_history(
    history: Option<(f64, f64)>,
    skip_intro_seconds: f64,
) -> f64 {
    let skip_intro_seconds = if skip_intro_seconds.is_finite() {
        skip_intro_seconds.max(0.0)
    } else {
        0.0
    };
    let resume_position = match history {
        Some((last_position, duration)) => {
            let last_position = if last_position.is_finite() {
                last_position.max(0.0)
            } else {
                0.0
            };
            if duration.is_finite()
                && duration > 0.0
                && last_position / duration > RESUME_FROM_START_THRESHOLD
            {
                0.0
            } else {
                last_position
            }
        }
        None => 0.0,
    };
    resume_position.max(skip_intro_seconds)
}

const PLAY_HISTORY_UPSERT_SQL: &str = "INSERT INTO play_history (
         id,
         path,
         title,
         last_position,
         duration,
         last_played_at,
         is_pinned,
         is_live_playback,
         external_audio,
         external_sub,
         created_at,
         updated_at,
         record_version,
         last_modified_by_device_id,
         sync_status
     )
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, ?13, 1)
     ON CONFLICT(path) DO UPDATE SET
         title = excluded.title,
         last_position = excluded.last_position,
         duration = excluded.duration,
         last_played_at = excluded.last_played_at,
         is_pinned = excluded.is_pinned,
         is_live_playback = excluded.is_live_playback,
         external_audio = excluded.external_audio,
         external_sub = excluded.external_sub,
         updated_at = excluded.updated_at,
         record_version = play_history.record_version + 1,
         last_modified_by_device_id = excluded.last_modified_by_device_id,
         sync_status = 1";

const PLAY_HISTORY_PROGRESS_UPSERT_SQL: &str = "INSERT INTO play_history (
         id,
         path,
         title,
         last_position,
         duration,
         last_played_at,
         is_pinned,
         is_live_playback,
         external_audio,
         external_sub,
         created_at,
         updated_at,
         record_version,
         last_modified_by_device_id,
         sync_status
     )
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, ?13, 1)
     ON CONFLICT(path) DO UPDATE SET
         title = CASE
             WHEN play_history.title = '' THEN excluded.title
             ELSE play_history.title
         END,
         last_position = excluded.last_position,
         duration = CASE WHEN ?14 AND excluded.duration <= 0 THEN play_history.duration ELSE excluded.duration END,
         last_played_at = excluded.last_played_at,
         is_live_playback = CASE WHEN ?14 THEN play_history.is_live_playback ELSE excluded.is_live_playback END,
         updated_at = excluded.updated_at,
         record_version = play_history.record_version + 1,
         last_modified_by_device_id = excluded.last_modified_by_device_id,
         sync_status = 1";

const TOMBSTONE_UPSERT_SQL: &str = "INSERT INTO sync_tombstones (
         id,
         entity_type,
         entity_id,
         payload,
         deleted_at,
         record_version,
         last_modified_by_device_id,
         sync_status
     )
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 2)
     ON CONFLICT(entity_type, entity_id) DO UPDATE SET
         payload = excluded.payload,
         deleted_at = excluded.deleted_at,
         record_version = excluded.record_version,
         last_modified_by_device_id = excluded.last_modified_by_device_id,
         sync_status = 2";

#[derive(Clone)]
struct DeleteCandidate {
    id: String,
    payload: String,
    record_version: i64,
}

fn serialize_external_tracks(tracks: &[String]) -> String {
    serde_json::to_string(tracks).unwrap_or_else(|_| "[]".into())
}

fn parse_external_tracks(value: String) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(&value).unwrap_or_default()
}

fn collect_rows<T>(rows: impl Iterator<Item = rusqlite::Result<T>>) -> Result<Vec<T>, String> {
    rows.map(|row| row.map_err(|e| e.to_string())).collect()
}

// Older versions stored the pasted URL, including mobile hosts and tracking
// parameters. Reconcile those rows in the startup transaction before any
// resume or track lookup. A second startup with canonical paths writes nothing.
pub(super) fn normalize_bilibili_history(tx: &Transaction<'_>) -> Result<(), String> {
    struct Alias {
        id: String,
        path: String,
        version: i64,
        audio: String,
        subs: String,
    }
    fn merge_tracks<'a>(values: impl Iterator<Item = &'a str>) -> Option<String> {
        let mut tracks = Vec::new();
        for value in values {
            for path in serde_json::from_str::<Vec<String>>(value).ok()? {
                if !tracks.contains(&path) { tracks.push(path); }
            }
        }
        Some(serialize_external_tracks(&tracks))
    }
    let mut groups = std::collections::HashMap::<String, Vec<Alias>>::new();
    {
        let mut stmt = tx.prepare(
            "SELECT id, path, record_version, external_audio, external_sub
             FROM play_history WHERE path LIKE '%bilibili.com%'
             ORDER BY last_played_at DESC, updated_at DESC, id"
        ).map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |row| Ok(Alias {
            id: row.get(0)?, path: row.get(1)?, version: row.get(2)?,
            audio: row.get(3)?, subs: row.get(4)?,
        })).map_err(|e| e.to_string())?;
        for row in rows {
            let row = row.map_err(|e| e.to_string())?;
            if let Some(key) = crate::playback_source::bilibili::video_key(&row.path) {
                groups.entry(key).or_default().push(row);
            }
        }
    }
    groups.retain(|key, rows| rows.len() > 1 || rows[0].path != *key);
    if groups.is_empty() {
        return Ok(());
    }
    let now = media_db::now_millis();
    let device = media_db::local_device_id(tx)?;
    for (key, rows) in groups {
        // The latest playback wins, even after a rewind. Preserve pins, track
        // choices and attached files from earlier visits to the same part.
        let latest = &rows[0];
        let (audio, subs) = if rows.len() == 1 {
            (None, None)
        } else {
            let audio = merge_tracks(rows.iter().map(|row| row.audio.as_str()));
            let subs = merge_tracks(rows.iter().map(|row| row.subs.as_str()));
            if audio.is_none() || subs.is_none() {
                log::warn!("Skipped merging Bilibili history with unreadable external tracks");
                continue;
            }
            (audio, subs)
        };
        let mut duplicates = Vec::new();
        for prior in &rows[1..] {
            // A track selection may have inserted a placeholder without a
            // playback clock. A real rewind to zero has a known duration.
            tx.execute(
                "UPDATE play_history AS current SET
                   is_pinned = MAX(current.is_pinned, old.is_pinned),
                   title = COALESCE(NULLIF(current.title, ''), old.title),
                   last_position = CASE WHEN current.last_position = 0 AND current.duration = 0
                       THEN old.last_position ELSE current.last_position END,
                   duration = CASE WHEN current.last_position = 0 AND current.duration = 0
                       THEN old.duration ELSE current.duration END,
                   selected_audio_track_path = CASE WHEN current.selected_audio_track_id IS NULL
                       THEN old.selected_audio_track_path ELSE current.selected_audio_track_path END,
                   selected_subtitle_track_path = CASE WHEN current.selected_subtitle_track_id IS NULL
                       THEN old.selected_subtitle_track_path ELSE current.selected_subtitle_track_path END,
                   selected_audio_track_id = COALESCE(current.selected_audio_track_id, old.selected_audio_track_id),
                   selected_subtitle_track_id = COALESCE(current.selected_subtitle_track_id, old.selected_subtitle_track_id)
                 FROM play_history AS old WHERE current.id = ?1 AND old.id = ?2",
                params![latest.id, prior.id],
            ).map_err(|e| e.to_string())?;
            duplicates.push(DeleteCandidate {
                id: prior.id.clone(), record_version: prior.version,
                payload: serde_json::json!({ "path": prior.path }).to_string(),
            });
        }
        if !duplicates.is_empty() {
            write_tombstones(tx, "play_history", &duplicates, &device, now)?;
            let ids = duplicates.into_iter().map(|row| row.id).collect::<Vec<_>>();
            delete_rows_by_ids(tx, "play_history", &ids)?;
            touch_sync_state(tx, "tombstones", now)?;
        }
        tx.execute(
            "UPDATE play_history SET path = ?1, external_audio = COALESCE(?2, external_audio),
               external_sub = COALESCE(?3, external_sub),
               updated_at = ?4, last_modified_by_device_id = ?5, sync_status = 1,
               record_version = record_version + 1 WHERE id = ?6",
            params![key, audio, subs, now, device, latest.id],
        ).map_err(|e| e.to_string())?;
    }
    touch_sync_state(tx, "play_history", now)
}

fn touch_sync_state(tx: &Transaction<'_>, scope: &str, now: i64) -> Result<(), String> {
    tx.execute(
        "UPDATE sync_state
         SET updated_at = ?1
         WHERE scope = ?2",
        params![now, scope],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn delete_rows_by_ids(tx: &Transaction<'_>, table: &str, ids: &[String]) -> Result<(), String> {
    if ids.is_empty() {
        return Ok(());
    }
    let placeholders = std::iter::repeat("?")
        .take(ids.len())
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("DELETE FROM {table} WHERE id IN ({placeholders})");
    tx.execute(&sql, params_from_iter(ids.iter()))
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn write_tombstones(
    tx: &Transaction<'_>,
    entity_type: &str,
    rows: &[DeleteCandidate],
    device_id: &str,
    deleted_at: i64,
) -> Result<(), String> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut stmt = tx
        .prepare(TOMBSTONE_UPSERT_SQL)
        .map_err(|e| e.to_string())?;
    for row in rows {
        let record_version = row.record_version.saturating_add(1);
        stmt.execute(params![
            format!("{entity_type}:{}", row.id),
            entity_type,
            row.id,
            row.payload,
            deleted_at,
            record_version,
            device_id,
        ])
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn select_play_history_delete_candidates(
    tx: &Transaction<'_>,
    entries: &[PlayHistoryEntry],
) -> Result<Vec<DeleteCandidate>, String> {
    if entries.is_empty() {
        let mut stmt = tx
            .prepare(
                "SELECT id, path, record_version
                 FROM play_history",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                let path: String = row.get(1)?;
                let payload = serde_json::json!({ "path": path }).to_string();
                Ok(DeleteCandidate {
                    id: row.get(0)?,
                    payload,
                    record_version: row.get(2)?,
                })
            })
            .map_err(|e| e.to_string())?;
        return collect_rows(rows);
    }

    let placeholders = std::iter::repeat("?")
        .take(entries.len())
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT id, path, record_version
         FROM play_history
         WHERE path NOT IN ({placeholders})"
    );
    let mut stmt = tx.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(
            params_from_iter(entries.iter().map(|entry| history_key(&entry.path))),
            |row| {
                let path: String = row.get(1)?;
                let payload = serde_json::json!({ "path": path }).to_string();
                Ok(DeleteCandidate {
                    id: row.get(0)?,
                    payload,
                    record_version: row.get(2)?,
                })
            },
        )
        .map_err(|e| e.to_string())?;
    collect_rows(rows)
}

pub(super) fn trim_play_history(tx: &Transaction<'_>, device_id: &str, now: i64) -> Result<(), String> {
    let mut stmt = tx
        .prepare(
            "SELECT id, path, record_version
             FROM play_history
             WHERE id NOT IN (
                 SELECT id
                 FROM play_history
                 ORDER BY is_pinned DESC, last_played_at DESC
                 LIMIT ?1
             )",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([media_db::MAX_PLAY_HISTORY], |row| {
            let path: String = row.get(1)?;
            let payload = serde_json::json!({ "path": path }).to_string();
            Ok(DeleteCandidate {
                id: row.get(0)?,
                payload,
                record_version: row.get(2)?,
            })
        })
        .map_err(|e| e.to_string())?;
    let candidates = collect_rows(rows)?;

    write_tombstones(tx, "play_history", &candidates, device_id, now)?;
    let ids = candidates
        .into_iter()
        .map(|item| item.id)
        .collect::<Vec<_>>();
    delete_rows_by_ids(tx, "play_history", &ids)?;
    Ok(())
}

fn upsert_play_history_entries(
    tx: &Transaction<'_>,
    entries: &[PlayHistoryEntry],
    device_id: &str,
    now: i64,
) -> Result<(), String> {
    let mut stmt = tx
        .prepare(PLAY_HISTORY_UPSERT_SQL)
        .map_err(|e| e.to_string())?;
    for entry in entries {
        if crate::cast_receiver::is_receiver_key(&entry.path) { continue; }
        stmt.execute(params![
            media_db::normalize_uuid_or_new(&entry.id),
            history_key(&entry.path),
            entry.title,
            entry.last_position,
            entry.duration,
            entry.last_played_at,
            entry.is_pinned,
            entry.is_live_playback,
            serialize_external_tracks(&entry.external_audio_tracks),
            serialize_external_tracks(&entry.external_sub_tracks),
            now,
            now,
            device_id,
        ])
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn upsert_play_history_progress_entry(
    tx: &Transaction<'_>,
    entry: &PlayHistoryEntry,
    device_id: &str,
    now: i64,
    from_cast: bool,
) -> Result<(), String> {
    if crate::cast_receiver::is_receiver_key(&entry.path) { return Ok(()); }
    tx.execute(
        PLAY_HISTORY_PROGRESS_UPSERT_SQL,
        params![
            media_db::normalize_uuid_or_new(&entry.id),
            history_key(&entry.path),
            entry.title,
            entry.last_position,
            entry.duration,
            entry.last_played_at,
            entry.is_pinned,
            entry.is_live_playback,
            serialize_external_tracks(&entry.external_audio_tracks),
            serialize_external_tracks(&entry.external_sub_tracks),
            now,
            now,
            device_id,
            from_cast,
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn delete_play_history_except(
    tx: &Transaction<'_>,
    entries: &[PlayHistoryEntry],
    device_id: &str,
    now: i64,
) -> Result<(), String> {
    let candidates = select_play_history_delete_candidates(tx, entries)?;
    if candidates.is_empty() {
        return Ok(());
    }

    write_tombstones(tx, "play_history", &candidates, device_id, now)?;
    let ids = candidates
        .into_iter()
        .map(|item| item.id)
        .collect::<Vec<_>>();
    delete_rows_by_ids(tx, "play_history", &ids)?;
    Ok(())
}

pub fn load_play_history(app: &tauri::AppHandle) -> Result<Vec<PlayHistoryEntry>, String> {
    let conn = media_db::open_db(app)?;
    let mut stmt = conn
        .prepare(
            "SELECT id, path, title, last_position, duration, last_played_at, is_pinned, is_live_playback, external_audio, external_sub
             FROM play_history
             ORDER BY is_pinned DESC, last_played_at DESC
             LIMIT ?1",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([media_db::MAX_PLAY_HISTORY], |row| {
            Ok(PlayHistoryEntry {
                id: row.get(0)?,
                path: row.get(1)?,
                title: row.get(2)?,
                last_position: row.get(3)?,
                duration: row.get(4)?,
                last_played_at: row.get(5)?,
                is_pinned: row.get(6)?,
                is_live_playback: row.get(7)?,
                external_audio_tracks: parse_external_tracks(row.get(8)?),
                external_sub_tracks: parse_external_tracks(row.get(9)?),
            })
        })
        .map_err(|e| e.to_string())?;
    collect_rows(rows)
}

pub(crate) fn resolve_resume_position(
    app: &tauri::AppHandle,
    path: &str,
    skip_intro_seconds: f64,
) -> Result<super::play_history::PlaybackResume, String> {
    let conn = media_db::open_db(app)?;
    let history = conn
        .query_row(
            "SELECT last_position, duration, is_live_playback FROM play_history WHERE path = ?1",
            [history_key(path)],
            |row| Ok(((row.get(0)?, row.get(1)?), row.get::<_, bool>(2)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    Ok(super::play_history::PlaybackResume {
        position: resolve_resume_position_from_history(history.map(|(times, _)| times), skip_intro_seconds),
        was_live: history.is_some_and(|(_, live)| live),
    })
}

#[cfg(test)]
mod resume_tests {
    use super::resolve_resume_position_from_history;

    #[test]
    fn applies_skip_intro_with_or_without_history() {
        assert_eq!(resolve_resume_position_from_history(None, 12.0), 12.0);
        assert_eq!(
            resolve_resume_position_from_history(Some((0.0, 120.0)), 12.0),
            12.0,
        );
        assert_eq!(
            resolve_resume_position_from_history(Some((5.0, 120.0)), 12.0),
            12.0,
        );
        assert_eq!(
            resolve_resume_position_from_history(Some((30.0, 120.0)), 12.0),
            30.0,
        );
    }

    #[test]
    fn restarts_nearly_completed_media() {
        assert_eq!(
            resolve_resume_position_from_history(Some((99.5, 100.0)), 0.0),
            0.0,
        );
        assert_eq!(
            resolve_resume_position_from_history(Some((99.0, 100.0)), 0.0),
            99.0,
        );
        assert_eq!(
            resolve_resume_position_from_history(Some((99.5, 100.0)), 12.0),
            12.0,
        );
    }
}

#[cfg(test)]
mod track_preference_tests {
    use super::*;
    use crate::protocol::PlaybackSnapshotDto;
    use crate::store::track_preferences::{save_to_connection, TrackKind};

    #[test]
    fn cast_receiver_progress_and_track_changes_never_create_a_history_row() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        media_db::ensure_schema(&mut conn).unwrap();
        let entry = PlayHistoryEntry { path: "soia-receiver://session".into(), ..Default::default() };
        let snapshot = PlaybackSnapshotDto { playback_key: Some(entry.path.clone()), ..Default::default() };
        save_to_connection(&mut conn, &snapshot, TrackKind::Audio, 2, None, "device").unwrap();
        save_to_connection(&mut conn, &snapshot, TrackKind::Subtitle, 1, None, "device").unwrap();
        let tx = conn.transaction().unwrap();
        upsert_play_history_progress_entry(&tx, &entry, "device", 1, false).unwrap();
        upsert_play_history_entries(&tx, &[entry], "device", 2).unwrap();
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM play_history", [], |row| row.get(0)).unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn cast_checkpoints_allow_a_real_rewind_and_preserve_local_metadata() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        media_db::ensure_schema(&mut conn).unwrap();
        let tx = conn.transaction().unwrap();
        let original = PlayHistoryEntry {
            path: "episode".into(), title: "My title".into(), last_position: 461.0,
            duration: 686.0, is_pinned: true, is_live_playback: true,
            external_audio_tracks: vec!["audio.mka".into()], ..Default::default()
        };
        upsert_play_history_entries(&tx, &[original], "device", 1).unwrap();
        let mut entry = PlayHistoryEntry { path: "episode".into(), ..Default::default() };
        for position in [470.0, 7.0, 0.0] {
            entry.last_position = position;
            upsert_play_history_progress_entry(&tx, &entry, "device", 2, true).unwrap();
            let row: (String, f64, f64, bool, bool, String) = tx.query_row(
                "SELECT title, last_position, duration, is_pinned, is_live_playback, external_audio
                 FROM play_history WHERE path = 'episode'", [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
            ).unwrap();
            assert_eq!(row, ("My title".into(), position, 686.0, true, true, r#"["audio.mka"]"#.into()));
        }
    }

    #[test]
    fn stale_history_and_progress_updates_preserve_core_track_preferences() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        media_db::ensure_schema(&mut conn).unwrap();
        let snapshot = PlaybackSnapshotDto { playback_key: Some("video".into()), ..Default::default() };
        save_to_connection(&mut conn, &snapshot, TrackKind::Audio, 2, Some("dub.mka"), "device").unwrap();
        save_to_connection(&mut conn, &snapshot, TrackKind::Subtitle, 0, None, "device").unwrap();
        let entry: PlayHistoryEntry = serde_json::from_value(serde_json::json!({
            "path": "video", "lastPosition": 50, "duration": 120, "lastPlayedAt": 1,
        })).unwrap();
        let tx = conn.transaction().unwrap();
        upsert_play_history_entries(&tx, &[entry.clone()], "device", 2).unwrap();
        upsert_play_history_progress_entry(&tx, &entry, "device", 3, false).unwrap();
        tx.commit().unwrap();
        let selection: (Option<i64>, Option<i64>, Option<String>, f64) = conn.query_row(
            "SELECT selected_audio_track_id, selected_subtitle_track_id, selected_audio_track_path,
                    last_position FROM play_history WHERE path = 'video'", [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).unwrap();
        assert_eq!(selection, (Some(2), Some(0), Some("dub.mka".into()), 50.0));
        let tx = conn.transaction().unwrap();
        delete_play_history_except(&tx, &[], "device", 4).unwrap();
        tx.commit().unwrap();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM play_history", [], |row| row.get(0)).unwrap();
        assert_eq!(count, 0);
    }
}

pub fn save_play_history(
    app: &tauri::AppHandle,
    entries: Vec<PlayHistoryEntry>,
) -> Result<(), String> {
    let mut conn = media_db::open_db(app)?;
    let device_id = media_db::local_device_id(&conn)?;
    let now = media_db::now_millis();
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(|e| e.to_string())?;

    upsert_play_history_entries(&tx, &entries, &device_id, now)?;
    delete_play_history_except(&tx, &entries, &device_id, now)?;
    trim_play_history(&tx, &device_id, now)?;

    touch_sync_state(&tx, "play_history", now)?;
    touch_sync_state(&tx, "tombstones", now)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(())
}

pub fn save_play_history_entry(
    app: &tauri::AppHandle,
    entry: PlayHistoryEntry,
) -> Result<(), String> {
    let mut conn = media_db::open_db(app)?;
    let device_id = media_db::local_device_id(&conn)?;
    let now = media_db::now_millis();
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(|e| e.to_string())?;

    upsert_play_history_entries(&tx, &[entry], &device_id, now)?;
    trim_play_history(&tx, &device_id, now)?;

    touch_sync_state(&tx, "play_history", now)?;
    touch_sync_state(&tx, "tombstones", now)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(())
}

pub fn save_play_history_progress_entry(
    app: &tauri::AppHandle,
    entry: &PlayHistoryEntry,
    from_cast: bool,
) -> Result<(), String> {
    let mut conn = media_db::open_db(app)?;
    let device_id = media_db::local_device_id(&conn)?;
    let now = media_db::now_millis();
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(|e| e.to_string())?;

    upsert_play_history_progress_entry(&tx, entry, &device_id, now, from_cast)?;
    trim_play_history(&tx, &device_id, now)?;

    touch_sync_state(&tx, "play_history", now)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(())
}
