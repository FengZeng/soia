use std::ffi::CStr;

const ANONYMOUS_AUTH_SYMBOL: &CStr = c"soia_smb_has_isolated_anonymous_auth";

pub(super) fn ensure_supported() -> Result<(), String> {
    // Older libraries skip applying a null password, leaving the password loaded by libsmb2.
    let has_password_file = std::env::var_os("NTLM_USER_FILE").is_some_and(|path| !path.is_empty());
    if has_password_file && !runtime_isolates_anonymous_auth() {
        return Err("Update the SMB runtime to use anonymous access with NTLM_USER_FILE configured".into());
    }
    Ok(())
}

#[cfg(unix)]
fn runtime_isolates_anonymous_auth() -> bool {
    unsafe {
        // Check the library handling our browse calls, even if another copy is also loaded.
        let address = super::soia_smb_browse_directory as *const libc::c_void;
        let mut info = std::mem::MaybeUninit::<libc::Dl_info>::uninit();
        if libc::dladdr(address, info.as_mut_ptr()) == 0 {
            return false;
        }
        let path = info.assume_init().dli_fname;
        if path.is_null() {
            return false;
        }

        let module = libc::dlopen(path, libc::RTLD_NOLOAD | libc::RTLD_NOW);
        if module.is_null() {
            return false;
        }
        let found = !libc::dlsym(module, ANONYMOUS_AUTH_SYMBOL.as_ptr()).is_null();
        libc::dlclose(module);
        found
    }
}

#[cfg(windows)]
fn runtime_isolates_anonymous_auth() -> bool {
    use std::ffi::{c_char, c_void};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleExA(flags: u32, name: *const c_char, module: *mut *mut c_void) -> i32;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    }

    const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x4;
    const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 0x2;
    let address = super::soia_smb_browse_directory as *const c_char;
    let flags = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
    let mut module = std::ptr::null_mut();
    unsafe {
        GetModuleHandleExA(flags, address, &mut module) != 0
            && !GetProcAddress(module, ANONYMOUS_AUTH_SYMBOL.as_ptr()).is_null()
    }
}
