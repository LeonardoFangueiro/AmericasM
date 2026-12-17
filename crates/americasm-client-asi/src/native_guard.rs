//! Keeps a server's client scripts from turning `InvokeNative` into raw memory access.
//!
//! A native handler dereferences whatever its pointer parameters hold. Without checks, a script
//! could pass any number as an address and have the native read or write the game's memory, and
//! a native that fills a larger struct than its out-buffer would write past it. Three layers stop
//! that:
//!
//! 1. Typed parameters. For every named native ([`NAMED_NATIVE_PARAMS`]) out-value parameters must
//!    hold a `PointerValue*()` buffer and string parameters a Lua string or nil.
//! 2. An address check. Any other slot that holds the address of live memory is refused: above
//!    4 GiB any committed page, below it any writable one. Named natives skip the check for typed
//!    value parameters (floats, vectors) whose bits can never be an address the native uses, and
//!    for the 32-bit button name passed to UiPromptSetControlAction.
//! 3. Guarded buffers. Strings and out-values live in [`GuardedArena`] regions of 8 KiB, each
//!    followed by an inaccessible page, so a native that writes past one faults instead of
//!    corrupting memory.

use americasm_script_lua::NativeArg;

use crate::native_params::NAMED_NATIVE_PARAMS;
use crate::process_mem::{MAX_USER_ADDR, MIN_USER_ADDR};

/// Values from here up are checked against any committed memory; below, against writable memory.
pub const HIGH_ADDR_MIN: u64 = 0x1_0000_0000;
/// Windows' fixed shared system pages (`KUSER_SHARED_DATA` at `0x7FFE0000` and the rest of its
/// 64 KiB block). They sit at the same address in every process, so they are always refused.
pub const FIXED_SYSTEM_PAGES: std::ops::Range<u64> = 0x7FFE_0000..0x7FFF_0000;
/// Usable bytes of one guarded region (a string of up to 4096 bytes plus NUL fits).
pub const REGION_BYTES: usize = 8 * 1024;
/// Inaccessible bytes after each region.
pub const GUARD_BYTES: usize = 4 * 1024;
/// Regions in a thread's arena: one per possible argument slot.
pub const REGIONS: usize = 32;

/// What one argument slot holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotKind {
    /// A script integer, boolean, hash or handle word.
    Int,
    /// A float, or a vector's packed floats.
    Float,
    /// The address of a string the client copied into its arena.
    Str,
    /// The address of an out-value buffer in the client's arena.
    Out,
}

/// The kind of every slot [`americasm_script_lua::pack_args`] makes from `args`, in slot order.
pub fn slot_kinds(args: &[NativeArg]) -> Vec<SlotKind> {
    let mut kinds = Vec::with_capacity(args.len() + 2);
    for a in args {
        match a {
            NativeArg::Int(_) => kinds.push(SlotKind::Int),
            NativeArg::Float(_) => kinds.push(SlotKind::Float),
            NativeArg::Vector(_) => kinds.extend([SlotKind::Float, SlotKind::Float]),
            NativeArg::Handle(_) => kinds.extend([SlotKind::Int, SlotKind::Int]),
            NativeArg::Str(_) => kinds.push(SlotKind::Str),
            NativeArg::OutInt
            | NativeArg::OutFloat
            | NativeArg::OutVector
            | NativeArg::InOutHandle(_) => kinds.push(SlotKind::Out),
        }
    }
    kinds
}

/// Typed parameter masks of a named native: (out-value slots, string slots, untyped slots,
/// hash slots).
pub fn named_params(hash: u64) -> Option<(u32, u32, u32, u32)> {
    NAMED_NATIVE_PARAMS
        .binary_search_by_key(&hash, |row| row.0)
        .ok()
        .map(|i| {
            let (_, out, s, any, hashes) = NAMED_NATIVE_PARAMS[i];
            (out, s, any, hashes)
        })
}

/// One page's state, as `VirtualQuery` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageState {
    pub committed: bool,
    pub writable: bool,
}

/// True when the script value `v` is the address of memory a native could misuse.
fn is_live_address(v: u64, probe: &impl Fn(usize) -> Option<PageState>) -> bool {
    if v < MIN_USER_ADDR as u64 || v > MAX_USER_ADDR as u64 {
        return false;
    }
    if FIXED_SYSTEM_PAGES.contains(&v) {
        return true;
    }
    match probe(v as usize) {
        Some(p) if v >= HIGH_ADDR_MIN => p.committed,
        Some(p) => p.committed && p.writable,
        None => false,
    }
}

/// Checks a call's packed `slots` (string and out-value slots still 0) of kinds `kinds` before
/// the client fills in its own addresses. `probe` reports a page's state.
pub fn check_call(
    hash: u64,
    slots: &[u64],
    kinds: &[SlotKind],
    probe: impl Fn(usize) -> Option<PageState>,
) -> Result<(), String> {
    let bit = |mask: u32, i: usize| i < 32 && mask & (1 << i) != 0;
    let named = named_params(hash);
    if let Some((out, strs, _, _)) = named {
        for i in 0..32 {
            let kind = kinds.get(i).copied();
            if bit(out, i) && kind != Some(SlotKind::Out) {
                return Err(format!(
                    "argument slot {} of native 0x{hash:016x} is an out-value: pass PointerValueInt/Float/Vector/Handle()",
                    i + 1
                ));
            }
            if bit(strs, i)
                && !(kind == Some(SlotKind::Str) || slots.get(i).copied().unwrap_or(0) == 0)
            {
                return Err(format!(
                    "argument slot {} of native 0x{hash:016x} is a string: pass a string or nil",
                    i + 1
                ));
            }
        }
    }
    const UI_PROMPT_SET_CONTROL_ACTION: u64 = 0x6B5F_7DA7_4ACA_D48B;
    for (i, (&v, &kind)) in slots.iter().zip(kinds).enumerate() {
        let checked = match (kind, named) {
            (SlotKind::Str | SlotKind::Out, _) => false,
            // Only this prompt's button name can overlap a writable page. Hash metadata
            // alone does not establish how another native uses its argument.
            (SlotKind::Int, Some((_, _, _, hashes))) => {
                !(hash == UI_PROMPT_SET_CONTROL_ACTION && i == 1 && bit(hashes, i)
                    && v <= u64::from(u32::MAX))
            }
            (SlotKind::Int, None) => true,
            // A named native's float parameters are floats; an untyped one could be anything.
            (SlotKind::Float, Some((_, _, any, _))) => bit(any, i),
            (SlotKind::Float, None) => true,
        };
        if checked && is_live_address(v, &probe) {
            return Err(format!(
                "argument slot {} of native 0x{hash:016x} is a memory address, which scripts may not pass",
                i + 1
            ));
        }
    }
    Ok(())
}

/// The page state of `addr` in this process.
#[cfg(windows)]
pub fn probe_page(addr: usize) -> Option<PageState> {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY,
        PAGE_GUARD, PAGE_NOACCESS, PAGE_READWRITE, PAGE_WRITECOPY, VirtualQuery,
    };
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: `VirtualQuery` never faults on any address; it only fills `mbi`.
    let n = unsafe {
        VirtualQuery(
            addr as *const core::ffi::c_void,
            &mut mbi,
            core::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if n == 0 {
        return None;
    }
    let committed = mbi.State == MEM_COMMIT;
    let p = mbi.Protect;
    let writable = p & (PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY) != 0
        && p & (PAGE_GUARD | PAGE_NOACCESS) == 0;
    Some(PageState { committed, writable })
}

#[cfg(not(windows))]
pub fn probe_page(_addr: usize) -> Option<PageState> {
    None
}

/// [`REGIONS`] zeroed regions of [`REGION_BYTES`], each followed by an inaccessible guard page
/// on Windows, reused by every call on the thread that owns it.
pub struct GuardedArena {
    base: *mut u8,
    #[cfg(not(windows))]
    _heap: Vec<u8>,
}

const STRIDE: usize = REGION_BYTES + GUARD_BYTES;

impl GuardedArena {
    /// Reserves and protects the arena; `None` when the system refuses.
    #[cfg(windows)]
    pub fn new() -> Option<Self> {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc,
            VirtualFree, VirtualProtect,
        };
        let len = STRIDE * REGIONS;
        // SAFETY: a fresh private allocation; null on failure.
        let base = unsafe {
            VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)
        } as *mut u8;
        if base.is_null() {
            return None;
        }
        for r in 0..REGIONS {
            let mut old = 0u32;
            // SAFETY: the guard page lies inside the allocation made above.
            let ok = unsafe {
                VirtualProtect(
                    base.add(r * STRIDE + REGION_BYTES) as *const core::ffi::c_void,
                    GUARD_BYTES,
                    PAGE_NOACCESS,
                    &mut old,
                )
            };
            if ok == 0 {
                // SAFETY: releasing the whole allocation made above.
                unsafe { VirtualFree(base as *mut core::ffi::c_void, 0, MEM_RELEASE) };
                return None;
            }
        }
        Some(Self { base })
    }

    /// A plain heap arena (no guard pages) off Windows, for tests.
    #[cfg(not(windows))]
    pub fn new() -> Option<Self> {
        let mut heap = vec![0u8; STRIDE * REGIONS];
        let base = heap.as_mut_ptr();
        Some(Self { base, _heap: heap })
    }

    /// Region `i`, zeroed.
    pub fn region(&mut self, i: usize) -> &mut [u8] {
        assert!(i < REGIONS);
        // SAFETY: region `i` is `REGION_BYTES` of readable, writable memory owned by `self`, and
        // the `&mut self` borrow keeps it exclusive.
        let r = unsafe { std::slice::from_raw_parts_mut(self.base.add(i * STRIDE), REGION_BYTES) };
        r.fill(0);
        r
    }

    /// The first 16 bytes of region `i`, as an out-value reads back.
    pub fn read_out(&self, i: usize) -> [u64; 2] {
        assert!(i < REGIONS);
        // SAFETY: region `i` is readable memory owned by `self`; 16 bytes fit in it.
        let b = unsafe { std::slice::from_raw_parts(self.base.add(i * STRIDE), 16) };
        [
            u64::from_le_bytes(b[..8].try_into().unwrap_or_default()),
            u64::from_le_bytes(b[8..].try_into().unwrap_or_default()),
        ]
    }
}

#[cfg(windows)]
impl Drop for GuardedArena {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
        // SAFETY: `base` is the allocation `new` made; nothing borrows it any more.
        unsafe { VirtualFree(self.base as *mut core::ffi::c_void, 0, MEM_RELEASE) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_script_lua::pack_args;

    /// Fake memory: the game image high up, one writable page and one read-only page low down.
    fn probe(addr: usize) -> Option<PageState> {
        let page = |committed, writable| Some(PageState { committed, writable });
        match addr {
            0x7ff6_0000_0000..0x7ff7_0000_0000 => page(true, false),
            0x0040_0000..0x0040_1000 => page(true, true),
            0x7ffe_0000..0x7ffe_1000 | 0x0050_0000..0x0050_1000 => page(true, false),
            _ => page(false, false),
        }
    }

    fn call(hash: u64, args: &[NativeArg]) -> Result<(), String> {
        let (slots, _) = pack_args(args);
        check_call(hash, &slots, &slot_kinds(args), probe)
    }

    const UNKNOWN: u64 = 0x1234_5678_9ABC_DEF0;
    const GAME: i64 = 0x7ff6_1234_5678;

    #[test]
    fn slot_kinds_line_up_with_packed_slots() {
        let args = [
            NativeArg::Int(1),
            NativeArg::Vector([1.0, 2.0, 3.0]),
            NativeArg::Handle([1, 2]),
            NativeArg::Str("a".to_owned()),
            NativeArg::OutFloat,
            NativeArg::Float(0.5),
        ];
        let (slots, ptrs) = pack_args(&args);
        let kinds = slot_kinds(&args);
        assert_eq!(slots.len(), kinds.len());
        for p in ptrs {
            assert!(matches!(kinds[p], SlotKind::Str | SlotKind::Out));
        }
    }

    #[test]
    fn ordinary_values_pass_for_unknown_natives() {
        call(
            UNKNOWN,
            &[
                NativeArg::Int(0x6471_F11F),
                NativeArg::Int(-0x2B1D_E9A1),
                NativeArg::Int(0x0050_0010), // read-only low page: a hash may land there
                NativeArg::Handle([0x0044_0051, 0]),
                NativeArg::Float(1.0),
                NativeArg::Vector([-1200.5, 350.25, 42.0]),
                NativeArg::Int(0x18c_0000_0000), // big but unmapped: just a number
                NativeArg::Str("x".to_owned()),
                NativeArg::OutInt,
            ],
        )
        .unwrap();
    }

    #[test]
    fn addresses_of_live_memory_are_refused_in_any_value_slot() {
        assert!(call(UNKNOWN, &[NativeArg::Int(1), NativeArg::Int(GAME)]).is_err());
        assert!(call(UNKNOWN, &[NativeArg::Handle([7, GAME as u64])]).is_err());
        assert!(call(UNKNOWN, &[NativeArg::Int(0x0040_0010)]).is_err());
        // Windows' fixed shared pages, mapped or not, read-only or not.
        assert!(call(UNKNOWN, &[NativeArg::Int(0x7ffe_0000)]).is_err());
        assert!(call(UNKNOWN, &[NativeArg::Int(0x7ffe_f000)]).is_err());
        assert!(call(UNKNOWN, &[NativeArg::Float(f32::from_bits(0x7ffe_0014))]).is_err());
        call(UNKNOWN, &[NativeArg::Int(0x7fff_0000)]).unwrap();
        // A float's bits as a low writable address.
        assert!(call(UNKNOWN, &[NativeArg::Float(f32::from_bits(0x0040_0010))]).is_err());
        // A vector packs x and y into one 64-bit slot.
        let v = [f32::from_bits(0x1234_5678), f32::from_bits(0x7ff6), 0.0];
        assert!(call(UNKNOWN, &[NativeArg::Vector(v)]).is_err());
    }

    fn named_with(pred: impl Fn(u32, u32, u32) -> bool) -> (u64, u32, u32, u32, u32) {
        *NAMED_NATIVE_PARAMS
            .iter()
            .find(|r| pred(r.1, r.2, r.3) && r.4 == 0)
            .expect("a named native of that shape")
    }

    #[test]
    fn named_out_and_string_parameters_take_only_client_buffers() {
        // GetGroundZAndMaterialFor_3dCoord: vector, then out slots.
        let (hash, out, ..) = NAMED_NATIVE_PARAMS
            .iter()
            .copied()
            .find(|r| r.0 == 0x004F_7197_441A_49C1)
            .unwrap();
        assert_ne!(out, 0);
        let first_out = out.trailing_zeros() as usize;
        let mut good: Vec<NativeArg> = vec![NativeArg::Vector([1.0, 2.0, 3.0])];
        let mut bad = good.clone();
        let mut slot = 2;
        while slot < 32 - out.leading_zeros() as usize {
            if out & (1 << slot) != 0 {
                good.push(NativeArg::OutInt);
                bad.push(if slot == first_out { NativeArg::Int(0x0040_0010) } else { NativeArg::OutInt });
            } else {
                good.push(NativeArg::Int(0));
                bad.push(NativeArg::Int(0));
            }
            slot += 1;
        }
        call(hash, &good).unwrap();
        assert!(call(hash, &bad).unwrap_err().contains("out-value"));
        // Missing out-values are refused too.
        assert!(call(hash, &good[..1]).is_err());

        let (hash, _, strs, ..) = named_with(|o, s, _| s == 1 && o == 0);
        call(hash, &[NativeArg::Str("ok".to_owned())]).unwrap();
        call(hash, &[NativeArg::Int(0)]).unwrap();
        assert!(call(hash, &[NativeArg::Int(0x1000)]).unwrap_err().contains("string"));
        assert_eq!(strs, 1);
    }

    #[test]
    fn an_entity_passed_by_pointer_takes_only_a_client_buffer() {
        const DELETE_ENTITY: u64 = 0x42E6_5B68_B32C_7387;
        assert_eq!(named_params(DELETE_ENTITY), Some((1, 0, 0, 0)));
        assert_eq!(slot_kinds(&[NativeArg::InOutHandle([1, 2])]), [SlotKind::Out]);
        call(DELETE_ENTITY, &[NativeArg::InOutHandle([1, 2])]).unwrap();
        // A number in that slot would be a raw address for the game to write through.
        assert!(call(DELETE_ENTITY, &[NativeArg::Int(0x0040_0010)])
            .unwrap_err()
            .contains("PointerValueInt/Float/Vector/Handle"));
    }

    #[test]
    fn named_float_parameters_skip_the_address_check() {
        let (hash, ..) = named_with(|o, s, a| o == 0 && s == 0 && a == 0);
        // A legit float whose bits happen to match a writable low page still passes.
        call(hash, &[NativeArg::Float(f32::from_bits(0x0040_0010))]).unwrap();
        // Integers are still checked.
        assert!(call(hash, &[NativeArg::Int(GAME)]).is_err());
    }

    #[test]
    fn named_hash_parameters_take_any_32_bit_name() {
        // UiPromptSetControlAction(prompt, hash): the button name 0x0040_0010 sits on a writable
        // low page in the probe, and is still only a name.
        const SET_CONTROL: u64 = 0x6B5F_7DA7_4ACA_D48B;
        assert_eq!(named_params(SET_CONTROL).map(|p| p.3), Some(0b10));
        call(SET_CONTROL, &[NativeArg::Int(1), NativeArg::Int(0x0040_0010)]).unwrap();
        // A value wider than a hash is still checked there, and the prompt slot is checked too.
        assert!(call(SET_CONTROL, &[NativeArg::Int(1), NativeArg::Int(GAME)]).is_err());
        assert!(call(SET_CONTROL, &[NativeArg::Int(0x0040_0010), NativeArg::Int(1)]).is_err());
    }

    #[test]
    fn other_named_hash_slots_still_check_writable_addresses() {
        const SET_CONTROL_VALUE_NEXT_FRAME: u64 = 0x045C_4FA1_175D_A798;
        assert_eq!(
            named_params(SET_CONTROL_VALUE_NEXT_FRAME).map(|p| p.3),
            Some(0b10)
        );
        let invoke = |value| {
            call(
                SET_CONTROL_VALUE_NEXT_FRAME,
                &[NativeArg::Int(0), NativeArg::Int(value), NativeArg::Float(1.0)],
            )
        };
        invoke(1).unwrap();
        assert!(invoke(0x0040_0010).is_err());
    }

    #[test]
    fn the_table_is_sorted_and_matches_the_named_natives() {
        assert!(NAMED_NATIVE_PARAMS.windows(2).all(|w| w[0].0 < w[1].0));
        let lua = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../resources/americasm-compat-fivem/client/natives_named.lua"),
        )
        .unwrap();
        let rows = lua.lines().filter(|l| l.starts_with('"') && l.contains(", 0x")).count();
        assert_eq!(rows, NAMED_NATIVE_PARAMS.len(), "rerun tools/gen_native_params.py");
    }

    #[test]
    fn arena_regions_are_zeroed_and_read_back() {
        let mut arena = GuardedArena::new().unwrap();
        arena.region(3)[..16].copy_from_slice(&[0xAB; 16]);
        assert_eq!(arena.read_out(3), [0xABAB_ABAB_ABAB_ABAB; 2]);
        assert!(arena.region(3).iter().all(|&b| b == 0));
        assert_eq!(arena.region(0).len(), REGION_BYTES);
    }

    /// Windows only: every region is writable and the page after it is not, and the real page
    /// probe refuses the arena's own address when a script passes it as a number.
    #[cfg(windows)]
    #[test]
    fn arena_regions_end_in_a_guard_page_and_live_memory_is_seen() {
        let mut arena = GuardedArena::new().unwrap();
        for r in [0, REGIONS - 1] {
            let start = arena.region(r).as_mut_ptr() as usize;
            let page = probe_page(start).unwrap();
            assert!(page.committed && page.writable);
            let guard = probe_page(start + REGION_BYTES).unwrap();
            assert!(guard.committed && !guard.writable);
        }
        let addr = arena.region(1).as_mut_ptr() as u64;
        let (slots, _) = pack_args(&[NativeArg::Int(addr as i64)]);
        let kinds = slot_kinds(&[NativeArg::Int(addr as i64)]);
        assert!(check_call(UNKNOWN, &slots, &kinds, probe_page).is_err());
        let code = probe_page as *const () as usize as u64;
        assert!(check_call(UNKNOWN, &[code], &[SlotKind::Int], probe_page).is_err());
    }
}
