use std::ffi::OsString;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

fn playlist_folder_name(name: &str) -> String {
    let mut folder = String::new();
    for ch in name.trim().chars() {
        let ch = if ch.is_control() || r#"<>:"/\|?*"#.contains(ch) { '_' } else { ch };
        if folder.len() + ch.len_utf8() > 180 {
            break;
        }
        folder.push(ch);
    }
    let folder = folder.trim_matches(|ch: char| ch == '.' || ch.is_whitespace());
    if folder.is_empty() {
        return "Playlist".to_owned();
    }

    // Windows reserves device names even when followed by a file extension.
    let stem = folder.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let device_number = stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT"));
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || device_number.is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n))
    {
        return format!("_{folder}");
    }
    folder.to_owned()
}

fn check_directory(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other("The playlist folder cannot be a link or junction."));
        }
    }
    if !metadata.is_dir() {
        return Err(io::Error::other("The playlist destination must be a regular directory."));
    }
    Ok(())
}

pub(super) fn playlist_directory(root: &Path, playlist_name: &str) -> io::Result<PathBuf> {
    let directory = root.join(playlist_folder_name(playlist_name));
    fs::create_dir_all(&directory)?;
    check_directory(&directory)?;
    Ok(directory)
}

pub(super) fn publish_staged(source: &Path, directory: &Path) -> io::Result<PathBuf> {
    // The user may have replaced the playlist folder while yt-dlp was running.
    check_directory(directory)?;
    let filename = source.file_name().ok_or_else(|| io::Error::other("Missing video filename."))?;
    let metadata = fs::symlink_metadata(source)?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(io::Error::other("The downloaded video is missing or empty."));
    }

    let mut destination = directory.join(filename);
    let mut number = 1;
    let mut staged = tempfile::TempPath::from_path(source);
    loop {
        match staged.persist_noclobber(&destination) {
            Ok(()) => return Ok(destination),
            Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
                staged = error.path;
                number += 1;
                let mut name = OsString::from(format!("({number}) "));
                name.push(filename);
                destination = directory.join(name);
            }
            Err(error) => return Err(error.error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("soia-destination-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn names_are_portable_single_path_components() {
        assert_eq!(playlist_folder_name(" 秋天的歌 · 2026 "), "秋天的歌 · 2026");
        assert_eq!(playlist_folder_name("A/B\\C:D?E\nF... "), "A_B_C_D_E_F");
        for name in ["", "   ", ".", ".."] {
            assert_eq!(playlist_folder_name(name), "Playlist");
        }
        for name in ["con", "PRN", "NUL.txt", "aux.", "CoM2", "lpt¹.log"] {
            assert!(playlist_folder_name(name).starts_with('_'));
        }
        assert_eq!(playlist_folder_name("Company"), "Company");
        let long = "音乐🎵".repeat(100);
        let truncated = playlist_folder_name(&long);
        assert!(long.starts_with(&truncated) && truncated.len() <= 180);
    }

    #[test]
    fn publishing_preserves_existing_files_and_the_video_id_suffix() {
        let root = TempDir::new();
        let base = root.0.join("Downloads");
        let destination = playlist_directory(&base, "../../Music").unwrap();
        assert_eq!(destination.parent(), Some(base.as_path()));
        let filename = "Song [X0-3a2B_yZ1].mp4";
        let source = root.0.join(filename);
        fs::write(&source, b"video").unwrap();
        fs::write(destination.join(filename), b"original").unwrap();
        let path = publish_staged(&source, &destination).unwrap();
        assert_eq!(path, destination.join(format!("(2) {filename}")));
        assert_eq!(fs::read(&path).unwrap(), b"video");
        assert_eq!(fs::read(destination.join(filename)).unwrap(), b"original");
        assert!(!source.exists());
    }

    #[cfg(unix)]
    #[test]
    fn refusing_links_is_rechecked_at_publish_time() {
        let root = TempDir::new();
        let destination = playlist_directory(&root.0, "Music").unwrap();
        let outside = TempDir::new();
        fs::remove_dir(&destination).unwrap();
        std::os::unix::fs::symlink(&outside.0, &destination).unwrap();
        assert!(playlist_directory(&root.0, "Music").is_err());
        let source = root.0.join("file.mp4");
        fs::write(&source, b"video").unwrap();
        assert!(publish_staged(&source, &destination).is_err());
        assert!(!outside.0.join("file.mp4").exists());
    }
}
