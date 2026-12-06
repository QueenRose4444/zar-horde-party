//! The game's settings widgets and text calls, as the Mods page uses them.
//!
//! The settings screen is a list of 0x60-byte widgets rebuilt every frame by the layout function;
//! the game's own passes draw and hit-test every entry, so a widget appended here looks and clicks
//! like a stock one (research/mod-platform.md §A.1-A.2). Free text goes through the same calls
//! vanilla's settings draw uses for its per-tab text.

use std::ffi::c_void;

use crate::game::{self, rva, OdinDynArray, OdinSlice, TYPEID_STRING};

/// One settings widget. Offsets seen in the layout writes at 0x1401fb465..0x1401fb4c3 and the
/// hit test at 0x14031f860..0x14031f8b5.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Widget {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    /// 0 button, 1 toggle, 2 slider, 3 option pill.
    pub kind: u8,
    /// Sent to the menu dispatcher on click.
    pub action: u8,
    pub _pad12: [u8; 6],
    pub label: OdinSlice<u8>,
    /// Toggle ON / option selected.
    pub on: u8,
    pub _pad29: [u8; 3],
    /// Slider value.
    pub value: f32,
    pub rgba: [f32; 4],
    pub _pad40: [u8; 4],
    pub hint: u8,
    /// Greyed and skipped by the hit test.
    pub disabled: u8,
    pub _pad46: [u8; 2],
    pub tooltip: OdinSlice<u8>,
    pub _tail: [u8; 8],
}

const _: () = assert!(std::mem::size_of::<Widget>() == 0x60);
const _: () = assert!(std::mem::offset_of!(Widget, label) == 0x18);
const _: () = assert!(std::mem::offset_of!(Widget, on) == 0x28);
const _: () = assert!(std::mem::offset_of!(Widget, value) == 0x2c);
const _: () = assert!(std::mem::offset_of!(Widget, rgba) == 0x30);
const _: () = assert!(std::mem::offset_of!(Widget, disabled) == 0x45);
const _: () = assert!(std::mem::offset_of!(Widget, tooltip) == 0x48);

pub const KIND_BUTTON: u8 = 0;
pub const KIND_TOGGLE: u8 = 1;

/// Vanilla actions: BACK, and the tab rows `'j'..='r'` (GAMEPLAY .. ADMIN).
pub const ACT_BACK: u8 = 0x44;
pub const ACT_TAB_FIRST: u8 = 0x6a;
pub const ACT_TAB_AUDIO: u8 = 0x6b;
pub const ACT_TAB_GAME_FILES: u8 = 0x71;
pub const ACT_TAB_ADMIN: u8 = 0x72;

/// The tab number the Mods page uses. Vanilla's layout switch has no bounds check, so the layout
/// hook hides it (tab 1 while the original runs); the draw switch treats 9 as "no extras".
pub const MODS_TAB: u8 = 9;
/// Our actions (0x82..0xFF are no-ops in vanilla's dispatcher; Armed Citizens uses 0xC8..0xD0).
pub const ACT_OPEN_MODS: u8 = 0xE0;
pub const ACT_PAGE_FIRST: u8 = 0xE1;
pub const ACT_PAGE_LAST: u8 = 0xFE;

/// Tab row colours (vanilla builds them from 0x14066e730/740/750).
pub const RGBA_TAB: [f32; 4] = [0.30, 0.32, 0.38, 1.0];
pub const RGBA_TAB_SELECTED: [f32; 4] = [0.86, 0.70, 0.30, 1.0];
/// The green of vanilla's CHANGE and `<` `>` buttons (0x14066d680).
pub const RGBA_GREEN: [f32; 4] = [0.30, 0.55, 0.45, 1.0];

pub fn blank() -> Widget {
    // SAFETY: plain data; all-zero is a valid (empty) widget, as vanilla writes them.
    unsafe { std::mem::zeroed() }
}

pub fn label_of(s: &'static str) -> OdinSlice<u8> {
    OdinSlice { data: s.as_ptr() as *mut u8, len: s.len() as isize }
}

/// A label pointing at a string the caller keeps alive and unchanged while it is listed.
pub fn label_borrowed(s: &str) -> OdinSlice<u8> {
    OdinSlice { data: s.as_ptr() as *mut u8, len: s.len() as isize }
}

pub unsafe fn widgets() -> &'static mut OdinDynArray<Widget> {
    unsafe { &mut *game::ptr_at::<OdinDynArray<Widget>>(rva::SETTINGS_WIDGETS) }
}

pub unsafe fn tab() -> u8 {
    unsafe { *game::ptr_at::<u8>(rva::SETTINGS_TAB) }
}

pub unsafe fn set_tab(t: u8) {
    unsafe { *game::ptr_at::<u8>(rva::SETTINGS_TAB) = t };
}

pub unsafe fn settings_visible() -> bool {
    unsafe { *game::ptr_at::<u8>(rva::SETTINGS_VISIBLE) != 0 }
}

/// Make room for `needed` widgets with the game's own reserve (same allocator, same call the
/// layout makes). False if the list still has no room.
pub unsafe fn reserve(needed: usize, ctx: *mut c_void) -> bool {
    let list = unsafe { widgets() };
    if list.cap >= needed as isize {
        return true;
    }
    type FnReserve = unsafe extern "C" fn(*mut c_void, isize, isize, isize, *const c_void, *mut c_void);
    let f: FnReserve = unsafe { std::mem::transmute(game::base() + rva::FN_DYN_RESERVE) };
    let new_cap = (list.cap * 2).max(needed as isize).max(8);
    unsafe {
        f(
            game::ptr_at::<c_void>(rva::SETTINGS_WIDGETS),
            0x60,
            8,
            new_cap,
            game::ptr_at::<c_void>(rva::SETTINGS_LAYOUT_LOC),
            ctx,
        )
    };
    let list = unsafe { widgets() };
    list.cap >= needed as isize && !list.data.is_null()
}

/// Vanilla's UI scale for a `w` x `h` framebuffer, monitor DPI scale `dpi` and UI scale setting
/// `setting` (the settings draw 0x1402db636..0x1402db780, the same in every screen): the fit
/// `min(w / 1280, h / 800)` kept between `min(1, a)` and `a` (`a = max(1, dpi) * max(0.25,
/// setting)`), floored to 1/16 and at least 0.5. 1080p at 96 DPI: 1.0; 1080p on a 150% monitor:
/// 1.3125 (21/16).
pub fn ui_scale(w: f32, h: f32, dpi: f32, setting: f32) -> f32 {
    let a = dpi.max(1.0) * setting.max(0.25);
    let fit = (w / 1280.0).min(h / 800.0);
    let s = fit.max(a.min(1.0)).min(a);
    ((s * 16.0).trunc() / 16.0).max(0.5)
}

/// The screen in UI pixels (what widget rectangles, text positions and `text_width` use):
/// `(width, height)`. None when the game's values do not look right yet.
pub unsafe fn ui_size() -> Option<(f32, f32)> {
    let (w, h, dpi, setting) = unsafe {
        (
            *game::ptr_at::<i32>(rva::SCREEN_W),
            *game::ptr_at::<i32>(rva::SCREEN_H),
            *game::ptr_at::<f32>(rva::DPI_SCALE),
            *game::ptr_at::<f32>(rva::UI_SCALE_SETTING),
        )
    };
    if !(1..=32768).contains(&w) || !(1..=32768).contains(&h) || !dpi.is_finite() || !setting.is_finite() {
        return None;
    }
    let s = ui_scale(w as f32, h as f32, dpi, setting);
    Some((w as f32 / s, h as f32 / s))
}

/// Odin `any`: `{data: rawptr, id: typeid}`.
#[repr(C)]
struct OdinAny {
    data: *const c_void,
    id: u64,
}

/// Width of `s` in pixels in the current UI font (the measure vanilla uses for its tab column).
pub unsafe fn text_width(ctx: *mut c_void, s: &str) -> f32 {
    type FnFont = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
    type FnWidth = unsafe extern "C" fn(*mut c_void, *const OdinSlice<u8>) -> f32;
    let font: FnFont = unsafe { std::mem::transmute(game::base() + rva::FN_UI_FONT) };
    let width: FnWidth = unsafe { std::mem::transmute(game::base() + rva::FN_TEXT_WIDTH) };
    let text = label_borrowed(s);
    let w = unsafe { width(font(ctx), &text) } * 16.0;
    if w.is_finite() && w > 0.0 && w < 4000.0 {
        w
    } else {
        s.chars().count() as f32 * 15.5
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Align {
    Left,
    Center,
}

#[derive(Clone, Debug)]
pub struct Text {
    pub x: f32,
    pub y: f32,
    pub text: String,
    pub rgb: (u8, u8, u8),
    pub align: Align,
}

/// Vanilla's widget label colour (0x1402b2750).
pub const WHITE: (u8, u8, u8) = (0xde, 0xe0, 0xe6);
pub const YELLOW: (u8, u8, u8) = (0xff, 0xd2, 0x78);
pub const GREY: (u8, u8, u8) = (0x96, 0x96, 0x9c);
pub const GREEN: (u8, u8, u8) = (0x78, 0xe6, 0x8c);
pub const RED: (u8, u8, u8) = (0xff, 0x78, 0x78);

/// Draw texts (pixel positions, top-left or top-centre) the way vanilla's settings draw does:
/// colour, position in 16-pixel units (plus the two mirrors it writes), `draw_text("%s", s)`.
/// The text position and colour are put back afterwards.
pub unsafe fn draw_texts(ctx: *mut c_void, texts: &[Text]) {
    type FnColor = unsafe extern "C" fn(u8, u8, u8);
    type FnPos = unsafe extern "C" fn(f32, f32);
    type FnDraw = unsafe extern "C" fn(*const OdinSlice<u8>, *const OdinSlice<OdinAny>, *mut c_void);
    let base = game::base();
    let set_color: FnColor = unsafe { std::mem::transmute(base + rva::FN_SET_TEXT_COLOR) };
    let set_pos: FnPos = unsafe { std::mem::transmute(base + rva::FN_SET_TEXT_POS) };
    let draw: FnDraw = unsafe { std::mem::transmute(base + rva::FN_DRAW_TEXT) };
    let pos = unsafe { game::ptr_at::<[f32; 2]>(rva::TEXT_POS) };
    let color = unsafe { game::ptr_at::<u32>(rva::TEXT_COLOR) };
    let (old_pos, old_color) = unsafe { (*pos, *color) };
    let fmt = unsafe { game::ptr_at::<OdinSlice<u8>>(rva::TEXT_FORMAT_S) };
    for t in texts {
        if t.text.is_empty() {
            continue;
        }
        let x = match t.align {
            Align::Left => t.x,
            Align::Center => t.x - unsafe { text_width(ctx, &t.text) } / 2.0,
        };
        let (r, g, b) = t.rgb;
        let (tx, ty) = (x / 16.0, t.y / 16.0);
        unsafe {
            set_color(r, g, b);
            *color = 0xff00_0000 | (u32::from(b) << 16) | (u32::from(g) << 8) | u32::from(r);
            set_pos(tx, ty);
            *pos = [tx, ty];
        }
        let s = label_borrowed(&t.text);
        let any = OdinAny { data: (&raw const s).cast(), id: TYPEID_STRING };
        let args = OdinSlice { data: (&raw const any).cast_mut(), len: 1 };
        unsafe { draw(fmt, &args, ctx) };
    }
    let (r, g, b) = ((old_color & 0xff) as u8, ((old_color >> 8) & 0xff) as u8, ((old_color >> 16) & 0xff) as u8);
    unsafe {
        set_color(r, g, b);
        *color = old_color;
        set_pos(old_pos[0], old_pos[1]);
        *pos = old_pos;
    }
}

#[cfg(test)]
mod tests {
    use super::ui_scale;

    #[test]
    fn ui_scale_matches_the_game() {
        // Measured 2026-12-06 (the game's own globals and the shots in
        // docs/screenshots/display-compare): 1080p at 96 DPI draws 1:1, 1080p on the 150% 4K
        // 21/16 (1462.9 x 822.9 UI pixels).
        assert_eq!(ui_scale(1920.0, 1080.0, 1.0, 1.0), 1.0);
        assert_eq!(ui_scale(1920.0, 1080.0, 1.5, 1.0), 1.3125);
        // A full 4K screen at 150%: the DPI cap.
        assert_eq!(ui_scale(3840.0, 2160.0, 1.5, 1.0), 1.5);
        // 1280x720 at 96 DPI: never below 1 unless the setting asks for it.
        assert_eq!(ui_scale(1280.0, 720.0, 1.0, 1.0), 1.0);
        assert_eq!(ui_scale(1280.0, 720.0, 1.0, 0.5), 0.5);
        // Floored to 1/16, at least 0.5.
        assert_eq!(ui_scale(1000.0, 600.0, 1.0, 0.25), 0.5);
    }
}
