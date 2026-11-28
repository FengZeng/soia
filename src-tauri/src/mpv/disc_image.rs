use std::{
    ffi::{c_char, c_int, c_void, CStr, CString},
    sync::Mutex,
};

type SymbolLookup<'a> = dyn Fn(&CStr) -> *mut c_void + 'a;
type OpenDiscDir = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut DiscDir;
type OpenDiscFile = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut DiscFile;

// Public libbluray ABI from bluray.h and filesystem.h.
#[repr(C)]
struct DiscInfo {
    _bluray_detected: u8,
    _disc_name: *const c_char,
    udf_volume_id: *const c_char,
}

#[repr(C)]
struct DiscDirEntry {
    name: [u8; 256],
}

#[repr(C)]
struct DiscDir {
    _internal: *mut c_void,
    close: unsafe extern "C" fn(*mut DiscDir),
    read: unsafe extern "C" fn(*mut DiscDir, *mut DiscDirEntry) -> c_int,
}

#[repr(C)]
struct DiscFile {
    _internal: *mut c_void,
    close: unsafe extern "C" fn(*mut DiscFile),
    _seek: unsafe extern "C" fn(*mut DiscFile, i64, i32) -> i64,
    _tell: unsafe extern "C" fn(*mut DiscFile) -> i64,
    _eof: Option<unsafe extern "C" fn(*mut DiscFile) -> c_int>,
    read: unsafe extern "C" fn(*mut DiscFile, *mut u8, i64) -> i64,
}

pub(crate) fn disc_image_protocol(path: &str) -> Option<&'static str> {
    let path = CString::new(path).ok()?;
    // A cancelled playback request can still be finishing a native probe.
    static PROBE_LOCK: Mutex<()> = Mutex::new(());
    let _probe = PROBE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    with_libbluray(|lookup| probe_disc(&path, lookup))
}

fn probe_disc(path: &CStr, lookup: &SymbolLookup<'_>) -> Option<&'static str> {
    let init = lookup(c"bd_init");
    let open = lookup(c"bd_open_disc");
    let close = lookup(c"bd_close");
    if init.is_null() || open.is_null() || close.is_null() {
        return None;
    }

    // The required functions are exported by the loaded libbluray.
    unsafe {
        let init: unsafe extern "C" fn() -> *mut c_void = std::mem::transmute(init);
        let open: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int =
            std::mem::transmute(open);
        let close: unsafe extern "C" fn(*mut c_void) = std::mem::transmute(close);
        let disc = init();
        if disc.is_null() {
            return None;
        }
        let protocol = if open(disc, path.as_ptr(), std::ptr::null()) == 1 {
            Some("bluray")
        } else if probe_dvd(disc, lookup) {
            Some("dvd")
        } else {
            None
        };
        close(disc);
        protocol
    }
}

fn probe_dvd(disc: *mut c_void, lookup: &SymbolLookup<'_>) -> bool {
    let info = lookup(c"bd_get_disc_info");
    let open_dir = lookup(c"bd_open_dir");
    let open_file = lookup(c"bd_open_file_dec");
    if info.is_null() || open_dir.is_null() || open_file.is_null() {
        return false;
    }

    // libbluray keeps the UDF filesystem available when the image has no Blu-ray titles.
    // A volume ID confirms the image opened before using libbluray's file and directory APIs.
    unsafe {
        let info: unsafe extern "C" fn(*mut c_void) -> *const DiscInfo = std::mem::transmute(info);
        if !info(disc).as_ref().is_some_and(|info| !info.udf_volume_id.is_null()) {
            return false;
        }
        let open_dir: OpenDiscDir = std::mem::transmute(open_dir);
        let open_file: OpenDiscFile = std::mem::transmute(open_file);
        disc_entries(disc, open_dir, c"/", &[b"VIDEO_TS"]).iter().any(|directory| {
            disc_entries(disc, open_dir, directory, &[b"VIDEO_TS.IFO", b"VIDEO_TS.BUP"])
                .iter()
                .any(|file| {
                    let path = [directory.to_bytes(), b"/", file.to_bytes()].concat();
                    CString::new(path).is_ok_and(|path| has_dvd_manager_header(disc, open_file, &path))
                })
        })
    }
}

fn disc_entries(
    disc: *mut c_void,
    open_dir: OpenDiscDir,
    path: &CStr,
    names: &[&[u8]],
) -> Vec<CString> {
    let mut matched = Vec::new();
    // The directory belongs to this probe and is closed before closing the disc.
    unsafe {
        let dir = open_dir(disc, path.as_ptr());
        if dir.is_null() {
            return matched;
        }
        let read = (*dir).read;
        let close = (*dir).close;
        let mut entry = DiscDirEntry { name: [0; 256] };
        while read(dir, &mut entry) == 0 {
            if let Ok(name) = CStr::from_bytes_until_nul(&entry.name) {
                if names.iter().any(|target| name.to_bytes().eq_ignore_ascii_case(target)) {
                    matched.push(name.to_owned());
                }
            }
        }
        close(dir);
    }
    matched
}

fn has_dvd_manager_header(disc: *mut c_void, open_file: OpenDiscFile, path: &CStr) -> bool {
    const DVD_MANAGER_HEADER: &[u8] = b"DVDVIDEO-VMG";
    // Inspect the IFO or its backup without starting DVD navigation or reading VOBs.
    unsafe {
        let file = open_file(disc, path.as_ptr());
        if file.is_null() {
            return false;
        }
        let read = (*file).read;
        let close = (*file).close;
        let mut header = [0; DVD_MANAGER_HEADER.len()];
        let size = read(file, header.as_mut_ptr(), header.len() as i64);
        close(file);
        size == header.len() as i64 && header == DVD_MANAGER_HEADER
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn with_libbluray(probe: impl FnOnce(&SymbolLookup<'_>) -> Option<&'static str>) -> Option<&'static str> {
    probe(&|name| unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) })
}

#[cfg(target_os = "android")]
fn with_libbluray(probe: impl FnOnce(&SymbolLookup<'_>) -> Option<&'static str>) -> Option<&'static str> {
    // Android may keep libmpv and its dependencies outside the global symbol scope.
    let module = unsafe { libc::dlopen(c"libbluray.so".as_ptr(), libc::RTLD_NOLOAD | libc::RTLD_NOW) };
    if module.is_null() {
        return None;
    }
    let protocol = probe(&|name| unsafe { libc::dlsym(module, name.as_ptr()) });
    unsafe { libc::dlclose(module) };
    protocol
}

#[cfg(target_os = "windows")]
fn with_libbluray(probe: impl FnOnce(&SymbolLookup<'_>) -> Option<&'static str>) -> Option<&'static str> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleA(name: *const c_char) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    }

    let module = [
        c"libbluray-4.dll",
        c"libbluray-3.dll",
        c"libbluray-2.dll",
        c"libbluray.dll",
        c"bluray.dll",
    ]
    .into_iter()
    .map(|name| unsafe { GetModuleHandleA(name.as_ptr()) })
    .find(|module| !module.is_null())?;
    probe(&|name| unsafe { GetProcAddress(module, name.as_ptr()) })
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows", target_os = "android")))]
fn with_libbluray(_probe: impl FnOnce(&SymbolLookup<'_>) -> Option<&'static str>) -> Option<&'static str> {
    None
}
