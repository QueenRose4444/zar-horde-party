use std::sync::atomic::{AtomicBool, Ordering};
use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

include!(concat!(env!("OUT_DIR"), "/winhttp_stubs.rs"));

#[unsafe(no_mangle)]
pub static mut REAL_WINHTTP_FNS: [usize; WINHTTP_EXPORT_COUNT] = [0; WINHTTP_EXPORT_COUNT];

static LOADED: AtomicBool = AtomicBool::new(false);

/// Load the genuine `C:\Windows\System32\winhttp.dll` and populate all 92 jump-table slots.
/// Safe to call from `DllMain` (`DLL_PROCESS_ATTACH`): uses only `GetSystemDirectoryW`,
/// `LoadLibraryW` (for a Known/System DLL), and `GetProcAddress`.
pub unsafe fn load_real_winhttp() -> bool {
    if LOADED.swap(true, Ordering::SeqCst) {
        return true;
    }

    let mut buf = [0u16; 512];
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), 480) } as usize;
    if len == 0 || len >= 480 {
        return false;
    }

    let suffix: Vec<u16> = "\\winhttp.dll\0".encode_utf16().collect();
    for (i, ch) in suffix.iter().enumerate() {
        buf[len + i] = *ch;
    }

    let hmod: HMODULE = unsafe { LoadLibraryW(buf.as_ptr()) };
    if hmod.is_null() {
        return false;
    }

    for (idx, name) in WINHTTP_EXPORT_NAMES.iter().enumerate() {
        let addr = unsafe { GetProcAddress(hmod, name.as_ptr()) };
        if let Some(f) = addr {
            unsafe {
                REAL_WINHTTP_FNS[idx] = f as usize;
            }
        }
    }
    true
}
