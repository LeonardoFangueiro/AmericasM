//! Sets the local player's armor for client `SetPlayerArmour` (issue #165).
//!
//! A ped's armor is six pieces in the block at `*(ped_comp_armor_get(handle) + 0x20)`, `0x18`
//! apart: the current value (`f32` at `+0x188`), the full value (`f32` at `+0x18C`) and the worn
//! item (`u64` at `+0x198`, 0 for an empty slot). The game's own setter for one piece
//! (rva `0x4BBD5D0`, read in a running client on 2026-12-17) only clamps the value to
//! `0..=full` and stores it, so this writes the same floats. Only worn pieces hold armor: the
//! game has no call that gives armor to a ped without them.
//!
//! The armor bar a script reads (`GetPlayerArmour`) is the worn pieces' current over their full
//! value, see [`crate::world_sync::armor_fraction`].

use crate::discovery::{is_readable_range, is_writable_range};
use crate::runtime::untag_ptr;

const MIN_USER_ADDR: usize = 0x1_0000;
const BLOCK_OFF: usize = 0x20;
const PIECES: usize = 6;
const STRIDE: usize = 0x18;
const CUR_OFF: usize = 0x188;
const MAX_OFF: usize = 0x18C;
const ITEM_OFF: usize = 0x198;

/// The current value of each piece for an armor bar of `percent` (`0..=100`): every worn piece
/// (item set, full value above 0) gets the same share of its full value. `None` for a slot that
/// is left alone.
pub fn piece_values(pieces: &[(u64, f32, f32)], percent: f32) -> Vec<Option<f32>> {
    let share = if percent.is_finite() {
        percent.clamp(0.0, 100.0) / 100.0
    } else {
        0.0
    };
    pieces
        .iter()
        .map(|&(item, _, max)| (item != 0 && max.is_finite() && max > 0.0).then_some(max * share))
        .collect()
}

fn read_u64(addr: usize) -> Option<u64> {
    (addr >= MIN_USER_ADDR && is_readable_range(addr, 8))
        .then(|| unsafe { (addr as *const u64).read_unaligned() })
}

fn read_f32(addr: usize) -> Option<f32> {
    (addr >= MIN_USER_ADDR && is_readable_range(addr, 4))
        .then(|| unsafe { (addr as *const f32).read_unaligned() })
}

fn write_f32(addr: usize, val: f32) -> bool {
    if addr < MIN_USER_ADDR || !is_writable_range(addr, 4) {
        return false;
    }
    unsafe { (addr as *mut f32).write_unaligned(val) };
    true
}

/// Sets the ped's worn armor pieces to `percent` of their full value. Returns how many pieces
/// were written (0 when the ped wears no armor or the component cannot be read).
///
/// # Safety
/// Must run on the main script tick thread; `get_comp_rva` is `ped_comp_armor_get`'s rva in the
/// title image at `base`.
pub unsafe fn set_ped_armor(
    base: usize,
    get_comp_rva: usize,
    ped_handle: u32,
    percent: f32,
) -> usize {
    if base < MIN_USER_ADDR || ped_handle == 0 {
        return 0;
    }
    type GetCompFn = unsafe extern "C" fn(u32) -> *mut u8;
    let get_comp: GetCompFn = unsafe { std::mem::transmute(base + get_comp_rva) };
    let comp = untag_ptr(unsafe { get_comp(ped_handle) } as u64);
    if comp < MIN_USER_ADDR {
        return 0;
    }
    let Some(block) = read_u64(comp + BLOCK_OFF).map(untag_ptr) else {
        return 0;
    };
    if block < MIN_USER_ADDR {
        return 0;
    }
    let pieces: Vec<(u64, f32, f32)> = (0..PIECES)
        .map(|i| {
            let at = block + i * STRIDE;
            (
                read_u64(at + ITEM_OFF).unwrap_or(0),
                read_f32(at + CUR_OFF).unwrap_or(0.0),
                read_f32(at + MAX_OFF).unwrap_or(0.0),
            )
        })
        .collect();
    piece_values(&pieces, percent)
        .into_iter()
        .enumerate()
        .filter_map(|(i, v)| v.map(|v| (i, v)))
        .filter(|&(i, v)| write_f32(block + i * STRIDE + CUR_OFF, v))
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_worn_pieces_get_their_share() {
        let pieces = [
            (1, 10.0, 40.0),
            (0, 5.0, 40.0),
            (2, 0.0, 60.0),
            (3, 1.0, 0.0),
        ];
        assert_eq!(
            piece_values(&pieces, 50.0),
            vec![Some(20.0), None, Some(30.0), None]
        );
        assert_eq!(piece_values(&pieces, 250.0)[0], Some(40.0));
        assert_eq!(piece_values(&pieces, -5.0)[2], Some(0.0));
        assert_eq!(piece_values(&pieces, f32::NAN)[0], Some(0.0));
    }

    #[test]
    fn what_was_set_reads_back_as_the_same_bar() {
        let pieces = [(1, 0.0, 40.0), (2, 0.0, 60.0), (0, 0.0, 0.0)];
        let set: Vec<(u64, f32, f32)> = pieces
            .iter()
            .zip(piece_values(&pieces, 75.0))
            .map(|(&(item, cur, max), v)| (item, v.unwrap_or(cur), max))
            .collect();
        let bar = crate::world_sync::armor_fraction(&set).unwrap();
        assert!((bar - 75.0).abs() < 0.01, "{bar}");
    }
}
