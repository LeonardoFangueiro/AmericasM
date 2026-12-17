//! Every game native by hash: resolves handlers from the unified `.pdata` boot index in
//! [`crate::native_invoker`] and provides the synchronous caller for client scripts
//! (`InvokeNative` and friends).
//!
//! [`invoke`] calls a handler the way the script VM does (`NativeCallContext`), only while the
//! client is inside an active (non-paused) script tick on this thread ([`ScriptTickScope`]) and
//! `native_invoker::is_active()` is true.

use std::cell::Cell;

use americasm_script_lua::{NativeArg, NativeResult, pack_args};

use crate::native_guard;
use crate::native_invoker::NativeCallContext;
use crate::process_mem::{MAX_USER_ADDR, MIN_USER_ADDR, ProcessMemory};

/// Argument slots given to every call: the script's arguments, then zeros, so a native that
/// reads more arguments than it was given reads zeros, not our stack.
const ARG_SLOTS: usize = 32;
/// Longest string read back for `InvokeNativeString`.
const MAX_RESULT_STRING: usize = 1024;

/// Number of natives currently indexed in the unified `.pdata` boot index (`crate::native_invoker`).
pub fn active_count() -> Option<usize> {
    let pdata_len = crate::native_invoker::native_index_len();
    (pdata_len > 0).then_some(pdata_len)
}

/// Resolves a 64-bit native hash from the unified `.pdata` boot index (`crate::native_invoker`).
pub fn lookup(hash: u64) -> Option<usize> {
    crate::native_invoker::resolve_native_handler(hash)
}

thread_local! {
    static IN_SCRIPT_TICK: Cell<bool> = const { Cell::new(false) };
}

/// Marks this thread as inside the game's active script tick while it lives; natives are only
/// called inside one.
/// True inside an active script tick on the game's main thread, where natives may run.
pub fn in_script_tick() -> bool {
    IN_SCRIPT_TICK.with(Cell::get)
}

pub struct ScriptTickScope {
    prev: bool,
}

impl ScriptTickScope {
    pub fn enter(active: bool) -> Self {
        let prev = IN_SCRIPT_TICK.with(|c| c.replace(active));
        Self { prev }
    }
}

impl Drop for ScriptTickScope {
    fn drop(&mut self) {
        IN_SCRIPT_TICK.with(|c| c.set(self.prev));
    }
}

/// 16-byte aligned argument slots buffer passed as `NativeCallContext::args` so SSE/AVX `movaps`
/// reads inside RAGE9 native handlers can never `#GP` fault (P1-3).
#[repr(C, align(16))]
struct AlignedArgSlots([u64; ARG_SLOTS]);

impl Default for AlignedArgSlots {
    fn default() -> Self {
        Self([0u64; ARG_SLOTS])
    }
}

const _: () = assert!(std::mem::align_of::<AlignedArgSlots>() == 16);
const _: () = assert!(std::mem::align_of::<Slot16Ret>() == 16);

/// Calls the native `hash` with `args` (see `americasm_script_lua::natives_lua`).
pub fn invoke(
    hash: u64,
    args: &[NativeArg],
    want_string: bool,
    return_count: u32,
) -> Result<NativeResult, String> {
    if crate::script_cameras::manages(hash) {
        return crate::script_cameras::invoke(hash, args);
    }
    invoke_checked(hash, args, want_string, return_count)
}

// Camera probes and cleanup use the same arena, argument checks and borrowed
// script owner as ordinary calls. They must not re-enter the camera registry.
pub(crate) fn invoke_camera(hash: u64, args: &[NativeArg]) -> Result<NativeResult, String> {
    invoke_checked(hash, args, false, 1)
}

fn invoke_checked(
    hash: u64,
    args: &[NativeArg],
    want_string: bool,
    return_count: u32,
) -> Result<NativeResult, String> {
    if !IN_SCRIPT_TICK.with(Cell::get) {
        return Err("game natives run only during the script tick".to_owned());
    }
    if !crate::native_invoker::is_active() {
        return Err("game natives are inactive".to_owned());
    }
    if active_count().is_none() {
        return Err("the native table is still being built".to_owned());
    }
    let handler = lookup(hash)
        .ok_or_else(|| format!("no game native with hash 0x{hash:016x}"))?;
    let (packed, ptr_slots) = pack_args(args);
    if packed.len() > ARG_SLOTS {
        return Err(format!("a native takes at most {ARG_SLOTS} argument slots"));
    }
    // Script values must never reach a native as raw memory addresses (see `native_guard`).
    let kinds = native_guard::slot_kinds(args);
    if let Err(e) = native_guard::check_call(hash, &packed, &kinds, native_guard::probe_page) {
        crate::diag_log::log("native_call_refused", &e);
        return Err(e);
    }
    // The gearbox natives crash the game on a car with no active gearbox (see `vehicle_gearbox`).
    // SAFETY: inside the active script tick on this thread (checked above).
    match unsafe { crate::vehicle_gearbox::check_gear_native(hash, &packed) } {
        crate::vehicle_gearbox::GearNativeVerdict::Call => {}
        crate::vehicle_gearbox::GearNativeVerdict::NoGearbox => {
            let outs = kinds.iter().filter(|k| **k == native_guard::SlotKind::Out).count();
            return Ok(NativeResult {
                ret: [0; 4],
                outs: vec![[0, 0]; outs],
                string: None,
            });
        }
        crate::vehicle_gearbox::GearNativeVerdict::Refuse(e) => {
            crate::diag_log::log("native_call_refused", &e);
            return Err(e);
        }
    }
    let result = ARENA.with(|cell| {
        let mut cell = cell.borrow_mut();
        if cell.is_none() {
            *cell = native_guard::GuardedArena::new();
        }
        let arena = cell
            .as_mut()
            .ok_or_else(|| "native argument buffers are unavailable".to_owned())?;
        // A native that files what it makes under the running game script gets one to own it.
        crate::script_thread_host::with_owner(hash, || {
            call_with_arena(handler, args, &packed, &ptr_slots, want_string, return_count, arena)
        })?
    });
    // A script's prompts are shown, worded and removed with its resource.
    crate::native_prompts::after_call(hash, args, &result);
    if result.is_ok() {
        // A script turning a car's lights on or off: the driver's light state follows it.
        crate::vehicle_lights::note_script_call(hash, &packed);
        // A script tuning a car: the driver shares its new look.
        crate::vehicle_look::note_script_call(hash, &packed);
    }
    result
}

thread_local! {
    /// This thread's guarded string and out-value buffers, made on its first native call.
    static ARENA: std::cell::RefCell<Option<native_guard::GuardedArena>> =
        const { std::cell::RefCell::new(None) };
}

/// Fills strings and out-values into `arena`'s guarded regions, one region per pointer slot, and
/// calls the native.
fn call_with_arena(
    handler: usize,
    args: &[NativeArg],
    packed: &[u64],
    ptr_slots: &[usize],
    want_string: bool,
    return_count: u32,
    arena: &mut native_guard::GuardedArena,
) -> Result<NativeResult, String> {
    let mut slots = AlignedArgSlots::default();
    slots.0[..packed.len()].copy_from_slice(packed);
    // Pointer slots in argument order: strings and out-buffers interleaved as the args are.
    let mut out_regions = Vec::new();
    let mut pi = ptr_slots.iter();
    for a in args {
        let is_out = match a {
            NativeArg::Str(_) => false,
            NativeArg::OutInt
            | NativeArg::OutFloat
            | NativeArg::OutVector
            | NativeArg::InOutHandle(_) => true,
            _ => continue,
        };
        let Some(&slot) = pi.next() else { break };
        let region = arena.region(slot);
        if let NativeArg::InOutHandle([lo, hi]) = a {
            region[..8].copy_from_slice(&lo.to_le_bytes());
            region[8..16].copy_from_slice(&hi.to_le_bytes());
        }
        if let NativeArg::Str(s) = a {
            if s.len() >= region.len() || s.as_bytes().contains(&0) {
                return Err("a native string argument is too long or holds NUL".to_owned());
            }
            region[..s.len()].copy_from_slice(s.as_bytes());
        }
        if is_out {
            out_regions.push(slot);
        }
        slots.0[slot] = region.as_mut_ptr() as u64;
    }
    let mut ret = Slot16Ret::default();
    let mut ctx = NativeCallContext {
        args: slots.0.as_ptr(),
        return_value: ret.0.as_mut_ptr(),
        arg_count: packed.len() as u32,
        return_count: return_count.clamp(1, 4),
        scratch_ptrs: [0; 4],
        scratch_vecs: [[0.0; 4]; 4],
    };
    type Handler = unsafe extern "C" fn(*mut NativeCallContext);
    // SAFETY: `handler` is a function the image's own exception directory lists, whose code
    // writes this hash for itself (a native handler); we are on the game's script thread inside
    // its active script tick (checked above), where the VM calls handlers the same way.
    unsafe {
        let f: Handler = std::mem::transmute::<usize, Handler>(handler);
        // A resource's call is the client's own: a hook on the native must not take it for a
        // game script's.
        let _own = crate::native_invoker::OwnCall::enter();
        f(&mut ctx);
    }
    let string = if want_string {
        read_c_string(ret.0[0] as usize)
    } else {
        None
    };
    Ok(NativeResult {
        ret: ret.0,
        outs: out_regions.iter().map(|&r| arena.read_out(r)).collect(),
        string,
    })
}

#[repr(C, align(16))]
#[derive(Default)]
struct Slot16Ret([u64; 4]);

fn read_c_string(addr: usize) -> Option<String> {
    let mem = crate::process_mem::SelfProcessMemory::new();
    read_c_string_from(&mem, addr)
}

/// Reads a NUL-terminated UTF-8 string from `mem` at `addr`, clamping each chunk to the current
/// 4 KiB page boundary so a valid string terminating near an unmapped next page succeeds cleanly.
fn read_c_string_from<M: ProcessMemory>(mem: &M, addr: usize) -> Option<String> {
    if !(MIN_USER_ADDR..=MAX_USER_ADDR).contains(&addr) {
        return None;
    }
    let mut buf = [0u8; MAX_RESULT_STRING];
    let mut len = 0;
    while len < MAX_RESULT_STRING {
        let cur_addr = addr.checked_add(len)?;
        let page_rem = 4096 - (cur_addr & 0xFFF);
        let chunk = (MAX_RESULT_STRING - len).min(64).min(page_rem);
        if !mem.read_bytes(cur_addr, &mut buf[len..len + chunk]) {
            break;
        }
        if let Some(nul) = buf[len..len + chunk].iter().position(|&b| b == 0) {
            return Some(String::from_utf8_lossy(&buf[..len + nul]).into_owned());
        }
        len += chunk;
    }
    (len > 0).then(|| String::from_utf8_lossy(&buf[..len]).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process_mem::FakeMemory;

    #[test]
    fn p1_3_invoke_slot_buffers_are_16_byte_aligned() {
        assert_eq!(std::mem::align_of::<AlignedArgSlots>(), 16);
        assert_eq!(std::mem::align_of::<Slot16Ret>(), 16);
        let slots = AlignedArgSlots::default();
        assert_eq!((slots.0.as_ptr() as usize) % 16, 0);
    }

    #[test]
    fn natives_refuse_outside_script_tick_or_when_inactive() {
        let err = invoke(0x1111, &[], false, 1).unwrap_err();
        assert!(err.contains("script tick"), "{err}");

        let _scope = ScriptTickScope::enter(true);
        if !crate::native_invoker::is_active() {
            let err = invoke(0x1111, &[], false, 1).unwrap_err();
            assert!(err.contains("inactive"), "{err}");
        }
    }

    #[test]
    fn p2_1_read_c_string_succeeds_across_end_of_mapped_page() {
        let mut mem = FakeMemory::new();
        // Place "hello\0" right at the end of a 4 KiB page (`0x2000_0FFA..=0x2000_0FFF`), leaving
        // the next page (`0x2000_1000..`) completely unmapped!
        let addr = 0x2000_0FFAusize;
        mem.write_bytes(addr, b"hello\0");
        assert_eq!(read_c_string_from(&mem, addr).as_deref(), Some("hello"));
    }
}
