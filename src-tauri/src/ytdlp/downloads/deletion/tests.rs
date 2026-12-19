use super::*;

struct Fixture {
    db: Connection,
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let mut db = Connection::open(root.path().join("media.db")).unwrap();
        db.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        media_db::ensure_schema(&mut db).unwrap();
        db.execute_batch(
            "INSERT INTO playlists (id, name, created_at, updated_at, order_index)
             VALUES ('one', 'Music', 1, 1, 1), ('two', 'Other', 1, 1, 2);",
        ).unwrap();
        fs::create_dir(root.path().join("moved")).unwrap();
        Self { db, root }
    }

    fn index(&self, playlist: &str, n: u8, path: &Path) {
        youtube_downloads::register(&self.db, &format!("video-{n:05}"), playlist, path, None).unwrap();
    }

    fn download(&self, playlist: &str, n: u8) -> PathBuf {
        let path = self.root.path().join(format!("Song # {playlist} [video-{n:05}].mp4"));
        fs::write(&path, vec![n; n as usize]).unwrap();
        self.index(playlist, n, &path);
        path
    }

    fn indexed(&self, playlist: &str) -> Vec<PathBuf> {
        youtube_downloads::for_playlist(&self.db, playlist).unwrap()
            .into_iter().map(|entry| entry.path).collect()
    }

    fn preview(&self) -> Preview {
        let db = Connection::open(self.root.path().join("media.db")).unwrap();
        DeletionPlan::read(db, "one".into()).unwrap().preview
    }

    fn confirm(&self, preview: &Preview) -> Result<DeletionPlan, String> {
        let db = Connection::open(self.root.path().join("media.db")).unwrap();
        DeletionPlan::confirmed(db, "one".into(), &preview.token)
    }

    fn move_file(&self, path: &Path) -> bool {
        let destination = self.root.path().join("moved").join(path.file_name().unwrap());
        fs::rename(path, destination).unwrap();
        true
    }
}

#[test]
fn protects_shared_paths_and_local_entries_but_not_separate_copies_of_the_same_video() {
    let f = Fixture::new();
    let shared = f.download("one", 1);
    f.index("two", 1, &shared);
    let local = f.download("one", 2);
    let linked = f.download("one", 3);
    let url = url::Url::from_file_path(&linked).unwrap();
    f.db.execute(
        "INSERT INTO playlist_entries (id, playlist_id, path, order_index, added_at,
             created_at, updated_at, last_modified_by_device_id)
         VALUES ('local', 'two', ?1, 0, 1, 1, 1, 'device'),
                ('url', 'two', ?2, 1, 1, 1, 1, 'device')",
        [local.to_str().unwrap(), url.as_str()],
    ).unwrap();
    let owned = f.download("one", 4);
    let copy = f.download("two", 4);
    let unrelated = f.root.path().join("Unindexed [video-00004].mp4");
    fs::write(&unrelated, b"unrelated").unwrap();

    let preview = f.preview();
    assert_eq!((preview.removable, preview.bytes, preview.shared, preview.unavailable), (1, 4, 3, 0));
    let plan = f.confirm(&preview).unwrap();
    f.db.execute("DELETE FROM playlists WHERE id = 'one'", []).unwrap();
    assert_eq!(plan.execute(|path| f.move_file(path)), 0);
    assert!(!owned.exists());
    for preserved in [&shared, &local, &linked, &copy, &unrelated] {
        assert!(preserved.is_file());
    }
    assert_eq!(f.indexed("two"), [shared, copy]);
}

#[test]
fn the_last_playlist_can_remove_a_shared_file_and_its_stale_index() {
    let f = Fixture::new();
    let shared = f.download("one", 1);
    f.index("two", 1, &shared);
    let preview = f.preview();
    assert_eq!((preview.removable, preview.shared), (0, 1));
    assert!(f.confirm(&preview).is_err());

    f.db.execute("DELETE FROM playlists WHERE id = 'two'", []).unwrap();
    assert_eq!(f.indexed("two"), [shared.clone()]);
    let plan = f.confirm(&f.preview()).unwrap();
    f.db.execute("DELETE FROM playlists WHERE id = 'one'", []).unwrap();
    assert_eq!(plan.execute(|path| f.move_file(path)), 0);
    assert!(!shared.exists());
    assert!(f.indexed("one").is_empty());
    assert!(f.indexed("two").is_empty());
}

#[test]
fn changed_downloads_or_new_references_require_a_fresh_confirmation() {
    let f = Fixture::new();
    let first = f.download("one", 1);
    let original = f.preview();
    let second = f.download("one", 2);
    assert!(f.confirm(&original).is_err());

    let both = f.preview();
    f.index("two", 1, &first);
    assert!(f.confirm(&both).is_err());
    assert!(f.confirm(&original).is_err());
    let remaining = f.preview();
    assert_eq!((remaining.removable, remaining.bytes), (1, 2));
    assert!(f.confirm(&remaining).is_ok());
    assert!(first.exists() && second.exists());
}

#[test]
fn missing_empty_replaced_and_unrecognized_files_and_directories_are_unavailable() {
    let f = Fixture::new();
    fs::remove_file(f.download("one", 1)).unwrap();
    let directory = f.root.path().join("Folder [video-00002].mp4");
    fs::create_dir(&directory).unwrap();
    f.index("one", 2, &directory);
    let empty = f.root.path().join("Empty [video-00003].mp4");
    fs::write(&empty, b"").unwrap();
    f.index("one", 3, &empty);
    fs::write(f.download("one", 4), b"replacement").unwrap();
    let unrelated = f.root.path().join("Personal.mp4");
    fs::write(&unrelated, b"personal").unwrap();
    f.index("one", 5, &unrelated);

    let preview = f.preview();
    assert_eq!((preview.removable, preview.bytes, preview.unavailable), (0, 0, 5));
    assert!(f.confirm(&preview).is_err());
}

#[cfg(unix)]
#[test]
fn refuses_symlinks_to_files_and_download_folders() {
    use std::os::unix::fs::symlink;

    let f = Fixture::new();
    let target = f.root.path().join("personal.mp4");
    fs::write(&target, b"personal").unwrap();
    let link = f.root.path().join("Link [video-00001].mp4");
    symlink(&target, &link).unwrap();
    f.index("one", 1, &link);

    let directory = f.root.path().join("original");
    fs::create_dir(&directory).unwrap();
    let alias = f.root.path().join("alias");
    symlink(&directory, &alias).unwrap();
    let through_link = alias.join("Song [video-00002].mp4");
    fs::write(&through_link, b"other").unwrap();
    f.index("one", 2, &through_link);
    let preview = f.preview();
    assert_eq!((preview.removable, preview.unavailable), (0, 2));
}

#[test]
fn execution_rechecks_files_and_only_forgets_successful_moves() {
    let f = Fixture::new();
    let good = f.download("one", 1);
    let denied = f.download("one", 2);
    let replaced = f.download("one", 3);
    let preview = f.preview();
    assert_eq!((preview.removable, preview.bytes), (3, 6));
    let plan = f.confirm(&preview).unwrap();
    f.db.execute("DELETE FROM playlists WHERE id = 'one'", []).unwrap();
    fs::write(&replaced, b"replacement").unwrap();
    let failed = plan.execute(|path| {
        assert_ne!(path, replaced.as_path());
        path != denied.as_path() && f.move_file(path)
    });
    assert_eq!(failed, 2);
    assert!(!good.exists());
    assert!(denied.is_file());
    assert_eq!(fs::read(&replaced).unwrap(), b"replacement");
    assert_eq!(f.indexed("one"), [denied, replaced]);
}
