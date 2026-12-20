use std::env;
use std::ffi::OsStr;
use std::path::Path;

const BINARY: &str = if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" };

// Applications launched from Finder may not inherit the shell's Homebrew PATH.
#[cfg(target_os = "macos")]
const FALLBACK_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin"];
#[cfg(not(target_os = "macos"))]
const FALLBACK_DIRS: &[&str] = &[];

pub(super) fn resolve(configured: Option<&str>) -> Option<String> {
    find(
        configured,
        env::var("SOIA_YTDL_PATH").ok().as_deref(),
        env::var_os("PATH").as_deref(),
        FALLBACK_DIRS,
    )
}

fn find(
    configured: Option<&str>,
    env_override: Option<&str>,
    search_path: Option<&OsStr>,
    fallback_dirs: &[&str],
) -> Option<String> {
    if let Some(path) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        let resolved = executable(Path::new(path), "settings");
        if resolved.is_none() {
            log::warn!("Configured yt-dlp executable is unavailable");
        }
        return resolved;
    }

    if let Some(path) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(resolved) = executable(Path::new(path), "SOIA_YTDL_PATH") {
            return Some(resolved);
        }
    }

    // Empty and relative PATH entries would let the working directory select the tool.
    if let Some(path) = search_path {
        for dir in env::split_paths(path).filter(|dir| dir.is_absolute()) {
            if let Some(resolved) = executable(&dir.join(BINARY), "PATH") {
                return Some(resolved);
            }
        }
    }
    fallback_dirs.iter().find_map(|dir| executable(&Path::new(dir).join(BINARY), "homebrew"))
}

fn executable(path: &Path, source: &str) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: name is NUL-terminated and lives for the duration of access().
        if unsafe { libc::access(name.as_ptr(), libc::X_OK) } != 0 {
            return None;
        }
    }
    let path = std::path::absolute(path).ok()?.into_os_string().into_string().ok()?;
    log::debug!("Found yt-dlp executable source={source}");
    Some(path)
}

#[cfg(all(test, desktop))]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn install(dir: &Path) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let file = dir.join(BINARY);
        fs::write(&file, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
        }
        file
    }

    #[test]
    fn absent_and_blank_settings_use_the_first_usable_path_entry() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("directory");
        let invalid = root.path().join("invalid");
        let first = root.path().join("with spaces");
        let last = root.path().join("last");
        fs::create_dir_all(directory.join(BINARY)).unwrap();
        #[cfg(unix)]
        {
            fs::create_dir_all(&invalid).unwrap();
            fs::write(invalid.join(BINARY), b"not executable").unwrap();
        }
        let search = env::join_paths([&directory, &invalid, &first, &last]).unwrap();
        assert!(find(None, None, Some(&search), &[]).is_none());
        let expected = install(&first);
        install(&last);
        for setting in [None, Some(""), Some("  ")] {
            let result = find(setting, None, Some(&search), &[]);
            assert_eq!(result.as_deref(), expected.to_str());
        }
    }

    #[test]
    fn explicit_setting_wins_and_an_invalid_selection_does_not_switch_tools() {
        let root = tempfile::tempdir().unwrap();
        let manual = install(&root.path().join("manual"));
        let other = install(root.path());
        let search = root.path().as_os_str();
        let resolve = || find(manual.to_str(), other.to_str(), Some(search), &[]);
        assert_eq!(resolve().as_deref(), manual.to_str());
        fs::remove_file(&manual).unwrap();
        assert_eq!(resolve(), None);
    }

    #[test]
    fn discovery_prefers_the_environment_override_then_path_then_platform_defaults() {
        let root = tempfile::tempdir().unwrap();
        let env_binary = install(&root.path().join("override"));
        let on_path = install(&root.path().join("bin"));
        let default = install(root.path());
        let dirs = [root.path().to_str().unwrap()];
        let search = on_path.parent().unwrap().as_os_str();
        let resolve = || find(Some(""), env_binary.to_str(), Some(search), &dirs);
        assert_eq!(resolve().as_deref(), env_binary.to_str());
        fs::remove_file(&env_binary).unwrap();
        assert_eq!(resolve().as_deref(), on_path.to_str());
        fs::remove_file(&on_path).unwrap();
        assert_eq!(resolve().as_deref(), default.to_str());
        assert_eq!(find(None, None, None, &[]), None);
    }
}
