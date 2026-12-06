//! Port of the game's battle-start charge formula, so every machine can compute every player's
//! starting ability charges from that player's own synced loadout (findings B2/B4).
//!
//! Vanilla runs the same loop twice at battle start: once for the local player inside
//! `sub_14027cfd0` (0x1402800eb..0x140280318) and once, inline, for the single co-op partner in
//! `sub_14036ddb0` (0x14036e7ef..0x14036ea26). Both read the loadout in the local slot plus a set of
//! rules globals and tables that are equal on every machine, write 39 f32 charges at 0x723a10
//! indexed by ability kind, then zero the timer block 0x723ab0..0x723b94.
//!
//! [`compute_stock_cooldowns`] reproduces that loop byte for byte from plain inputs, so it is
//! unit-tested here and fed live inputs by `hooks::lockstep`.

/// Loadout slots: 19 `i64` counts at 0x723510 (`0x98` bytes).
pub const LOADOUT_SLOTS: usize = 19;
/// Entries in the ability-kind table at 0x85d0c0 (the loop runs `RDX = 0..0x27`).
pub const KIND_ENTRIES: usize = 39;
/// The cooldown snapshot the mod swaps: 0x723a10..0x723b94.
pub const COOLDOWN_BYTES: usize = 0x184;
/// Charges: 39 `f32` at 0x723a10..0x723aac.
pub const CHARGE_BYTES: usize = 0x9c;
/// Timers and floats zeroed by vanilla: 0x723ab0..0x723b94 (offset 0xa0 in the snapshot).
pub const TIMERS_OFFSET: usize = 0xa0;
/// Charge written for every reachable kind when the infinite-charges flag (0x74a5f0) is set.
pub const INFINITE_CHARGE: f32 = 1_000_000.0; // 0x49742400

/// Every input the vanilla loop reads besides the loadout itself.
#[derive(Debug, Clone, PartialEq)]
pub struct ChargeInputs {
    /// `byte [0x74a5f0] != 0`.
    pub infinite: bool,
    /// `qword [0x71ad48]` (clamped to >= 1 when below 2, like vanilla).
    pub mult_a: i64,
    /// `qword [0x85d0c0 + k*8]`, k = 0..39. Low byte = ability kind (charge index).
    pub kind_table: [u64; KIND_ENTRIES],
    /// `qword [0x85ae00 + i*8]`, i = 0..19. Low byte = item id (loadout index).
    pub item_table: [u64; LOADOUT_SLOTS],
    /// `byte [0x66be08 + j]`, j = 0..0x12: kind of item id `j + 1`.
    pub kind_of_item: [u8; 0x12],
    /// `f32 [0x71b91c + item*4]` for the item at `item_table[i]` (indexed by i, not by item).
    pub item_flat_flag: [f32; LOADOUT_SLOTS],
    /// `i64 [0x71ba00 + item*8]` for the item at `item_table[i]` (indexed by i).
    pub item_mult: [i64; LOADOUT_SLOTS],
    /// `f32 [0x66c218]`.
    pub flat_charge: f32,
}

#[inline]
fn clamp_min1(v: i64) -> i64 {
    // `CMP x,2 ; CMOVL x,1`
    if v < 2 { 1 } else { v }
}

#[inline]
fn loadout_count(loadout: &[u8], slot: usize) -> Option<i64> {
    let off = slot * 8;
    loadout.get(off..off + 8).map(|b| i64::from_le_bytes(b.try_into().unwrap_or([0; 8])))
}

impl ChargeInputs {
    /// The kind an item-table entry maps to: `tab[(x-1) as u8]` when that index is <= 0x11, else 8.
    #[inline]
    fn kind_of(&self, entry: u64) -> u8 {
        let t = (entry as u8).wrapping_sub(1);
        if t <= 0x11 { self.kind_of_item[t as usize] } else { 8 }
    }

    /// First item-table index whose item maps to `kind` (vanilla scans 0..=18 in order).
    fn find_item(&self, kind: u8) -> Option<usize> {
        (0..LOADOUT_SLOTS).find(|&i| self.kind_of(self.item_table[i]) == kind)
    }
}

/// Result of a port run, with a note when vanilla would have read outside the loadout.
#[derive(Debug, Clone)]
pub struct ComputedStock {
    pub cooldowns: [u8; COOLDOWN_BYTES],
    /// An item id >= 19 was used as a loadout index (vanilla reads past the 0x98-byte loadout there).
    pub out_of_range_item: bool,
    /// A kind >= 97 would be written outside the snapshot (vanilla writes into unrelated memory).
    pub out_of_range_kind: bool,
}

/// Starting cooldown block (`0x184` bytes: 39 charges, 4 bytes untouched padding, zeroed timers)
/// for a player with `loadout` (`0x98` bytes), exactly as vanilla computes it at battle start.
pub fn compute_stock_cooldowns(loadout: &[u8], inp: &ChargeInputs) -> ComputedStock {
    let mut out = [0u8; COOLDOWN_BYTES];
    let mut oob_item = false;
    let mut oob_kind = false;

    let b = clamp_min1(loadout_count(loadout, 1).unwrap_or(0));
    let ab = (clamp_min1(inp.mult_a).wrapping_mul(b)) as f32; // IMUL + CVTSI2SS

    for k in 0..KIND_ENTRIES {
        let kind = inp.kind_table[k] as u8;
        let found = inp.find_item(kind);
        let mut v = match found {
            None => 0.0f32,
            Some(i) => {
                let item = inp.item_table[i] as u8 as usize;
                let count = if item < LOADOUT_SLOTS {
                    loadout_count(loadout, item).unwrap_or(0)
                } else {
                    oob_item = true;
                    0
                };
                if count <= 0 {
                    0.0
                } else if i == 1 {
                    ab
                } else if inp.item_flat_flag[i] > 0.0 {
                    inp.flat_charge
                } else {
                    clamp_min1(inp.item_mult[i]).wrapping_mul(count) as f32
                }
            }
        };
        if inp.infinite && found.is_some() {
            v = INFINITE_CHARGE;
        }
        let off = kind as usize * 4;
        if off + 4 <= COOLDOWN_BYTES {
            out[off..off + 4].copy_from_slice(&v.to_le_bytes());
        } else {
            oob_kind = true;
        }
    }
    // Vanilla zeroes 0x723ab0..0x723b94 after the loop; 0x723aac..0x723ab0 is never written.
    for b in &mut out[TIMERS_OFFSET..] {
        *b = 0;
    }
    ComputedStock { cooldowns: out, out_of_range_item: oob_item, out_of_range_kind: oob_kind }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loadout(counts: &[(usize, i64)]) -> [u8; LOADOUT_SLOTS * 8] {
        let mut l = [0u8; LOADOUT_SLOTS * 8];
        for &(slot, n) in counts {
            l[slot * 8..slot * 8 + 8].copy_from_slice(&n.to_le_bytes());
        }
        l
    }

    /// A small synthetic rule set: item ids 1..=18 at table positions 0..17 with kind(item) = item + 9,
    /// and item 0 at position 18 (maps to the default kind 8).
    fn inputs() -> ChargeInputs {
        let mut kind_of_item = [0u8; 0x12];
        for (j, k) in kind_of_item.iter_mut().enumerate() {
            *k = (j as u8) + 10; // item j+1 -> kind j+10
        }
        let mut item_table = [0u64; LOADOUT_SLOTS];
        for (i, e) in item_table.iter_mut().enumerate() {
            let item = if i < 18 { (i as u64) + 1 } else { 0 };
            *e = item | 0xAB00; // high bytes must be ignored
        }
        let mut kind_table = [0u64; KIND_ENTRIES];
        for (k, e) in kind_table.iter_mut().enumerate() {
            *e = k as u64;
        }
        ChargeInputs {
            infinite: false,
            mult_a: 3,
            kind_table,
            item_table,
            kind_of_item,
            item_flat_flag: [0.0; LOADOUT_SLOTS],
            item_mult: [2; LOADOUT_SLOTS],
            flat_charge: 1.0,
        }
    }

    fn charge(out: &ComputedStock, kind: usize) -> f32 {
        f32::from_le_bytes(out.cooldowns[kind * 4..kind * 4 + 4].try_into().unwrap())
    }

    #[test]
    fn count_times_mult_and_zero_for_unbought() {
        let inp = inputs();
        // item 3 sits at table index 2 (kind 12); item 5 at index 4 (kind 14).
        let l = loadout(&[(3, 4), (5, 0)]);
        let out = compute_stock_cooldowns(&l, &inp);
        assert_eq!(charge(&out, 12), 8.0); // 2 * 4
        assert_eq!(charge(&out, 14), 0.0); // count 0
        assert_eq!(charge(&out, 0), 0.0); // kind 0 is not reachable from any item
        assert!(!out.out_of_range_item);
        // Item 0 (position 18) maps to the default kind 8 and reads loadout slot 0.
        let l = loadout(&[(0, 2)]);
        assert_eq!(charge(&compute_stock_cooldowns(&l, &inp), 8), 4.0);
    }

    #[test]
    fn item_id_past_loadout_is_flagged() {
        let mut inp = inputs();
        inp.item_table[18] = 19; // kind 8 now reads loadout slot 19: past the 0x98 bytes
        let out = compute_stock_cooldowns(&loadout(&[]), &inp);
        assert!(out.out_of_range_item);
    }

    #[test]
    fn index_one_uses_a_times_b() {
        let inp = inputs();
        // Table index 1 holds item 2 (kind 11). B = loadout[1] = 5, A = 3 -> 15.
        let l = loadout(&[(1, 5), (2, 1)]);
        let out = compute_stock_cooldowns(&l, &inp);
        assert_eq!(charge(&out, 11), 15.0);
        // B below 2 clamps to 1.
        let l = loadout(&[(1, 0), (2, 1)]);
        assert_eq!(charge(&compute_stock_cooldowns(&l, &inp), 11), 3.0);
    }

    #[test]
    fn flat_flag_and_infinite() {
        let mut inp = inputs();
        inp.item_flat_flag[6] = 0.5; // item 7, kind 16
        inp.flat_charge = 1.0;
        let l = loadout(&[(7, 9)]);
        assert_eq!(charge(&compute_stock_cooldowns(&l, &inp), 16), 1.0);
        inp.infinite = true;
        let out = compute_stock_cooldowns(&l, &inp);
        assert_eq!(charge(&out, 16), INFINITE_CHARGE);
        assert_eq!(charge(&out, 12), INFINITE_CHARGE); // reachable kind, even with count 0
        assert_eq!(charge(&out, 0), 0.0); // unreachable kind stays 0
    }

    #[test]
    fn timers_zeroed_padding_untouched() {
        let inp = inputs();
        let l = loadout(&[(3, 4)]);
        let out = compute_stock_cooldowns(&l, &inp);
        assert!(out.cooldowns[TIMERS_OFFSET..].iter().all(|&b| b == 0));
        assert!(out.cooldowns[CHARGE_BYTES..TIMERS_OFFSET].iter().all(|&b| b == 0));
    }

    #[test]
    fn same_loadout_same_result_on_every_machine() {
        let inp = inputs();
        let l = loadout(&[(1, 2), (3, 4), (9, 1), (18, 3)]);
        let a = compute_stock_cooldowns(&l, &inp);
        let b = compute_stock_cooldowns(&l, &inp.clone());
        assert_eq!(a.cooldowns, b.cooldowns);
        // A different loadout gives different charges (the B2 bug used one template for everyone).
        let l2 = loadout(&[(1, 2), (3, 1)]);
        assert_ne!(compute_stock_cooldowns(&l2, &inp).cooldowns, a.cooldowns);
    }
}
