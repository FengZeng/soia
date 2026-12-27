use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};

const MAX_BYTES: usize = 10 * 1024 * 1024;

pub(super) struct LogFile {
    path: PathBuf,
    writer: Option<BufWriter<File>>,
    bytes: usize,
    lock: File,
}

impl LogFile {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let name = path.file_name().ok_or_else(|| io::Error::other("Missing log file name"))?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let lock = file_options().read(true).write(true).truncate(false)
            .open(path.with_file_name(format!(".{}.lock", name.to_string_lossy())))?;
        lock.try_lock()?;

        let mut log = Self {
            path: path.to_owned(),
            writer: None,
            bytes: 0,
            lock,
        };
        rotate_nonempty(path)?;
        log.writer = Some(open_writer(path)?);
        Ok(log)
    }

    pub(super) fn write_line(&mut self, line: &str) -> io::Result<()> {
        let mut end = line.len().min(MAX_BYTES - 1);
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        let line = &line[..end];
        let size = line.len() + 1;
        if self.bytes + size > MAX_BYTES {
            self.flush()?;
            // Windows may refuse to rename a file while it is open.
            drop(self.writer.take());
            rotate_nonempty(&self.path)?;
            self.writer = Some(open_writer(&self.path)?);
            self.bytes = 0;
        }
        writeln!(self.writer()?, "{line}")?;
        self.bytes += size;
        Ok(())
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        self.writer()?.flush()
    }

    fn writer(&mut self) -> io::Result<&mut BufWriter<File>> {
        self.writer.as_mut().ok_or_else(|| io::Error::other("Log file is closed"))
    }
}

impl Drop for LogFile {
    fn drop(&mut self) {
        // Flush and close the buffered file before another instance can rotate it.
        // On Windows a lock released by closing the handle can linger briefly.
        drop(self.writer.take());
        let _ = self.lock.unlock();
    }
}

fn file_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options
}

fn open_writer(path: &Path) -> io::Result<BufWriter<File>> {
    let file = file_options().append(true).open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Creation mode doesn't affect an empty log left by an older version.
        if file.metadata()?.permissions().mode() & 0o777 != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(BufWriter::new(file))
}

fn log_size(path: &Path) -> io::Result<Option<u64>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata.len())),
        Ok(_) => Err(io::Error::other("Expected a regular log file")),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn rotate_nonempty(path: &Path) -> io::Result<()> {
    if log_size(path)?.unwrap_or(0) == 0 {
        return Ok(());
    }
    let suffix = path.extension().and_then(|s| s.to_str()).unwrap_or("log");
    let previous = path.with_extension(format!("prev.{suffix}"));
    let second = path.with_extension(format!("prev.2.{suffix}"));
    let third = path.with_extension(format!("prev.3.{suffix}"));
    for (from, to) in [(&second, &third), (&previous, &second)] {
        if log_size(from)?.is_some() {
            fs::rename(from, to)?;
        }
    }
    fs::rename(path, previous)
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux", target_os = "windows")))]
mod tests {
    use super::*;

    #[test]
    fn keeps_three_previous_sessions_and_skips_empty_files() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("logs/soia.log");
        for session in ["one", "two", "three", "four", "five"] {
            let mut log = LogFile::open(&path).unwrap();
            log.write_line(session).unwrap();
            log.flush().unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), format!("{session}\n"));
        }
        drop(LogFile::open(&path).unwrap());
        drop(LogFile::open(&path).unwrap());
        for (ext, expected) in [("prev.log", "five\n"), ("prev.2.log", "four\n"), ("prev.3.log", "three\n")] {
            assert_eq!(fs::read_to_string(path.with_extension(ext)).unwrap(), expected);
        }
    }

    #[test]
    fn rolls_whole_lines_at_the_byte_limit_without_splitting_utf8() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("soia.log");
        let mut log = LogFile::open(&path).unwrap();
        log.write_line(&"a".repeat(MAX_BYTES - 1)).unwrap();
        log.write_line(&"🦀".repeat(MAX_BYTES / 4)).unwrap();
        log.write_line("next").unwrap();
        log.flush().unwrap();
        assert_eq!(fs::metadata(path.with_extension("prev.2.log")).unwrap().len(), MAX_BYTES as u64);
        let previous = fs::read_to_string(path.with_extension("prev.log")).unwrap();
        assert_eq!(previous.len(), MAX_BYTES - 3);
        assert!(previous.ends_with("🦀\n"));
        assert_eq!(fs::read_to_string(path).unwrap(), "next\n");
    }

    #[test]
    fn another_instance_cannot_rotate_the_active_log() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("soia.log");
        let mut first = LogFile::open(&path).unwrap();
        first.write_line("running").unwrap();
        first.flush().unwrap();
        assert!(matches!(LogFile::open(&path), Err(error) if error.kind() == ErrorKind::WouldBlock));
        let other = path.with_file_name("soia.2.log");
        LogFile::open(&other).unwrap().write_line("second").unwrap();
        drop(LogFile::open(&other).unwrap());
        assert_eq!(fs::read_to_string(temp.path().join("soia.2.prev.log")).unwrap(), "second\n");
        assert!(!temp.path().join("soia.prev.log").exists());
        assert_eq!(fs::read_to_string(&path).unwrap(), "running\n");
        drop(first);
        assert!(LogFile::open(&path).is_ok());
    }

    #[test]
    fn drop_flushes_and_unlocks_even_with_a_duplicate_handle() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("soia.log");
        let mut first = LogFile::open(&path).unwrap();
        let duplicate = first.lock.try_clone().unwrap();
        first.write_line("last line").unwrap();
        drop(first);
        let _second = LogFile::open(&path).unwrap();
        assert_eq!(fs::read_to_string(path.with_extension("prev.log")).unwrap(), "last line\n");
        drop(duplicate);
    }

    #[cfg(unix)]
    #[test]
    fn new_files_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        drop(LogFile::open(&temp.path().join("soia.log")).unwrap());
        for name in ["soia.log", ".soia.log.lock"] {
            let permissions = fs::metadata(temp.path().join(name)).unwrap().permissions();
            assert_eq!(permissions.mode() & 0o077, 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn reused_empty_log_is_private_before_writing() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("soia.log");
        fs::write(&path, "").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let _log = LogFile::open(&path).unwrap();
        assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn failed_rotation_preserves_the_current_log() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("soia.log");
        fs::write(&path, "keep me").unwrap();
        fs::create_dir(path.with_extension("prev.log")).unwrap();
        assert!(LogFile::open(&path).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "keep me");
    }
}
