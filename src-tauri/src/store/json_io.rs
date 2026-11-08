use serde::de::DeserializeOwned;
use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub fn read_json_or_default<T: DeserializeOwned + Default>(path: &Path) -> Result<T, String> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(T::default()),
        Err(error) => return Err(format!("Failed to read {}: {error}", path.display())),
    };
    serde_json::from_str(&content)
        .map_err(|error| format!("Failed to parse {}: {error}; original file was preserved", path.display()))
}

pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let content = serde_json::to_string(value).map_err(|e| e.to_string())?;
    write_atomically(path, |file| file.write_all(content.as_bytes()))
        .map_err(|error| format!("Failed to save {}: {error}", path.display()))
}

struct PendingFile(PathBuf);

impl Drop for PendingFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn write_atomically(
    path: &Path,
    write_content: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let file_name = path.file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Expected a file path"))?;
    let mut temporary_name = std::ffi::OsString::from(".");
    temporary_name.push(file_name);
    temporary_name.push(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let temporary_path = path.with_file_name(temporary_name);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary_path)?;
    let pending = PendingFile(temporary_path);
    let write_result = write_content(&mut file)
        .and_then(|_| file.flush())
        .and_then(|_| file.sync_all());
    drop(file);
    write_result?;
    // The temporary file is on the same filesystem. Rust's rename replaces the
    // destination on both Unix and Windows without first removing the old file.
    fs::rename(&pending.0, path)?;
    #[cfg(unix)]
    {
        let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("soia-json-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn interrupted_write_preserves_original_and_removes_temporary_file() {
        let directory = TestDirectory::new();
        let path = directory.0.join("state.json");
        fs::write(&path, br#"{"volume":75}"#).unwrap();

        let result = write_atomically(&path, |file| {
            file.write_all(br#"{"volume":"#)?;
            Err(io::Error::new(io::ErrorKind::WriteZero, "injected write failure"))
        });

        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), br#"{"volume":75}"#);
        assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
    }

    #[test]
    fn atomic_write_replaces_an_existing_file() {
        let directory = TestDirectory::new();
        let path = directory.0.join("state.json");
        write_json(&path, &vec!["old"]).unwrap();
        write_json(&path, &vec!["new", "complete"]).unwrap();

        assert_eq!(read_json_or_default::<Vec<String>>(&path).unwrap(), vec!["new", "complete"]);
        assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
    }

    #[test]
    fn serialization_failure_does_not_modify_original() {
        struct InvalidValue;
        impl Serialize for InvalidValue {
            fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("injected serialization failure"))
            }
        }

        let directory = TestDirectory::new();
        let path = directory.0.join("state.json");
        fs::write(&path, br#"{"volume":75}"#).unwrap();

        assert!(write_json(&path, &InvalidValue).is_err());
        assert_eq!(fs::read(&path).unwrap(), br#"{"volume":75}"#);
        assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
    }

    #[test]
    fn malformed_json_is_preserved_and_does_not_become_an_empty_store() {
        let directory = TestDirectory::new();
        let path = directory.0.join("connections.json");
        let broken = b"[{\"id\":\"server\"";
        fs::write(&path, broken).unwrap();

        let error = read_json_or_default::<Vec<String>>(&path).unwrap_err();

        assert!(error.contains("connections.json"));
        assert_eq!(fs::read(&path).unwrap(), broken);
        assert_eq!(read_json_or_default::<Vec<String>>(&directory.0.join("missing.json")).unwrap(), Vec::<String>::new());
    }
}
