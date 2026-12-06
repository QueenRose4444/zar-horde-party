//! Hooks for Settings > MODS (`crate::mods_page`). Function-entry hooks only.
//!
//! - layout `0x1401fb180(ctx)`: vanilla jumps through an unchecked table on the tab byte, so while
//!   the Mods page is open (tab 9) the original runs with tab 1 (AUDIO, which only pushes widgets)
//!   and the page then replaces that content.
//! - menu dispatcher `0x14038f800(action, ctx)`: our actions 0xE0..0xFE (no-ops in vanilla) are
//!   handled here while the settings screen is open; everything else goes to the game.
//! - settings draw `0x1402db5c0(ctx)`: marks "inside the settings draw" for the label hook.
//! - widget labels `0x1402b2670(ctx)`: right after the game drew the widget labels of the settings
//!   screen, the page's free text, in the same text batch (text drawn after the settings draw
//!   returns is not shown: the frame's text is already flushed by then).

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use minhook::MinHook;

use crate::game::{self, rva};
use crate::mods_page::{self, ui};

type FnCtx = unsafe extern "C" fn(*mut c_void);
type FnDispatch = unsafe extern "C" fn(u8, *mut c_void);

static ORIG_LAYOUT: AtomicUsize = AtomicUsize::new(0);
static ORIG_DRAW: AtomicUsize = AtomicUsize::new(0);
static ORIG_DISPATCH: AtomicUsize = AtomicUsize::new(0);
static ORIG_LABELS: AtomicUsize = AtomicUsize::new(0);
static IN_SETTINGS_DRAW: AtomicBool = AtomicBool::new(false);

unsafe extern "C" fn detour_layout(ctx: *mut c_void) {
    let orig: FnCtx = unsafe { std::mem::transmute(ORIG_LAYOUT.load(Ordering::Relaxed)) };
    let open = unsafe { ui::tab() } == ui::MODS_TAB;
    if open {
        unsafe { ui::set_tab(1) };
    }
    unsafe { orig(ctx) };
    if open {
        unsafe { ui::set_tab(ui::MODS_TAB) };
    }
    unsafe { mods_page::after_layout(ctx, open) };
}

unsafe extern "C" fn detour_dispatch(action: u8, ctx: *mut c_void) {
    if (ui::ACT_OPEN_MODS..=ui::ACT_PAGE_LAST).contains(&action) && unsafe { ui::settings_visible() } {
        unsafe { mods_page::on_action(action) };
        return;
    }
    let orig: FnDispatch = unsafe { std::mem::transmute(ORIG_DISPATCH.load(Ordering::Relaxed)) };
    unsafe { orig(action, ctx) };
}

unsafe extern "C" fn detour_draw(ctx: *mut c_void) {
    let orig: FnCtx = unsafe { std::mem::transmute(ORIG_DRAW.load(Ordering::Relaxed)) };
    IN_SETTINGS_DRAW.store(true, Ordering::Relaxed);
    unsafe { orig(ctx) };
    IN_SETTINGS_DRAW.store(false, Ordering::Relaxed);
}

unsafe extern "C" fn detour_labels(ctx: *mut c_void) {
    let orig: FnCtx = unsafe { std::mem::transmute(ORIG_LABELS.load(Ordering::Relaxed)) };
    unsafe { orig(ctx) };
    if IN_SETTINGS_DRAW.load(Ordering::Relaxed) && unsafe { ui::settings_visible() && ui::tab() == ui::MODS_TAB } {
        unsafe { mods_page::after_draw(ctx) };
    }
}

pub unsafe fn install() -> Result<usize, String> {
    for (rva, detour, slot, name) in [
        (rva::FN_SETTINGS_LAYOUT, detour_layout as *mut c_void, &ORIG_LAYOUT, "settings_layout"),
        (rva::FN_MENU_DISPATCH, detour_dispatch as *mut c_void, &ORIG_DISPATCH, "menu_dispatch"),
        (rva::FN_SETTINGS_DRAW, detour_draw as *mut c_void, &ORIG_DRAW, "settings_draw"),
        (rva::FN_WIDGET_LABELS, detour_labels as *mut c_void, &ORIG_LABELS, "widget_labels"),
    ] {
        let target = unsafe { game::ptr_at::<c_void>(rva) };
        let orig = unsafe { MinHook::create_hook(target, detour).map_err(|e| format!("{name} hook: {e:?}"))? };
        slot.store(orig as usize, Ordering::SeqCst);
    }
    Ok(4)
}
