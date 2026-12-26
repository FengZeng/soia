use std::env;
use std::ffi::OsStr;
use std::path::Path;

const BINARY: &str = if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" };

// Applications launched from Finder may not inherit the shell's Homebrew PATH.
#[cfg(target_os = "macos")]
const FALLBACK_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin"];
#[cfg(not(target_os = "macos"))]
const FALLBACK_DIRS: &[&str] = &[];

// yt-dlp also looks up helpers such as Deno and FFmpeg after it starts.
// Use the same search path for the download format decision and the child.
#[cfg(desktop)]
pub(super) fn dependency_path() -> std::ffi::OsString {
    let path = env::var_os("PATH").unwrap_or_default();
    #[cfg(target_os = "macos")]
    let path = macos_dependency_path(&path, env::home_dir().as_deref());
    path
}

#[cfg(target_os = "macos")]
fn macos_dependency_path(inherited: &OsStr, home: Option<&Path>) -> std::ffi::OsString {
    // The download working directory must not participate in tool lookup.
    let mut dirs: Vec<_> = env::split_paths(inherited).filter(|dir| dir.is_absolute()).collect();
    if dirs.is_empty() {
        dirs.extend(env::split_paths("/usr/bin:/bin:/usr/sbin:/sbin"));
    }
    let deno = home.filter(|dir| dir.is_absolute() && !dir.as_os_str().as_encoded_bytes().contains(&b':'))
        .map(|dir| dir.join(".deno/bin"));
    for dir in FALLBACK_DIRS.iter().map(std::path::PathBuf::from).chain(deno) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    env::join_paths(dirs).unwrap_or_else(|_| inherited.to_owned())
}

pub(super) fn resolve(configured: Option<&str>) -> Option<String> {
    find(
        configured,
        env::var("SOIA_YTDL_PATH").ok().as_deref(),
        env::var_os("PATH").as_deref(),
        FALLBACK_DIRS,
    )
}

pub(super) fn discover() -> Vec<String> {
    if cfg!(mobile) { return Vec::new(); }
    unique_paths(candidates(
        env::var("SOIA_YTDL_PATH").ok().as_deref(),
        env::var_os("PATH").as_deref(),
        FALLBACK_DIRS,
    ))
}

fn unique_paths(paths: impl Iterator<Item = String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    paths.filter(|path| {
        // Keep the first spelling (e.g. Homebrew's stable symlink) in the picker.
        seen.insert(std::fs::canonicalize(path).unwrap_or_else(|_| path.into()))
    }).collect()
}

fn find(
    configured: Option<&str>,
    env_override: Option<&str>,
    search_path: Option<&OsStr>,
    fallback_dirs: &[&str],
) -> Option<String> {
    if let Some(path) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        let resolved = executable(Path::new(path));
        if resolved.is_none() {
            log::warn!("Configured yt-dlp executable is unavailable");
        }
        return resolved;
    }

    candidates(env_override, search_path, fallback_dirs).next()
}

fn candidates<'a>(
    env_override: Option<&'a str>,
    search_path: Option<&'a OsStr>,
    fallback_dirs: &'a [&'a str],
) -> impl Iterator<Item = String> + 'a {
    let configured = env_override.map(str::trim).filter(|s| !s.is_empty())
        .and_then(|path| executable(Path::new(path)));
    // Empty and relative PATH entries would let the working directory select the tool.
    let paths = search_path.into_iter().flat_map(env::split_paths)
        .filter(|dir| dir.is_absolute())
        .filter_map(|dir| executable(&dir.join(BINARY)));
    let fallbacks = fallback_dirs.iter()
        .filter_map(|dir| executable(&Path::new(dir).join(BINARY)));
    configured.into_iter().chain(paths).chain(fallbacks)
}

fn executable(path: &Path) -> Option<String> {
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
    std::path::absolute(path).ok()?.into_os_string().into_string().ok()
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

    #[cfg(target_os = "macos")]
    #[test]
    fn finder_path_gets_homebrew_and_standalone_deno_after_system_tools() {
        let finder = OsStr::new("/usr/bin:/bin:/usr/sbin:/sbin");
        let home = Some(Path::new("/Users/Test User"));
        let expected = "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin:/Users/Test User/.deno/bin";
        assert_eq!(macos_dependency_path(finder, home), expected);
        assert_eq!(macos_dependency_path(OsStr::new(""), home), expected);
        assert_eq!(macos_dependency_path(OsStr::new(expected), home), expected);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn helper_lookup_preserves_custom_priority_and_excludes_working_directory() {
        let path = OsStr::new("/custom/bin::.:tools:/usr/local/bin:/usr/bin");
        for home in [None, Some(Path::new("relative")), Some(Path::new("/Users/a:b"))] {
            assert_eq!(macos_dependency_path(path, home), "/custom/bin:/usr/local/bin:/usr/bin:/opt/homebrew/bin");
        }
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
    fn picker_preserves_search_order_and_merges_duplicate_installs() {
        let root = tempfile::tempdir().unwrap();
        let preferred = install(&root.path().join("override"));
        let second = install(&root.path().join("bin"));
        let fallback = install(root.path());
        let alias = root.path().join("alias");
        #[cfg(unix)]
        std::os::unix::fs::symlink(second.parent().unwrap(), &alias).unwrap();
        let search = env::join_paths([
            Path::new("."), second.parent().unwrap(), preferred.parent().unwrap(), &alias,
        ]).unwrap();
        let paths = unique_paths(candidates(preferred.to_str(), Some(&search), &[root.path().to_str().unwrap()]));
        assert_eq!(paths, [preferred, second, fallback].map(|path| path.to_str().unwrap().to_owned()));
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
