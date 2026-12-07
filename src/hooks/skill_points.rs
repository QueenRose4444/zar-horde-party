//! Skill points in co-op (T-129, D-38): `[economy] sp_coop_bonus_percent`.
//!
//! The game works out each player's SP total in `FN_SP_TOTAL` (`sub_14016ac00`). At its end
//! (`rva::SP_SPLIT`, 36 bytes) vanilla 2P co-op halves the solo total T: the host gets ceil(T/2)
//! and the guest floor(T/2). The mod never wrote `COOP_SIDE`, so at 3+ players every guest got
//! floor(T/2) too. Nothing about SP is sent or saved: every machine works its own total out, and a
//! player's loadout (what the SP bought) is what crosses the wire.
//!
//! The patch: a 14-byte absolute jump at `SP_SPLIT` to `sp_split_stub`, after checking all 36
//! original bytes (`SP_SPLIT_BYTES`); a mismatch leaves the game alone and logs it. The stub keeps
//! vanilla's `COOP_PHASE == 2` check, puts `sp_split_hook(T)` in RAX and jumps to `SP_SPLIT_END`
//! (the epilogue). The infinite-mode path (99999) returns before the split and is not touched. The
//! remaining 22 original bytes stay as they are (never reached once the jump is in).

use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::game::{self, rva};
use crate::mod_log;

/// The original 36 bytes at `rva::SP_SPLIT` (v0.45.1-5-ge8c1348dd):
/// ```text
/// 14016acbc  80 3D 35 91 5C 00 02   cmp  byte [COOP_PHASE], 2
/// 14016acc3  75 1B                  jnz  SP_SPLIT_END
/// 14016acc5  80 3D 2D 91 5C 00 01   cmp  byte [COOP_SIDE], 1   ; CF = 1 only for the host (0)
/// 14016accc  48 83 D0 00            adc  rax, 0
/// 14016acd0  48 89 C1               mov  rcx, rax
/// 14016acd3  48 C1 E9 3F            shr  rcx, 63
/// 14016acd7  48 01 C1               add  rcx, rax
/// 14016acda  48 D1 F9               sar  rcx, 1
/// 14016acdd  48 89 C8               mov  rax, rcx
/// ```
pub const SP_SPLIT_BYTES: [u8; 36] = [
    0x80, 0x3D, 0x35, 0x91, 0x5C, 0x00, 0x02, //
    0x75, 0x1B, //
    0x80, 0x3D, 0x2D, 0x91, 0x5C, 0x00, 0x01, //
    0x48, 0x83, 0xD0, 0x00, //
    0x48, 0x89, 0xC1, //
    0x48, 0xC1, 0xE9, 0x3F, //
    0x48, 0x01, 0xC1, //
    0x48, 0xD1, 0xF9, //
    0x48, 0x89, 0xC8,
];

/// Vanilla's half of the solo total T, exactly as the patched bytes work it out: `+1` when
/// `COOP_SIDE` is 0 (the host: `cmp side,1` sets the carry only for 0), then a signed divide by
/// two rounding toward zero. For T >= 0: host ceil(T/2), anyone else floor(T/2).
pub fn vanilla_half(t: i64, side: u8) -> i64 {
    t.wrapping_add(i64::from(side == 0)) / 2
}

/// Each player's SP total with the co-op bonus `b` (percent, 0..=100; more is read as 100):
/// `max(vanilla_half(T, side), round_half_up(T * 0.5 * (1 + b / 100)))`. `b = 0` is exactly
/// vanilla (ceil for the host, floor for guests), and no player ever gets less than vanilla.
pub fn sp_share(t: i64, side: u8, b: u8) -> i64 {
    let vanilla = vanilla_half(t, side);
    if b == 0 || t <= 0 {
        return vanilla;
    }
    // round_half_up(T * (100 + b) / 200), in i128 so no T can overflow.
    let n = i128::from(t) * i128::from(100 + u16::from(b.min(100)));
    let share = ((n + 100) / 200).min(i128::from(i64::MAX)) as i64;
    vanilla.max(share)
}

/// `rva::SP_SPLIT`'s bytes as found; true when they are vanilla's.
pub fn is_original(found: &[u8]) -> bool {
    found == SP_SPLIT_BYTES
}

/// Absolute addresses the stub reads (set by `install`).
static PHASE_ADDR: AtomicUsize = AtomicUsize::new(0);
static RESUME_ADDR: AtomicUsize = AtomicUsize::new(0);
/// The session's `sp_coop_bonus_percent`, kept from the last time the state could be read without
/// waiting (`state::try_lock`): the hook runs inside game code the mod itself may call with the
/// state held.
static LAST_BONUS: AtomicU8 = AtomicU8::new(0);
/// `(T, side, bonus, result)` last written to the log, so a change is logged once.
static LAST_LOGGED: Mutex<Option<(i64, u8, u8, i64)>> = Mutex::new(None);

/// The bonus in force now: 0 in a vanilla session (a plain 2P game with an unmodded host or guest).
fn bonus_now() -> u8 {
    if crate::state::vanilla_session() {
        return 0;
    }
    if let Some(st) = crate::state::try_lock() {
        LAST_BONUS.store(st.session_config.sp_coop_bonus_percent.min(100), Ordering::Relaxed);
    }
    LAST_BONUS.load(Ordering::Relaxed)
}

/// Called by the stub in co-op (`COOP_PHASE == 2`) with the solo total T; returns this player's.
extern "C" fn sp_split_hook(t: i64) -> i64 {
    let side = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) };
    let b = bonus_now();
    let out = sp_share(t, side, b);
    if let Ok(mut last) = LAST_LOGGED.try_lock() {
        let now = (t, side, b, out);
        if *last != Some(now) {
            *last = Some(now);
            mod_log!(
                "Skill points: solo total {t} -> {out} for this player (side {side}, sp_coop_bonus {b}%, vanilla {}).",
                vanilla_half(t, side)
            );
        }
    }
    out
}

/// Entered by the jump at `SP_SPLIT` with RAX = T and RSP 16-aligned (6 pushes and `sub rsp,0x28`
/// in the prologue). RCX, RDX and R8..R11 are free: only the epilogue follows. Not in co-op, RAX
/// stays T (vanilla's `jnz` past the split).
#[unsafe(naked)]
unsafe extern "C" fn sp_split_stub() {
    core::arch::naked_asm!(
        "mov rcx, qword ptr [rip + {phase}]",
        "cmp byte ptr [rcx], 2",
        "jne 2f",
        "mov rcx, rax",
        "sub rsp, 0x20",
        "call {hook}",
        "add rsp, 0x20",
        "2:",
        "jmp qword ptr [rip + {resume}]",
        phase = sym PHASE_ADDR,
        resume = sym RESUME_ADDR,
        hook = sym sp_split_hook,
    );
}

/// Route the SP split through `sp_split_stub`. Ok(false) when the bytes are not vanilla's (another
/// build, or patched already): nothing is written and players keep vanilla's SP split.
pub unsafe fn install() -> Result<bool, String> {
    let at = game::base() + rva::SP_SPLIT;
    let found = unsafe { std::slice::from_raw_parts(at as *const u8, SP_SPLIT_BYTES.len()) };
    if !is_original(found) {
        mod_log!(
            "WARN: skill-point split at RVA 0x{:x} is not the expected bytes (found {}); not patched, SP stay vanilla (half each).",
            rva::SP_SPLIT,
            found.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ")
        );
        return Ok(false);
    }
    if let Some(st) = crate::state::try_lock() {
        LAST_BONUS.store(st.session_config.sp_coop_bonus_percent.min(100), Ordering::Relaxed);
    }
    PHASE_ADDR.store(game::base() + rva::COOP_PHASE, Ordering::SeqCst);
    RESUME_ADDR.store(game::base() + rva::SP_SPLIT_END, Ordering::SeqCst);
    let jump = crate::early_init::jump_bytes(sp_split_stub as *const () as usize);
    if !unsafe { crate::early_init::write_code(at, &jump) } {
        return Err(format!("could not write the jump at RVA 0x{:x}", rva::SP_SPLIT));
    }
    mod_log!(
        "Skill-point split patched at RVA 0x{:x} (sp_coop_bonus_percent {}%).",
        rva::SP_SPLIT,
        LAST_BONUS.load(Ordering::Relaxed)
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TS: [i64; 6] = [0, 1, 2, 7, 10, 99];

    /// `(T, host, guest)` per bonus, worked out by hand from the formula.
    const B0: [(i64, i64, i64); 6] = [(0, 0, 0), (1, 1, 0), (2, 1, 1), (7, 4, 3), (10, 5, 5), (99, 50, 49)];
    const B25: [(i64, i64, i64); 6] = [(0, 0, 0), (1, 1, 1), (2, 1, 1), (7, 4, 4), (10, 6, 6), (99, 62, 62)];
    const B50: [(i64, i64, i64); 6] = [(0, 0, 0), (1, 1, 1), (2, 2, 2), (7, 5, 5), (10, 8, 8), (99, 74, 74)];
    const B100: [(i64, i64, i64); 6] = [(0, 0, 0), (1, 1, 1), (2, 2, 2), (7, 7, 7), (10, 10, 10), (99, 99, 99)];

    #[test]
    fn bonus_zero_is_vanilla_ceil_and_floor() {
        for (i, &(t, host, guest)) in B0.iter().enumerate() {
            assert_eq!(t, TS[i]);
            assert_eq!(sp_share(t, 0, 0), host, "host T={t}");
            assert_eq!(sp_share(t, 1, 0), guest, "guest T={t}");
            // ceil / floor, side for side.
            assert_eq!(host, (t + 1) / 2);
            assert_eq!(guest, t / 2);
            assert_eq!(vanilla_half(t, 0), host);
            assert_eq!(vanilla_half(t, 1), guest);
        }
    }

    #[test]
    fn bonus_25_50_100() {
        for (b, table) in [(25u8, B25), (50, B50), (100, B100)] {
            for &(t, host, guest) in &table {
                assert_eq!(sp_share(t, 0, b), host, "host T={t} b={b}");
                assert_eq!(sp_share(t, 1, b), guest, "guest T={t} b={b}");
            }
        }
        // The research doc's examples at 50%: T=2 -> 2 each, T=7 -> 5, T=10 -> 8.
        assert_eq!((sp_share(2, 1, 50), sp_share(7, 1, 50), sp_share(10, 1, 50)), (2, 5, 8));
        // Above 100 reads as 100.
        assert_eq!(sp_share(99, 1, 200), 99);
    }

    #[test]
    fn never_below_vanilla_and_rises_with_the_bonus() {
        for t in 0..600i64 {
            for side in [0u8, 1, 2] {
                let mut prev = sp_share(t, side, 0);
                assert_eq!(prev, vanilla_half(t, side));
                for b in 1..=100u8 {
                    let s = sp_share(t, side, b);
                    assert!(s >= vanilla_half(t, side), "T={t} side={side} b={b}");
                    assert!(s >= prev, "T={t} side={side} b={b}");
                    assert!(s <= t.max(vanilla_half(t, side)), "T={t} side={side} b={b}");
                    prev = s;
                }
            }
        }
    }

    #[test]
    fn vanilla_half_matches_the_patched_instructions() {
        // adc rax,(side==0); rcx = rax + (rax >>> 63); rax = rcx >> 1 (arithmetic).
        let asm = |t: i64, side: u8| {
            let rax = t.wrapping_add(i64::from(side < 1));
            let rcx = rax.wrapping_add(((rax as u64) >> 63) as i64);
            rcx >> 1
        };
        for t in (-50..50).chain([i64::MAX - 1, i64::MIN + 1, 99_999]) {
            for side in [0u8, 1, 2, 255] {
                assert_eq!(vanilla_half(t, side), asm(t, side), "T={t} side={side}");
            }
        }
        // Odd inputs stay vanilla and never overflow.
        assert_eq!(sp_share(-7, 0, 50), vanilla_half(-7, 0));
        assert_eq!(sp_share(i64::MAX - 1, 1, 100), i64::MAX - 1);
    }

    #[test]
    fn aob_is_the_vanilla_split_and_matches_game_rs() {
        assert_eq!(SP_SPLIT_BYTES.len(), rva::SP_SPLIT_END - rva::SP_SPLIT);
        assert_eq!(rva::SP_SPLIT, rva::FN_SP_TOTAL + 0xbc);
        assert_eq!(rva::SP_SPLIT_END, rva::FN_SP_TOTAL + 0xe0);
        let hex: String = SP_SPLIT_BYTES.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "803d35915c0002751b803d2d915c00014883d0004889c148c1e93f4801c148d1f94889c8");
        // The two compares read COOP_PHASE and COOP_SIDE (rip-relative from the next instruction).
        let disp = |at: usize| i32::from_le_bytes(SP_SPLIT_BYTES[at..at + 4].try_into().unwrap()) as isize;
        assert_eq!((rva::SP_SPLIT + 7).wrapping_add_signed(disp(2)), rva::COOP_PHASE);
        assert_eq!((rva::SP_SPLIT + 16).wrapping_add_signed(disp(11)), rva::COOP_SIDE);
        assert_eq!((SP_SPLIT_BYTES[6], SP_SPLIT_BYTES[15]), (2, 1));
        // The jnz skips to SP_SPLIT_END.
        assert_eq!(SP_SPLIT_BYTES[7], 0x75);
        assert_eq!(rva::SP_SPLIT + 9 + SP_SPLIT_BYTES[8] as usize, rva::SP_SPLIT_END);
        // The check: vanilla's bytes only.
        assert!(is_original(&SP_SPLIT_BYTES));
        let mut off = SP_SPLIT_BYTES;
        off[35] ^= 1;
        assert!(!is_original(&off));
        assert!(!is_original(&SP_SPLIT_BYTES[..35]));
        // Already patched (our jump in front) is not vanilla either, so a second install refuses.
        let jump = crate::early_init::jump_bytes(0x7ff6_1234_5678);
        let mut patched = SP_SPLIT_BYTES;
        patched[..jump.len()].copy_from_slice(&jump);
        assert!(jump.len() <= SP_SPLIT_BYTES.len());
        assert!(!is_original(&patched));
    }
}
