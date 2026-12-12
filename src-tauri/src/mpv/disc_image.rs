use std::{
    cell::Cell,
    ffi::{c_char, c_int, c_void, CStr, CString},
    io,
    sync::Mutex,
};

const DISC_BLOCK_BYTES: usize = 2048;

type SymbolLookup<'a> = dyn Fn(&CStr) -> *mut c_void + 'a;
type ReadDiscAt<'a> = dyn FnMut(u64, &mut [u8]) -> io::Result<usize> + 'a;
type ReadDiscBlocks = unsafe extern "C" fn(*mut c_void, *mut c_void, c_int, c_int) -> c_int;
type ProbeBlurayUdf = unsafe extern "C" fn(u64, *mut c_void, ReadDiscBlocks) -> c_int;
type OpenDiscDir = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut DiscDir;
type OpenDiscFile = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut DiscFile;

enum DiscImage<'a> {
    Path(&'a CStr),
    Stream {
        reader: &'a mut ReadDiscAt<'a>,
        image_size: &'a Cell<Option<u64>>,
    },
}

pub(crate) enum DiscImageProbe {
    Standard(&'static str),
    BackupUdfAnchor,
}

impl DiscImageProbe {
    pub(crate) fn protocol(&self) -> &'static str {
        match self {
            Self::Standard(protocol) => protocol,
            Self::BackupUdfAnchor => "bluray",
        }
    }
}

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
    probe_disc(DiscImage::Path(&path)).map(|probe| probe.protocol())
}

pub(crate) fn probe_remote_disc_image(
    image_size: &Cell<Option<u64>>,
    mut read_at: impl FnMut(u64, &mut [u8]) -> io::Result<usize>,
) -> Option<DiscImageProbe> {
    probe_disc(DiscImage::Stream { reader: &mut read_at, image_size })
}

fn probe_disc(mut source: DiscImage<'_>) -> Option<DiscImageProbe> {
    // A cancelled playback request can still be finishing a native probe.
    static PROBE_LOCK: Mutex<()> = Mutex::new(());
    let _probe = PROBE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let protocol = with_libbluray(|lookup| {
        let init = lookup(c"bd_init");
        let close = lookup(c"bd_close");
        if init.is_null() || close.is_null() {
            return None;
        }

        // The required functions are exported by the loaded libbluray.
        unsafe {
            let init: unsafe extern "C" fn() -> *mut c_void = std::mem::transmute(init);
            let close: unsafe extern "C" fn(*mut c_void) = std::mem::transmute(close);
            let disc = init();
            if disc.is_null() {
                return None;
            }
            let protocol = match open_disc(disc, &mut source, lookup) {
                Some(1) => Some("bluray"),
                Some(_) if probe_dvd(disc, lookup) => Some("dvd"),
                _ => None,
            };
            close(disc);
            protocol
        }
    });
    protocol.map(DiscImageProbe::Standard).or_else(|| {
        let DiscImage::Stream { reader, image_size } = &mut source else {
            return None;
        };
        let image_size = image_size.get().filter(|size| *size > 0)?;
        let symbol = mpv_symbol(c"soia_probe_bluray_udf");
        if symbol.is_null() {
            return None;
        }
        let probe = unsafe { std::mem::transmute::<*mut c_void, ProbeBlurayUdf>(symbol) };
        probe_bluray_udf(image_size, reader, probe).then_some(DiscImageProbe::BackupUdfAnchor)
    })
}

fn probe_bluray_udf(
    image_size: u64,
    reader: &mut &mut ReadDiscAt<'_>,
    probe: ProbeBlurayUdf,
) -> bool {
    // The optional libmpv export runs synchronously and borrows the same block reader.
    unsafe {
        let context = (reader as *mut &mut ReadDiscAt<'_>).cast();
        probe(image_size, context, read_disc_blocks) == 1
    }
}

unsafe fn open_disc(
    disc: *mut c_void,
    source: &mut DiscImage<'_>,
    lookup: &SymbolLookup<'_>,
) -> Option<c_int> {
    match source {
        DiscImage::Path(path) => {
            let open = lookup(c"bd_open_disc");
            if open.is_null() {
                return None;
            }
            let open: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int =
                std::mem::transmute(open);
            Some(open(disc, path.as_ptr(), std::ptr::null()))
        }
        DiscImage::Stream { reader, .. } => {
            let open = lookup(c"bd_open_stream");
            if open.is_null() {
                return None;
            }
            let open: unsafe extern "C" fn(*mut c_void, *mut c_void, ReadDiscBlocks) -> c_int =
                std::mem::transmute(open);
            // Keep the callback context in `source` until the native disc is closed.
            let context = (reader as *mut &mut ReadDiscAt<'_>).cast();
            Some(open(disc, context, read_disc_blocks))
        }
    }
}

unsafe extern "C" fn read_disc_blocks(
    context: *mut c_void,
    buffer: *mut c_void,
    lba: c_int,
    blocks: c_int,
) -> c_int {
    let (Ok(lba), Ok(blocks)) = (u64::try_from(lba), usize::try_from(blocks)) else {
        return -1;
    };
    if blocks == 0 {
        return 0;
    }
    let Some(bytes) = blocks.checked_mul(DISC_BLOCK_BYTES) else {
        return -1;
    };
    if context.is_null() || buffer.is_null() || bytes > isize::MAX as usize {
        return -1;
    }

    let read_at = &mut *context.cast::<&mut ReadDiscAt<'_>>();
    let buffer = buffer.cast::<u8>();
    // libbluray can supply uninitialized storage. Initialize it before forming a Rust slice.
    std::ptr::write_bytes(buffer, 0, bytes);
    let buffer = std::slice::from_raw_parts_mut(buffer, bytes);
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        read_at(lba * DISC_BLOCK_BYTES as u64, buffer)
    })) {
        Ok(Ok(read)) if read <= bytes => (read / DISC_BLOCK_BYTES) as c_int,
        _ => -1,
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

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn mpv_symbol(name: &CStr) -> *mut c_void {
    unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) }
}

#[cfg(target_os = "android")]
fn mpv_symbol(name: &CStr) -> *mut c_void {
    // The application already links libmpv, but its symbols may be local to the linker namespace.
    unsafe {
        let module = libc::dlopen(c"libmpv.so".as_ptr(), libc::RTLD_NOLOAD | libc::RTLD_NOW);
        if module.is_null() {
            return std::ptr::null_mut();
        }
        let symbol = libc::dlsym(module, name.as_ptr());
        libc::dlclose(module);
        symbol
    }
}

#[cfg(target_os = "windows")]
fn mpv_symbol(name: &CStr) -> *mut c_void {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleA(name: *const c_char) -> *mut c_void;
        fn GetModuleHandleExA(flags: u32, address: *const c_char, module: *mut *mut c_void) -> i32;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    }
    const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 0x2;
    const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x4;

    let mut module = std::ptr::null_mut();
    unsafe {
        GetModuleHandleExA(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            (super::ffi::mpv_create as *const ()).cast(),
            &mut module,
        );
    }
    // Some import libraries give the application a thunk address instead of the DLL address.
    let runtime_names = [c"libmpv-2.dll", c"mpv-2.dll", c"libmpv.dll", c"mpv.dll"];
    std::iter::once(module)
        .chain(runtime_names.into_iter().map(|name| unsafe { GetModuleHandleA(name.as_ptr()) }))
        .filter(|module| !module.is_null())
        .map(|module| unsafe { GetProcAddress(module, name.as_ptr()) })
        .find(|symbol| !symbol.is_null())
        .unwrap_or(std::ptr::null_mut())
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows", target_os = "android")))]
fn mpv_symbol(_name: &CStr) -> *mut c_void {
    std::ptr::null_mut()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_aware_probe_can_request_the_last_disc_block() {
        const BLOCKS: c_int = 300;
        const SIZE: u64 = BLOCKS as u64 * DISC_BLOCK_BYTES as u64;
        unsafe extern "C" fn probe(size: u64, context: *mut c_void, read: ReadDiscBlocks) -> c_int {
            let mut block = [0u8; DISC_BLOCK_BYTES];
            if size != SIZE || read(context, block.as_mut_ptr().cast(), BLOCKS - 1, 1) != 1 {
                return 0;
            }
            c_int::from(block == [1; DISC_BLOCK_BYTES])
        }

        let mut read_at = |offset, block: &mut [u8]| {
            assert_eq!(offset, SIZE - DISC_BLOCK_BYTES as u64);
            assert_eq!(block.len(), DISC_BLOCK_BYTES);
            block.fill(1);
            Ok(block.len())
        };
        let mut reader: &mut ReadDiscAt<'_> = &mut read_at;
        assert!(probe_bluray_udf(SIZE, &mut reader, probe));
    }
}
