//! Start the mod before the game's own code runs (review finding 2: `.asi` plugins started late).
//!
//! `winhttp.dll` is a static import of the game, so Windows runs our `DllMain` while it loads the
//! process, under the loader lock, before the game's entry point. Nothing that loads a library may
//! run there (hooks, `mods/*.dll`, `scripts/*.asi`), and a thread created there cannot start until
//! the lock is released, so it starts in a race with the game's main thread.
//!
//! So `DllMain` only patches the exe's entry point (a 14-byte `jmp [rip]`, written with
//! `VirtualProtect`, no library loads) when the load is static (`lpvReserved` non-null). The first
//! thing the main thread then runs, outside the loader lock, is `entry_detour`: it puts the entry
//! point's bytes back, runs the mod's start (hooks, then the shared loader, which calls each
//! `.asi`'s `InitializeASI` the way Ultimate ASI Loader does) and calls the real entry point.
//! A dynamic load (someone `LoadLibrary`s us later), or a patch that fails, falls back to the
//! thread. `[advanced] early_start = false` makes the entry detour start that thread instead.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{VirtualProtect, PAGE_EXECUTE_READWRITE};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn FlushInstructionCache(process: *mut c_void, base: *const c_void, size: usize) -> i32;
}

const PATCH_LEN: usize = 14;

static ENTRY: AtomicUsize = AtomicUsize::new(0);
/// The entry point's first `PATCH_LEN` bytes (two words: no lock is taken inside `DllMain`).
static SAVED: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

fn save(bytes: &[u8; PATCH_LEN]) {
    let mut w = [0u8; 16];
    w[..PATCH_LEN].copy_from_slice(bytes);
    SAVED[0].store(u64::from_le_bytes(w[..8].try_into().unwrap()), Ordering::SeqCst);
    SAVED[1].store(u64::from_le_bytes(w[8..].try_into().unwrap()), Ordering::SeqCst);
}

fn saved() -> [u8; PATCH_LEN] {
    let mut w = [0u8; 16];
    w[..8].copy_from_slice(&SAVED[0].load(Ordering::SeqCst).to_le_bytes());
    w[8..].copy_from_slice(&SAVED[1].load(Ordering::SeqCst).to_le_bytes());
    let mut out = [0u8; PATCH_LEN];
    out.copy_from_slice(&w[..PATCH_LEN]);
    out
}
/// What the entry detour runs on the main thread before the game starts.
static START: AtomicUsize = AtomicUsize::new(0);

/// `jmp qword ptr [rip+0]` followed by the absolute target.
pub fn jump_bytes(target: usize) -> [u8; PATCH_LEN] {
    let mut b = [0u8; PATCH_LEN];
    b[..6].copy_from_slice(&[0xFF, 0x25, 0, 0, 0, 0]);
    b[6..].copy_from_slice(&(target as u64).to_le_bytes());
    b
}

/// The entry point RVA from a PE image's headers (None when they do not look like a PE32+).
pub fn entry_rva(image: &[u8]) -> Option<u32> {
    let rd32 = |o: usize| image.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    if image.get(0..2)? != b"MZ" {
        return None;
    }
    let nt = rd32(0x3c)? as usize;
    if image.get(nt..nt + 4)? != b"PE\0\0" {
        return None;
    }
    // Optional header at nt + 24: magic 0x20b (PE32+), AddressOfEntryPoint at +16.
    let opt = nt + 24;
    let magic = image.get(opt..opt + 2)?;
    if magic != [0x0b, 0x02] {
        return None;
    }
    rd32(opt + 16).filter(|&r| r != 0)
}

/// Write `bytes` over code at `at` (made writable for the write, then flushed). Also used by the
/// skill-point split patch (`hooks::skill_points`).
pub(crate) unsafe fn write_code(at: usize, bytes: &[u8]) -> bool {
    let mut old = 0u32;
    if unsafe { VirtualProtect(at as *const c_void, bytes.len(), PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
        return false;
    }
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) };
    let mut ignored = 0u32;
    unsafe {
        VirtualProtect(at as *const c_void, bytes.len(), old, &mut ignored);
        FlushInstructionCache(GetCurrentProcess(), at as *const c_void, bytes.len());
    }
    true
}

/// From `DllMain`: route the exe's entry point through `entry_detour`, which runs `start` first.
/// False when it could not (the caller then starts its thread as before). Loader-lock safe: only
/// reads our own image's headers and calls `VirtualProtect` / `FlushInstructionCache`.
pub unsafe fn hook_entry_point(start: unsafe fn()) -> bool {
    let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
    if base == 0 {
        return false;
    }
    // The headers are mapped at the image base; 4 KB covers them.
    let head = unsafe { std::slice::from_raw_parts(base as *const u8, 0x1000) };
    let Some(rva) = entry_rva(head) else { return false };
    let entry = base + rva as usize;
    let mut orig = [0u8; PATCH_LEN];
    unsafe { std::ptr::copy_nonoverlapping(entry as *const u8, orig.as_mut_ptr(), PATCH_LEN) };
    save(&orig);
    START.store(start as usize, Ordering::SeqCst);
    ENTRY.store(entry, Ordering::SeqCst);
    if !unsafe { write_code(entry, &jump_bytes(entry_detour as *const () as usize)) } {
        ENTRY.store(0, Ordering::SeqCst);
        return false;
    }
    true
}

/// The game's main thread, at its entry point: restore it, start the mod, run the game.
unsafe extern "system" fn entry_detour(param: *mut c_void) -> u32 {
    let entry = ENTRY.load(Ordering::SeqCst);
    if !unsafe { write_code(entry, &saved()) } {
        // Can't put the game's bytes back: nothing sane to jump to.
        std::process::abort();
    }
    let start: unsafe fn() = unsafe { std::mem::transmute(START.load(Ordering::SeqCst)) };
    unsafe { start() };
    let real: unsafe extern "system" fn(*mut c_void) -> u32 = unsafe { std::mem::transmute(entry) };
    unsafe { real(param) }
}

/// The entry point's address while it is routed through `entry_detour` (0 otherwise), for the log.
pub fn hooked_entry() -> usize {
    ENTRY.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_bytes_round_trip() {
        let b: [u8; PATCH_LEN] = std::array::from_fn(|i| (i as u8) * 17 + 3);
        save(&b);
        assert_eq!(saved(), b);
    }

    #[test]
    fn jump_is_an_absolute_rip_jump() {
        let b = jump_bytes(0x1122_3344_5566_7788);
        assert_eq!(&b[..6], &[0xFF, 0x25, 0, 0, 0, 0]);
        assert_eq!(u64::from_le_bytes(b[6..].try_into().unwrap()), 0x1122_3344_5566_7788);
    }

    #[test]
    fn reads_the_entry_point_of_a_real_exe() {
        // This test binary's own image: a PE32+ with an entry point inside it.
        let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
        let head = unsafe { std::slice::from_raw_parts(base as *const u8, 0x1000) };
        let rva = entry_rva(head).expect("entry rva");
        assert!(rva > 0x1000);
        assert_eq!(entry_rva(b"not a pe"), None);
        let mut fake = head.to_vec();
        fake[0] = b'X';
        assert_eq!(entry_rva(&fake), None);
    }
}
