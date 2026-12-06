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

use crate::game::rva;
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
    // D-24 / B3: if an away-zone confirm dialog is armed on the host and this dispatch handles YES
    // synchronously (dropping ZONES_LEN and raising LOCAL_MONEY), capture the exact refund now.
    let armed = !crate::state::vanilla_session()
        && unsafe { *crate::game::ptr_at::<u8>(rva::COOP_PHASE) == 2 && *crate::game::ptr_at::<u8>(rva::COOP_SIDE) == 0 }
        && crate::state::lock().pending_zone_confirm.is_some();
    let (zones_before, money_before) = if armed {
        unsafe {
            (
                *crate::game::ptr_at::<i64>(rva::ZONES_LEN),
                *crate::game::ptr_at::<f32>(rva::LOCAL_MONEY),
            )
        }
    } else {
        (0, 0.0)
    };
    let orig: FnDispatch = unsafe { std::mem::transmute(ORIG_DISPATCH.load(Ordering::Relaxed)) };
    unsafe { orig(action, ctx) };
    if armed {
        let zones_after = unsafe { *crate::game::ptr_at::<i64>(rva::ZONES_LEN) };
        let money_after = unsafe { *crate::game::ptr_at::<f32>(rva::LOCAL_MONEY) };
        let delta = (money_after - money_before).max(0.0);
        if zones_after < zones_before && delta > 0.5 {
            let cur_stage = unsafe { *crate::game::ptr_at::<i64>(rva::CAMPAIGN_STAGE) };
            let mut st = crate::state::lock();
            if let Some(c) = st.pending_zone_confirm.take()
                && c.stage == cur_stage
            {
                let part = (f64::from(delta) * c.parked_fraction.clamp(0.0, 1.0)) as f32;
                if part > 0.5 {
                    crate::plan::record_parked_refund(&mut st.parked_refund_pending, cur_stage, part);
                }
            }
        }
    }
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

/// All four or none (`hooks::create_group`).
pub unsafe fn install() -> Result<usize, String> {
    unsafe {
        crate::hooks::create_group(&[
            (rva::FN_SETTINGS_LAYOUT, detour_layout as *mut c_void, &ORIG_LAYOUT, "settings_layout"),
            (rva::FN_MENU_DISPATCH, detour_dispatch as *mut c_void, &ORIG_DISPATCH, "menu_dispatch"),
            (rva::FN_SETTINGS_DRAW, detour_draw as *mut c_void, &ORIG_DRAW, "settings_draw"),
            (rva::FN_WIDGET_LABELS, detour_labels as *mut c_void, &ORIG_LABELS, "widget_labels"),
        ])
    }
}
