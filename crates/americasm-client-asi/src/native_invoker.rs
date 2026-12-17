//! Clean-room RAGE9 Script-VM Native Dispatch Hook & Bounded Script-Thread Native Invoker.
//!
//! Hooks the AOB-resolved `script_vm_native_dispatch_site` (`lea rcx, [rsp+0xa8]; vzeroupper;
//! call r15`) using `americasm_hook::EntryDetour::install_safe` (W^X trampoline, zero RWX,
//! `ffi_guard` panic-protected) to drain bounded native invocations on the game's live script
//! thread with handler-prologue hash verification.
//!
//! Strictly SP-dormant: installs zero hooks and rejects enqueues when `mp_enabled == false`.

#![deny(unsafe_op_in_unsafe_fn)]

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use crate::process_mem::{MAX_USER_ADDR, MIN_USER_ADDR, ProcessMemory, SelfProcessMemory};

/// Maximum queued native calls waiting for the next script-VM dispatch tick.
pub const MAX_QUEUED_NATIVES: usize = 64;

/// Maximum queued native calls executed per single script-VM dispatch callback
/// to keep frame time strictly bounded.
pub const MAX_DRAIN_PER_TICK: usize = 16;

/// Maximum 64-bit argument slots supported per queued native call.
pub const MAX_NATIVE_ARGS: usize = 16;

/// Maximum 64-bit argument slots supported per synchronous native call (supports multi-GUID/Vec3 natives).
pub const MAX_SYNC_NATIVE_ARGS: usize = 24;

/// Maximum `.pdata` `RUNTIME_FUNCTION` entries scanned during boot native indexing.
pub const MAX_PDATA_ENTRIES: usize = 512_000;

/// Number of prologue bytes inspected when verifying a single queued native handler's prologue.
pub const NATIVE_PROLOGUE_SCAN_LEN: usize = 48;

/// Maximum per-function body bytes scanned when indexing RAGE9 native handlers from `.pdata`.
/// Real RAGE9 handlers place their negative-argc hash branch (`48 B9 <imm64> 48 89 08`) after the
/// fast path (often at `+47..+200+`); each scan is strictly clamped to `(end_rva - begin_rva).min(0x200)`.
pub const MAX_NATIVE_BODY_SCAN_LEN: usize = 0x200;

/// Minimum function length (in bytes) required to qualify as a RAGE9 native handler stub
/// (matches live-verified `b99f876b` handler layout and rejects tiny non-handler stubs).
pub const MIN_NATIVE_HANDLER_LEN: usize = 0x20;

/// PE section header flag `IMAGE_SCN_MEM_EXECUTE`.
const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;

/// 16-byte aligned return buffer (`4 × u64 = 32 bytes`) passed as `NativeCallContext::return_value`
/// so SSE/AVX `movaps`/`vmovaps` 16-byte stores from RAGE9 native handlers can never `#GP` fault.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AlignedRetBuf(pub [u64; 4]);

/// 16-byte aligned argument buffer for [`QueuedNativeCall`] so SSE/AVX `movaps` reads from
/// `NativeCallContext::args` can never `#GP` fault.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AlignedQueuedArgs(pub [u64; MAX_NATIVE_ARGS]);

const _: () = assert!(std::mem::align_of::<AlignedRetBuf>() == 16);
const _: () = assert!(std::mem::align_of::<AlignedQueuedArgs>() == 16);

/// RAGE9 `scrNativeCallContext` passed in `RCX` to every native handler.
///
/// Laid out as the script VM builds it on b99f876b, just before `script_vm_native_dispatch_site`
/// (rva 0x3de7425..0x3de7468, the context at `[rsp+0xa8]`): the argument pointer at +0x00 (the
/// VM stack top minus `argc * 8`), the return pointer at +0x08 (the stack top, or null when the
/// native returns nothing), the argument count at +0x10 and the return count at +0x14. A game
/// test with this layout called `REQUEST_MODEL` with a model name and the model loaded.
#[repr(C, align(16))]
#[derive(Debug)]
pub struct NativeCallContext {
    pub args: *const u64,
    pub return_value: *mut u64,
    pub arg_count: u32,
    pub return_count: u32,
    pub scratch_ptrs: [usize; 4],
    pub scratch_vecs: [[f32; 4]; 4],
}

const _: () = assert!(std::mem::align_of::<NativeCallContext>() == 16);
const _: () = assert!(std::mem::offset_of!(NativeCallContext, args) == 0x00);
const _: () = assert!(std::mem::offset_of!(NativeCallContext, return_value) == 0x08);
const _: () = assert!(std::mem::offset_of!(NativeCallContext, arg_count) == 0x10);
const _: () = assert!(std::mem::offset_of!(NativeCallContext, return_count) == 0x14);

/// Outcome stored in a queued native call's completion slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativeCallOutcome {
    /// Native handler executed cleanly; contains the 3-slot (24-byte) return buffer.
    Ok([u64; 3]),
    /// Handler prologue hash did not match `expected_hash`; handler was NOT called.
    HashMismatch { expected: u64, actual: Option<u64> },
    /// Handler address failed pointer sanity validation.
    InvalidHandler,
    /// Bounded queue was at capacity (`MAX_QUEUED_NATIVES`).
    QueueFull,
    /// Native invoker is inactive (SP-dormant or detached).
    Inactive,
}

/// Shared completion handle returned by [`NativeCallQueue::enqueue_native`].
pub type NativeCallResultHandle = Arc<Mutex<Option<NativeCallOutcome>>>;

/// Single queued native invocation destined for execution on the game's script thread.
#[derive(Clone, Debug)]
pub struct QueuedNativeCall {
    pub handler_addr: usize,
    pub expected_hash: Option<u64>,
    pub args: AlignedQueuedArgs,
    pub arg_count: usize,
    pub result_slot: NativeCallResultHandle,
}

/// Extracts a RAGE9 native handler's 64-bit hash strictly matching the canonical stub sequence
/// `mov rcx, imm64; mov [rax], rcx` (`48 B9 <imm64> 48 89 08`) inside a bounded function body
/// slice (clamped to [`MAX_NATIVE_BODY_SCAN_LEN`]). Used by the `.pdata` boot indexer to avoid
/// false positives on ordinary functions that merely load a 64-bit immediate into `rcx`.
pub fn extract_strict_native_stub_hash_bytes(code: &[u8]) -> Option<u64> {
    let limit = code.len().min(MAX_NATIVE_BODY_SCAN_LEN);
    for win in code[..limit].windows(13) {
        if win[0] == 0x48
            && win[1] == 0xB9
            && win[10] == 0x48
            && win[11] == 0x89
            && win[12] == 0x08
        {
            let mut raw = [0u8; 8];
            raw.copy_from_slice(&win[2..10]);
            let hash = u64::from_le_bytes(raw);
            if hash != 0 {
                return Some(hash);
            }
        }
    }
    None
}

/// Extracts a RAGE9 native handler's 64-bit hash from its x86-64 prologue via [`ProcessMemory`].
///
/// Looks first for the canonical `mov rcx, imm64; mov [rax], rcx` (`48 B9 <imm64> 48 89 08`)
/// sequence, then falls back to any `mov rcx, imm64` (`48 B9 <imm64>`) within the first
/// [`NATIVE_PROLOGUE_SCAN_LEN`] bytes.
pub fn extract_handler_prologue_hash<M: ProcessMemory>(
    mem: &M,
    handler_addr: usize,
) -> Option<u64> {
    let bytes = mem.read_array::<NATIVE_PROLOGUE_SCAN_LEN>(handler_addr)?;

    // Pass 1: exact `mov rcx, imm64; mov [rax], rcx` (`48 B9 <8B> 48 89 08`).
    if let Some(hash) = extract_strict_native_stub_hash_bytes(&bytes) {
        return Some(hash);
    }

    // Pass 2: general `mov rcx, imm64` (`48 B9 <8B>`).
    for win in bytes.windows(10) {
        if win[0] == 0x48 && win[1] == 0xB9 {
            let mut raw = [0u8; 8];
            raw.copy_from_slice(&win[2..10]);
            return Some(u64::from_le_bytes(raw));
        }
    }

    None
}

// =============================================================================
// RAGE9 16-Byte GUID Handle, 16-Byte Vec3 & Zero-Alloc Synchronous Arg Builder
// =============================================================================

/// RAGE9 16-byte entity/request GUID handle (`[u64; 2]`), pushed as 2 × 64-bit native slots.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct NativeGuid(pub [u64; 2]);

impl NativeGuid {
    /// Null / empty entity GUID (`[0, 0]`).
    pub const NULL: Self = Self([0, 0]);

    #[inline]
    pub const fn new(lo: u64, hi: u64) -> Self {
        Self([lo, hi])
    }

    /// Wraps a 32-bit RAGE9 ECS entity handle (`[entity + 0x9C]`) into a 16-byte [`NativeGuid`].
    #[inline]
    pub const fn from_entity_handle(handle: u32) -> Self {
        Self([handle as u64, 0])
    }

    #[inline]
    pub const fn is_null(self) -> bool {
        self.0[0] == 0 && self.0[1] == 0
    }
}

/// RAGE9 16-byte padded 3D vector (`{ x, y, z, pad }`), marshaled across 2 × 64-bit native slots.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct NativeVec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

impl NativeVec3 {
    #[inline]
    pub const fn new(x: f32, y: f32, z: f32) -> Self {
        Self { x, y, z }
    }

    /// Packs `{ x, y, z, 0.0 }` into two little-endian 64-bit native stack slots,
    /// sanitizing non-finite (`NaN`/`Inf`) components to `0.0`.
    #[inline]
    pub fn to_slots(self) -> (u64, u64) {
        let sx = if self.x.is_finite() { self.x } else { 0.0 };
        let sy = if self.y.is_finite() { self.y } else { 0.0 };
        let sz = if self.z.is_finite() { self.z } else { 0.0 };
        let lo = u64::from(sx.to_bits()) | (u64::from(sy.to_bits()) << 32);
        let hi = u64::from(sz.to_bits());
        (lo, hi)
    }

    /// Unpacks two little-endian 64-bit native slots back into a [`NativeVec3`].
    #[inline]
    pub fn from_slots(lo: u64, hi: u64) -> Self {
        Self {
            x: f32::from_bits(lo as u32),
            y: f32::from_bits((lo >> 32) as u32),
            z: f32::from_bits(hi as u32),
        }
    }
}

/// Zero-allocation, 16-byte-aligned stack argument buffer for synchronous RAGE9 native calls.
///
/// 16-byte alignment ensures aligned SSE/AVX loads (`movaps` / `vmovaps`) of 16-byte `GameRef`
/// GUIDs and `Vec3` arguments inside RAGE9 native handlers never fault.
#[repr(C, align(16))]
#[derive(Clone, Debug)]
pub struct NativeCallArgs {
    slots: [u64; MAX_SYNC_NATIVE_ARGS],
    len: usize,
    expected_returns: u32,
    overflowed: bool,
}

const _: () = assert!(std::mem::align_of::<NativeCallArgs>() == 16);
const _: () = assert!(std::mem::offset_of!(NativeCallArgs, slots) == 0);

impl Default for NativeCallArgs {
    fn default() -> Self {
        Self::new()
    }
}

impl NativeCallArgs {
    /// Creates an empty argument list expecting `0` return slots.
    #[inline]
    pub const fn new() -> Self {
        Self {
            slots: [0; MAX_SYNC_NATIVE_ARGS],
            len: 0,
            expected_returns: 0,
            overflowed: false,
        }
    }

    /// Creates an empty argument list expecting `return_slots` 64-bit return cells (`0..=3`).
    #[inline]
    pub const fn with_returns(return_slots: u32) -> Self {
        let clamped = if return_slots > 3 { 3 } else { return_slots };
        Self {
            slots: [0; MAX_SYNC_NATIVE_ARGS],
            len: 0,
            expected_returns: clamped,
            overflowed: false,
        }
    }

    /// Number of 64-bit slots pushed so far.
    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when zero argument slots have been pushed.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns `true` if any `push_*` call exceeded [`MAX_SYNC_NATIVE_ARGS`].
    #[inline]
    pub const fn is_overflowed(&self) -> bool {
        self.overflowed
    }

    /// Expected 64-bit return slot count (`0..=3`).
    #[inline]
    pub const fn expected_returns(&self) -> u32 {
        self.expected_returns
    }

    /// Borrowed view of the populated 64-bit argument slots.
    #[inline]
    pub fn as_slice(&self) -> &[u64] {
        &self.slots[..self.len]
    }

    #[inline]
    pub fn push_u64(&mut self, value: u64) -> &mut Self {
        if self.len < MAX_SYNC_NATIVE_ARGS {
            self.slots[self.len] = value;
            self.len += 1;
        } else {
            self.overflowed = true;
        }
        self
    }

    #[inline]
    pub fn push_u32(&mut self, value: u32) -> &mut Self {
        self.push_u64(u64::from(value))
    }

    #[inline]
    pub fn push_i32(&mut self, value: i32) -> &mut Self {
        self.push_u64(u64::from(value as u32))
    }

    #[inline]
    pub fn push_bool(&mut self, value: bool) -> &mut Self {
        self.push_u64(u64::from(u8::from(value)))
    }

    #[inline]
    pub fn push_f32(&mut self, value: f32) -> &mut Self {
        let safe = if value.is_finite() { value } else { 0.0 };
        self.push_u64(u64::from(safe.to_bits()))
    }

    /// Pushes a heading angle in **radians** (RAGE9 native convention).
    #[inline]
    pub fn push_heading_rad(&mut self, radians: f32) -> &mut Self {
        self.push_f32(radians)
    }

    /// Pushes a 16-byte RAGE9 entity/request GUID as two consecutive 64-bit slots.
    #[inline]
    pub fn push_guid(&mut self, guid: NativeGuid) -> &mut Self {
        self.push_u64(guid.0[0]).push_u64(guid.0[1])
    }

    /// Pushes a 16-byte RAGE9 `Vec3` (`{ x, y, z, pad }`) as two consecutive 64-bit slots.
    #[inline]
    pub fn push_vec3(&mut self, v: NativeVec3) -> &mut Self {
        let (lo, hi) = v.to_slots();
        self.push_u64(lo).push_u64(hi)
    }

    #[inline]
    pub fn push_ptr(&mut self, ptr: usize) -> &mut Self {
        self.push_u64(ptr as u64)
    }
}

/// Typed 3-slot (24-byte) return value produced by a synchronous RAGE9 native invocation.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct NativeReturnValue(pub [u64; 3]);

impl NativeReturnValue {
    #[inline]
    pub const fn as_u64(self) -> u64 {
        self.0[0]
    }

    #[inline]
    pub const fn as_u32(self) -> u32 {
        self.0[0] as u32
    }

    #[inline]
    pub const fn as_i32(self) -> i32 {
        self.0[0] as i32
    }

    #[inline]
    pub const fn as_bool(self) -> bool {
        (self.0[0] & 0xFF) != 0
    }

    #[inline]
    pub fn as_f32(self) -> f32 {
        f32::from_bits(self.0[0] as u32)
    }

    #[inline]
    pub const fn as_guid(self) -> NativeGuid {
        NativeGuid([self.0[0], self.0[1]])
    }

    #[inline]
    pub fn as_vec3(self) -> NativeVec3 {
        NativeVec3::from_slots(self.0[0], self.0[1])
    }
}

// =============================================================================
// PE32+ `.pdata` (`RUNTIME_FUNCTION`) Boot Synchronous Native Indexer
// =============================================================================

/// Read-only boot index mapping 64-bit RAGE9 native hashes -> handler entry addresses.
///
/// Built once per attach by scanning the mapped title PE32+ `.pdata` (`RUNTIME_FUNCTION`) table
/// for handler prologues embedding `48 B9 <imm64> 48 89 08` — 100% build/fork independent with
/// zero hardcoded RVAs and zero reliance on `scrNativeRegistrationTable`.
#[derive(Clone, Debug, Default)]
pub struct NativeIndex {
    handlers: HashMap<u64, usize>,
    image_base: usize,
    pdata_entries_scanned: usize,
    ambiguous_count: usize,
}

impl NativeIndex {
    /// Builds a [`NativeIndex`] from an explicit `(hash -> handler_addr)` map (useful in tests).
    pub fn from_map(image_base: usize, handlers: HashMap<u64, usize>) -> Self {
        Self {
            pdata_entries_scanned: handlers.len(),
            handlers,
            image_base,
            ambiguous_count: 0,
        }
    }

    /// Resolves a 64-bit native hash to its absolute handler address.
    #[inline]
    pub fn get(&self, hash: u64) -> Option<usize> {
        self.handlers.get(&hash).copied()
    }

    /// The native whose handler starts closest at or below `addr`, and how far below: for
    /// naming the native a return address on the stack belongs to.
    pub fn handler_below(&self, addr: usize) -> Option<(u64, usize)> {
        self.handlers
            .iter()
            .filter(|(_, h)| **h <= addr)
            .min_by_key(|(_, h)| addr - **h)
            .map(|(hash, h)| (*hash, addr - *h))
    }

    /// The functions the native handlers call or jump to, sorted by address, each with the one
    /// native that reaches it: the command behind a native, for naming a return address that
    /// lies in the command and not in the handler. `read` gives the first bytes of a handler.
    /// A function more than one handler reaches is a shared helper and is left out.
    pub fn command_entries(
        &self,
        read: impl Fn(usize) -> Option<[u8; HANDLER_SCAN]>,
    ) -> Vec<(usize, u64)> {
        let image = self.image_base..self.image_base.saturating_add(IMAGE_SPAN);
        // Target -> the native that reaches it, and whether a second native does too.
        let mut seen: HashMap<usize, (u64, bool)> = HashMap::new();
        for (&hash, &handler) in &self.handlers {
            let Some(code) = read(handler) else {
                continue;
            };
            for target in call_targets(handler, &code, &image) {
                let e = seen.entry(target).or_insert((hash, false));
                e.1 |= e.0 != hash;
            }
        }
        let mut out: Vec<(usize, u64)> = seen
            .into_iter()
            .filter(|(_, (_, shared))| !shared)
            .map(|(target, (hash, _))| (target, hash))
            .collect();
        out.sort_unstable();
        out
    }

    /// Every indexed native hash, sorted.
    pub fn hashes(&self) -> Vec<u64> {
        let mut out: Vec<u64> = self.handlers.keys().copied().collect();
        out.sort_unstable();
        out
    }

    /// Number of indexed RAGE9 native handlers.
    #[inline]
    pub fn len(&self) -> usize {
        self.handlers.len()
    }

    /// Returns `true` when no handlers were indexed.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }

    /// Base address of the title PE image this index was scanned from.
    #[inline]
    pub fn image_base(&self) -> usize {
        self.image_base
    }

    /// Total `.pdata` `RUNTIME_FUNCTION` records inspected during boot scan.
    #[inline]
    pub fn pdata_entries_scanned(&self) -> usize {
        self.pdata_entries_scanned
    }

    /// Number of distinct hashes excluded because more than one executable `.pdata` function
    /// emitted the exact same hash stub.
    #[inline]
    pub fn ambiguous_count(&self) -> usize {
        self.ambiguous_count
    }
}

/// Locates the PE32+ `.pdata` (Exception Directory #3) `(rva, size)` inside `mem` at `image_base`.
/// Falls back to scanning section headers for a `.pdata` section if Data Directory #3 is zeroed.
fn locate_pe32plus_pdata<M: ProcessMemory>(
    mem: &M,
    image_base: usize,
    image_size: usize,
) -> Option<(usize, usize)> {
    if image_size < 0x100 {
        return None;
    }
    let dos_magic = mem.read_u16(image_base)?;
    if dos_magic != 0x5A4D {
        return None;
    }
    let e_lfanew = mem.read_u32(image_base.checked_add(0x3C)?)? as usize;
    if e_lfanew.checked_add(0x108)? > image_size {
        return None;
    }
    let nt = image_base.checked_add(e_lfanew)?;
    if mem.read_u32(nt)? != 0x0000_4550 {
        return None;
    }
    let num_sections = usize::from(mem.read_u16(nt.checked_add(6)?)?);
    let opt_size = usize::from(mem.read_u16(nt.checked_add(20)?)?);
    let opt = nt.checked_add(24)?;
    // PE32+ optional header magic is 0x020B.
    if opt_size < 0x90 || mem.read_u16(opt)? != 0x020B {
        return None;
    }
    let num_dirs = mem.read_u32(opt.checked_add(0x6C)?)? as usize;
    if num_dirs >= 4 {
        // Data Directory #3 (IMAGE_DIRECTORY_ENTRY_EXCEPTION) sits at optional header + 0x70 + 3*8.
        let dir_off = opt.checked_add(0x70 + 3 * 8)?;
        let pdata_rva = mem.read_u32(dir_off)? as usize;
        let pdata_size = mem.read_u32(dir_off.checked_add(4)?)? as usize;
        if pdata_rva != 0
            && pdata_size >= 12
            && pdata_rva.checked_add(pdata_size)? <= image_size
        {
            return Some((pdata_rva, pdata_size));
        }
    }

    // Fallback: search section headers for `.pdata`.
    let sections_base = opt.checked_add(opt_size)?;
    let capped_sections = num_sections.min(96);
    for i in 0..capped_sections {
        let sh = sections_base.checked_add(i.checked_mul(40)?)?;
        if sh.checked_sub(image_base)?.checked_add(40)? > image_size {
            break;
        }
        let name = mem.read_array::<8>(sh)?;
        if &name[..6] == b".pdata" && (name[6] == 0 || name[6] == b' ') {
            let vsize = mem.read_u32(sh.checked_add(8)?)? as usize;
            let vrva = mem.read_u32(sh.checked_add(12)?)? as usize;
            let raw_size = mem.read_u32(sh.checked_add(16)?)? as usize;
            let size = if vsize != 0 { vsize } else { raw_size };
            if vrva != 0 && size >= 12 && vrva.checked_add(size)? <= image_size {
                return Some((vrva, size));
            }
        }
    }
    None
}

/// Returns every executable PE32+ section (`IMAGE_SCN_MEM_EXECUTE`) as `[start_rva, end_rva)`.
fn locate_pe32plus_exec_sections<M: ProcessMemory>(
    mem: &M,
    image_base: usize,
    image_size: usize,
) -> Option<Vec<(usize, usize)>> {
    if image_size < 0x100 {
        return None;
    }
    let e_lfanew = mem.read_u32(image_base.checked_add(0x3C)?)? as usize;
    let nt = image_base.checked_add(e_lfanew)?;
    if mem.read_u32(nt)? != 0x0000_4550 {
        return None;
    }
    let num_sections = mem.read_u16(nt.checked_add(6)?)? as usize;
    let opt_size = mem.read_u16(nt.checked_add(20)?)? as usize;
    let opt = nt.checked_add(24)?;
    if mem.read_u16(opt)? != 0x020B {
        return None;
    }
    let sections_base = opt.checked_add(opt_size)?;
    let mut exec = Vec::new();
    for i in 0..num_sections.min(96) {
        let sh = sections_base.checked_add(i.checked_mul(40)?)?;
        if sh.checked_sub(image_base)?.checked_add(40)? > image_size {
            break;
        }
        let vsize = mem.read_u32(sh.checked_add(8)?)? as usize;
        let rva = mem.read_u32(sh.checked_add(12)?)? as usize;
        let raw_size = mem.read_u32(sh.checked_add(16)?)? as usize;
        let chars = mem.read_u32(sh.checked_add(36)?)?;
        let size = if vsize != 0 { vsize } else { raw_size };
        if (chars & IMAGE_SCN_MEM_EXECUTE) != 0 && size > 0 {
            let end = rva.saturating_add(size).min(image_size);
            if rva < end {
                exec.push((rva, end));
            }
        }
    }
    Some(exec)
}

/// Scans the mapped PE32+ `.pdata` (`RUNTIME_FUNCTION`) table once at boot via [`ProcessMemory`],
/// indexing every RAGE9 native handler stub (`48 B9 <imm64> 48 89 08`) inside executable PE
/// sections (`IMAGE_SCN_MEM_EXECUTE`) into a read-only [`NativeIndex`].
///
/// Any hash claimed by more than one distinct function address is excluded as ambiguous so
/// colliding hashes can never invoke the wrong function.
///
/// Bulk-reads `.pdata` and `.text` in bounded chunks to avoid per-entry kernel syscall stalls,
/// and strictly clamps each function's scan window to `(end_rva - begin_rva).min(0x200)` with
/// `begin_rva + scan_len <= image_size` so short helpers can never bleed into adjacent natives.
pub fn scan_pe_pdata_natives<M: ProcessMemory>(
    mem: &M,
    image_base: usize,
    image_size: usize,
) -> NativeIndex {
    let Some((pdata_rva, pdata_size)) = locate_pe32plus_pdata(mem, image_base, image_size) else {
        return NativeIndex {
            handlers: HashMap::new(),
            image_base,
            pdata_entries_scanned: 0,
            ambiguous_count: 0,
        };
    };
    let exec_sections = locate_pe32plus_exec_sections(mem, image_base, image_size).unwrap_or_default();
    if exec_sections.is_empty() {
        return NativeIndex {
            handlers: HashMap::new(),
            image_base,
            pdata_entries_scanned: 0,
            ambiguous_count: 0,
        };
    }

    let total_entries = pdata_size / 12;
    if total_entries > MAX_PDATA_ENTRIES {
        crate::diag_log::log(
            "native_invoker",
            &format!(
                "pdata_truncated total_entries={total_entries} cap={MAX_PDATA_ENTRIES}"
            ),
        );
    }
    let entry_count = total_entries.min(MAX_PDATA_ENTRIES);
    let mut seen: HashMap<u64, Option<usize>> = HashMap::with_capacity(8_192.min(entry_count));
    let Some(table_addr) = image_base.checked_add(pdata_rva) else {
        return NativeIndex {
            handlers: HashMap::new(),
            image_base,
            pdata_entries_scanned: 0,
            ambiguous_count: 0,
        };
    };

    // Bulk-read `.pdata` in 48 KiB (4096-entry) chunks and `.text` via a 64 KiB sliding window so
    // boot indexing performs ~1-2k bulk reads instead of ~1M per-entry syscalls.
    const PDATA_CHUNK_ENTRIES: usize = 4096;
    const CODE_WINDOW_BYTES: usize = 64 * 1024;
    let mut pdata_chunk = vec![0u8; PDATA_CHUNK_ENTRIES * 12];
    let mut code_window = vec![0u8; CODE_WINDOW_BYTES];
    let mut win_rva: usize = 0;
    let mut win_len: usize = 0;
    let mut exact_buf = [0u8; MAX_NATIVE_BODY_SCAN_LEN];

    let mut idx = 0usize;
    let mut scanned = 0usize;
    while idx < entry_count {
        let batch_entries = (entry_count - idx).min(PDATA_CHUNK_ENTRIES);
        let batch_bytes = batch_entries * 12;
        let Some(chunk_addr) = table_addr.checked_add(idx * 12) else {
            break;
        };

        let bulk_ok = mem.read_bytes(chunk_addr, &mut pdata_chunk[..batch_bytes]);
        for j in 0..batch_entries {
            let rec: [u8; 12] = if bulk_ok {
                let off = j * 12;
                let mut r = [0u8; 12];
                r.copy_from_slice(&pdata_chunk[off..off + 12]);
                r
            } else {
                let Some(rec_addr) = chunk_addr.checked_add(j * 12) else {
                    break;
                };
                let Some(r) = mem.read_array::<12>(rec_addr) else {
                    continue;
                };
                r
            };
            scanned += 1;

            let begin_rva = u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]) as usize;
            let end_rva = u32::from_le_bytes([rec[4], rec[5], rec[6], rec[7]]) as usize;
            if begin_rva == 0 || end_rva <= begin_rva || end_rva > image_size {
                continue;
            }
            if !exec_sections
                .iter()
                .any(|&(sec_start, sec_end)| begin_rva >= sec_start && begin_rva < sec_end)
            {
                continue;
            }
            let fn_len = end_rva - begin_rva;
            if fn_len < MIN_NATIVE_HANDLER_LEN {
                continue;
            }
            let scan_len = fn_len.min(MAX_NATIVE_BODY_SCAN_LEN);
            let Some(scan_end) = begin_rva.checked_add(scan_len) else {
                continue;
            };
            if scan_end > image_size {
                continue;
            }
            let Some(fn_addr) = image_base.checked_add(begin_rva) else {
                continue;
            };

            let code_slice: Option<&[u8]> = if begin_rva >= win_rva
                && scan_end <= win_rva.saturating_add(win_len)
            {
                let rel = begin_rva - win_rva;
                Some(&code_window[rel..rel + scan_len])
            } else {
                let want = (image_size - begin_rva)
                    .min(CODE_WINDOW_BYTES)
                    .max(scan_len)
                    .min(CODE_WINDOW_BYTES);
                if mem.read_bytes(fn_addr, &mut code_window[..want]) {
                    win_rva = begin_rva;
                    win_len = want;
                    Some(&code_window[..scan_len])
                } else if mem.read_bytes(fn_addr, &mut exact_buf[..scan_len]) {
                    Some(&exact_buf[..scan_len])
                } else {
                    None
                }
            };

            if let Some(body) = code_slice
                && let Some(hash) = extract_strict_native_stub_hash_bytes(body)
            {
                match seen.get(&hash) {
                    None => {
                        seen.insert(hash, Some(fn_addr));
                    }
                    Some(Some(prev)) if *prev != fn_addr => {
                        seen.insert(hash, None);
                    }
                    _ => {}
                }
            }
        }
        idx += batch_entries;
    }

    let mut handlers = HashMap::with_capacity(seen.len());
    let mut ambiguous_count = 0usize;
    for (hash, addr) in seen {
        match addr {
            Some(a) => {
                handlers.insert(hash, a);
            }
            None => {
                ambiguous_count += 1;
            }
        }
    }

    NativeIndex {
        handlers,
        image_base,
        pdata_entries_scanned: scanned,
        ambiguous_count,
    }
}

/// Convenience slice-backed `.pdata` scanner for deterministic offline tests.
pub fn scan_pe_pdata_natives_slice(image: &[u8], image_base: usize) -> NativeIndex {
    struct SliceMem<'a> {
        base: usize,
        buf: &'a [u8],
    }
    impl ProcessMemory for SliceMem<'_> {
        fn read_bytes(&self, addr: usize, dst: &mut [u8]) -> bool {
            let Some(off) = addr.checked_sub(self.base) else {
                return false;
            };
            let Some(end) = off.checked_add(dst.len()) else {
                return false;
            };
            let Some(src) = self.buf.get(off..end) else {
                return false;
            };
            dst.copy_from_slice(src);
            true
        }
    }
    let mem = SliceMem {
        base: image_base,
        buf: image,
    };
    scan_pe_pdata_natives(&mem, image_base, image.len())
}

// =============================================================================
// Strictly Main-Script-Thread Synchronous Invoker (`invoke_sync`)
// =============================================================================

/// Failure modes returned by [`invoke_sync`] / [`invoke_sync_with`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SyncInvokeError {
    /// Invoker is inactive (SP-dormant or detached).
    Inactive,
    /// Main script thread ID has not been registered yet.
    MainThreadUnregistered,
    /// Caller attempted synchronous native invocation from an unauthorized worker thread.
    WrongThread { expected_tid: u32, actual_tid: u32 },
    /// Requested 64-bit native hash was not present in the boot `.pdata` index.
    UnknownHash(u64),
    /// Argument builder overflowed [`MAX_SYNC_NATIVE_ARGS`].
    ArgsOverflow,
    /// Resolved handler pointer failed user-mode sanity bounds.
    InvalidHandler,
}

/// Returns the current OS thread identifier (`GetCurrentThreadId` on Windows).
#[inline]
pub fn current_os_thread_id() -> u32 {
    #[cfg(windows)]
    {
        // SAFETY: `GetCurrentThreadId` has no preconditions or side effects.
        unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
    }
    #[cfg(not(windows))]
    {
        1
    }
}

/// Pure, unit-testable core of synchronous main-script-thread native invocation.
///
/// Strictly enforces:
/// 1. `active == true` (SP-dormant guard)
/// 2. `!args.is_overflowed()`
/// 3. `expected_tid != 0 && current_tid == expected_tid` (blocks arbitrary worker threads!)
/// 4. Hash resolution in `index` & handler pointer sanity check
pub fn invoke_sync_with<F>(
    hash: u64,
    args: &mut NativeCallArgs,
    index: &NativeIndex,
    active: bool,
    expected_tid: u32,
    current_tid: u32,
    exec_fn: F,
) -> Result<NativeReturnValue, SyncInvokeError>
where
    F: FnOnce(usize, &mut NativeCallContext),
{
    if !active {
        return Err(SyncInvokeError::Inactive);
    }
    if args.is_overflowed() {
        return Err(SyncInvokeError::ArgsOverflow);
    }
    if expected_tid == 0 {
        return Err(SyncInvokeError::MainThreadUnregistered);
    }
    if current_tid != expected_tid {
        return Err(SyncInvokeError::WrongThread {
            expected_tid,
            actual_tid: current_tid,
        });
    }
    let Some(handler_addr) = index.get(hash) else {
        return Err(SyncInvokeError::UnknownHash(hash));
    };
    if !is_plausible_handler_addr(handler_addr) {
        return Err(SyncInvokeError::InvalidHandler);
    }

    let mut ret_buf = AlignedRetBuf::default();
    let mut ctx = NativeCallContext {
        args: args.slots.as_ptr(),
        return_value: ret_buf.0.as_mut_ptr(),
        arg_count: args.len as u32,
        return_count: args.expected_returns,
        scratch_ptrs: [0; 4],
        scratch_vecs: [[0.0; 4]; 4],
    };
    {
        // Every caller's handler call is the client's own, whatever closure makes it.
        let _own = OwnCall::enter();
        exec_fn(handler_addr, &mut ctx);
    }
    Ok(NativeReturnValue([ret_buf.0[0], ret_buf.0[1], ret_buf.0[2]]))
}

/// Verifies that `handler_addr`'s prologue embeds `expected_hash` via [`ProcessMemory`].
#[inline]
pub fn verify_handler_prologue_hash<M: ProcessMemory>(
    mem: &M,
    handler_addr: usize,
    expected_hash: u64,
) -> bool {
    extract_handler_prologue_hash(mem, handler_addr) == Some(expected_hash)
}

#[inline]
fn is_plausible_handler_addr(addr: usize) -> bool {
    (MIN_USER_ADDR..=MAX_USER_ADDR).contains(&addr)
}

/// Bounded FIFO queue for script-thread native invocations.
///
/// Separated from the global singleton so unit tests can exercise queuing, bounds,
/// prologue-hash verification, SP dormancy, and execution deterministically.
#[derive(Debug, Default)]
pub struct NativeCallQueue {
    queue: VecDeque<QueuedNativeCall>,
}

impl NativeCallQueue {
    /// Creates an empty native call queue.
    pub fn new() -> Self {
        Self {
            queue: VecDeque::with_capacity(MAX_QUEUED_NATIVES),
        }
    }

    /// Number of pending calls currently queued.
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Returns `true` when no native calls are queued.
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Clears all pending calls, completing them with [`NativeCallOutcome::Inactive`].
    pub fn clear_with_inactive(&mut self) {
        while let Some(item) = self.queue.pop_front() {
            if let Ok(mut slot) = item.result_slot.lock() {
                *slot = Some(NativeCallOutcome::Inactive);
            }
        }
    }

    /// Enqueues a native call when `active == true` and capacity permits.
    pub fn enqueue_native(
        &mut self,
        active: bool,
        handler_addr: usize,
        expected_hash: Option<u64>,
        args: &[u64],
    ) -> Result<NativeCallResultHandle, NativeCallOutcome> {
        if !active {
            return Err(NativeCallOutcome::Inactive);
        }
        if !is_plausible_handler_addr(handler_addr) || args.len() > MAX_NATIVE_ARGS {
            return Err(NativeCallOutcome::InvalidHandler);
        }
        if self.queue.len() >= MAX_QUEUED_NATIVES {
            return Err(NativeCallOutcome::QueueFull);
        }

        let mut arg_buf = AlignedQueuedArgs::default();
        arg_buf.0[..args.len()].copy_from_slice(args);
        let result_slot = Arc::new(Mutex::new(None));
        self.queue.push_back(QueuedNativeCall {
            handler_addr,
            expected_hash,
            args: arg_buf,
            arg_count: args.len(),
            result_slot: Arc::clone(&result_slot),
        });
        Ok(result_slot)
    }

    /// Drains up to `max_calls` queued entries, verifying each handler's prologue hash via `mem`
    /// (when `expected_hash` is `Some`) before invoking `exec_fn`.
    ///
    /// Returns the number of calls actually executed (excluding hash mismatches / invalid entries).
    pub fn drain_with<M, F>(
        &mut self,
        active: bool,
        max_calls: usize,
        mem: &M,
        mut exec_fn: F,
    ) -> usize
    where
        M: ProcessMemory,
        F: FnMut(usize, &mut NativeCallContext),
    {
        if !active || max_calls == 0 {
            return 0;
        }
        let mut executed = 0usize;
        let limit = max_calls.min(MAX_DRAIN_PER_TICK);
        for _ in 0..limit {
            let Some(item) = self.queue.pop_front() else {
                break;
            };
            if !is_plausible_handler_addr(item.handler_addr) {
                if let Ok(mut slot) = item.result_slot.lock() {
                    *slot = Some(NativeCallOutcome::InvalidHandler);
                }
                continue;
            }
            if let Some(expected) = item.expected_hash {
                let actual = extract_handler_prologue_hash(mem, item.handler_addr);
                if actual != Some(expected) {
                    if let Ok(mut slot) = item.result_slot.lock() {
                        *slot = Some(NativeCallOutcome::HashMismatch { expected, actual });
                    }
                    continue;
                }
            }

            let mut ret_buf = AlignedRetBuf::default();
            let mut ctx = NativeCallContext {
                args: item.args.0.as_ptr(),
                return_value: ret_buf.0.as_mut_ptr(),
                arg_count: item.arg_count as u32,
                return_count: 0,
                scratch_ptrs: [0; 4],
                scratch_vecs: [[0.0; 4]; 4],
            };
            {
                let _own = OwnCall::enter();
                exec_fn(item.handler_addr, &mut ctx);
            }
            executed += 1;
            if let Ok(mut slot) = item.result_slot.lock() {
                *slot = Some(NativeCallOutcome::Ok([
                    ret_buf.0[0],
                    ret_buf.0[1],
                    ret_buf.0[2],
                ]));
            }
        }
        executed
    }
}

static NATIVE_INVOKER_ACTIVE: AtomicBool = AtomicBool::new(false);
static NATIVE_QUEUE_PENDING: AtomicUsize = AtomicUsize::new(0);
static NATIVE_DISPATCH_HITS: AtomicU64 = AtomicU64::new(0);
static NATIVE_EXECUTED_COUNT: AtomicU64 = AtomicU64::new(0);
static SCRIPT_MAIN_TID: AtomicU32 = AtomicU32::new(0);
static GLOBAL_NATIVE_QUEUE: OnceLock<Mutex<NativeCallQueue>> = OnceLock::new();
static GLOBAL_NATIVE_INDEX: OnceLock<RwLock<Option<Arc<NativeIndex>>>> = OnceLock::new();

fn global_queue() -> &'static Mutex<NativeCallQueue> {
    GLOBAL_NATIVE_QUEUE.get_or_init(|| Mutex::new(NativeCallQueue::new()))
}

fn global_index_cell() -> &'static RwLock<Option<Arc<NativeIndex>>> {
    GLOBAL_NATIVE_INDEX.get_or_init(|| RwLock::new(None))
}

/// Registers the OS thread ID permitted to execute [`invoke_sync`] calls.
pub fn register_script_main_thread(tid: u32) {
    SCRIPT_MAIN_TID.store(tid, Ordering::Release);
}

/// Registers the calling OS thread as the main script thread and returns its TID.
pub fn register_current_as_script_main_thread() -> u32 {
    let tid = current_os_thread_id();
    register_script_main_thread(tid);
    tid
}

/// Clears the registered main script thread ID (called on detach/uninstall).
pub fn clear_script_main_thread() {
    SCRIPT_MAIN_TID.store(0, Ordering::Release);
}

/// Returns the currently registered main script thread OS TID (`0` if unregistered).
#[inline]
pub fn script_main_thread_id() -> u32 {
    SCRIPT_MAIN_TID.load(Ordering::Acquire)
}

/// Returns `true` when the calling thread matches the registered main script thread.
#[inline]
pub fn is_on_script_main_thread() -> bool {
    let expected = script_main_thread_id();
    expected != 0 && current_os_thread_id() == expected
}

/// Scans the mapped PE32+ `.pdata` table at `[image_base, image_base + image_size)` once at boot
/// and installs the resulting read-only [`NativeIndex`]. Returns the number of indexed handlers.
pub fn index_title_natives(image_base: usize, image_size: usize) -> usize {
    let mem = SelfProcessMemory::new();
    let idx = scan_pe_pdata_natives(&mem, image_base, image_size);
    let count = idx.len();
    let entries = idx.pdata_entries_scanned();
    let ambiguous = idx.ambiguous_count();
    if let Ok(mut guard) = global_index_cell().write() {
        *guard = Some(Arc::new(idx));
    }
    crate::diag_log::log(
        "native_invoker",
        &format!(
            "pdata_index base=0x{image_base:x} size=0x{image_size:x} pdata_entries={entries} natives_indexed={count} ambiguous={ambiguous}"
        ),
    );
    count
}

/// Returns the number of RAGE9 native handlers currently indexed in the global boot table.
pub fn native_index_len() -> usize {
    global_index_cell()
        .read()
        .ok()
        .and_then(|g| g.as_ref().map(|idx| idx.len()))
        .unwrap_or(0)
}

/// How many bytes of a native handler [`NativeIndex::command_entries`] reads.
pub const HANDLER_SCAN: usize = 0x60;
/// The title image is taken to end within this many bytes of its base.
const IMAGE_SPAN: usize = 0x2000_0000;

/// Where the `call rel32` and `jmp rel32` instructions in `code` (which starts at `at`) lead,
/// kept when inside `image`. Bytes are not decoded as instructions, so a stray match is
/// possible; a target outside the image is never kept.
pub fn call_targets(at: usize, code: &[u8], image: &std::ops::Range<usize>) -> Vec<usize> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 5 <= code.len() {
        if code[i] == 0xE8 || code[i] == 0xE9 {
            let rel = i32::from_le_bytes([code[i + 1], code[i + 2], code[i + 3], code[i + 4]]);
            let target = (at + i + 5).wrapping_add_signed(rel as isize);
            if image.contains(&target) && target != at {
                out.push(target);
                i += 5;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// How far `addr` lies into the title image the global index was built from; `None` when it is
/// outside it.
pub fn in_title_image(addr: usize) -> Option<usize> {
    let base = global_index_cell()
        .read()
        .ok()
        .and_then(|g| g.as_ref().map(|idx| idx.image_base()))?;
    (addr >= base && addr - base < IMAGE_SPAN).then(|| addr - base)
}

static COMMAND_ENTRIES: std::sync::OnceLock<Vec<(usize, u64)>> = std::sync::OnceLock::new();

/// The native whose command function (see [`NativeIndex::command_entries`]) starts closest at
/// or below `addr`, and how far below. The table is read from the game's code on first use.
pub fn command_below(addr: usize) -> Option<(u64, usize)> {
    let entries = COMMAND_ENTRIES.get_or_init(|| {
        global_index_cell()
            .read()
            .ok()
            .and_then(|g| {
                g.as_ref().map(|idx| {
                    idx.command_entries(|handler| {
                        crate::discovery::is_readable_range(handler, HANDLER_SCAN).then(|| {
                            // SAFETY: `HANDLER_SCAN` readable bytes checked just above.
                            unsafe { (handler as *const [u8; HANDLER_SCAN]).read_unaligned() }
                        })
                    })
                })
            })
            .unwrap_or_default()
    });
    let at = entries.partition_point(|(entry, _)| *entry <= addr);
    let (entry, hash) = *entries.get(at.checked_sub(1)?)?;
    Some((hash, addr - entry))
}

/// The native whose handler starts closest at or below `addr` in the global index, and how far
/// below (see [`NativeIndex::handler_below`]).
pub fn native_below(addr: usize) -> Option<(u64, usize)> {
    global_index_cell()
        .read()
        .ok()
        .and_then(|g| g.as_ref().and_then(|idx| idx.handler_below(addr)))
}

/// Every native hash in the global boot index, sorted (empty before indexing).
pub fn indexed_native_hashes() -> Vec<u64> {
    global_index_cell()
        .read()
        .ok()
        .and_then(|g| g.as_ref().map(|idx| idx.hashes()))
        .unwrap_or_default()
}

/// Resolves a 64-bit RAGE9 native hash from the global `.pdata` boot index.
pub fn resolve_native_handler(hash: u64) -> Option<usize> {
    global_index_cell()
        .read()
        .ok()
        .and_then(|g| g.as_ref().and_then(|idx| idx.get(hash)))
}

/// Synchronously invokes a `.pdata`-indexed RAGE9 native handler by 64-bit hash on the main script
/// thread.
///
/// Strictly refuses execution from any thread other than the registered main script thread
/// ([`SyncInvokeError::WrongThread`]) and stays 100% inert when SP-dormant / detached.
///
/// # Safety
/// Must be called on the live RAGE9 main script thread with arguments matching the target native's
/// exact RAGE9 calling convention (16-byte GUIDs, 16-byte `Vec3`s, radian headings).
pub unsafe fn invoke_sync(
    hash: u64,
    args: &mut NativeCallArgs,
) -> Result<NativeReturnValue, SyncInvokeError> {
    let active = is_active();
    if !active {
        return Err(SyncInvokeError::Inactive);
    }
    let idx = global_index_cell()
        .read()
        .ok()
        .and_then(|g| g.as_ref().map(Arc::clone))
        .ok_or(SyncInvokeError::UnknownHash(hash))?;
    let expected_tid = script_main_thread_id();
    let actual_tid = current_os_thread_id();
    let res = invoke_sync_with(
        hash,
        args,
        &idx,
        active,
        expected_tid,
        actual_tid,
        |handler_addr, ctx| {
            type NativeHandlerFn = unsafe extern "C" fn(*mut NativeCallContext);
            // SAFETY: `handler_addr` came from our `.pdata` native stub scan and caller guarantees
            // we are executing synchronously on the live RAGE9 main script thread.
            let handler: NativeHandlerFn = unsafe { std::mem::transmute(handler_addr) };
            let _own = OwnCall::enter();
            unsafe { handler(ctx as *mut NativeCallContext) };
        },
    );
    if res.is_ok() {
        NATIVE_EXECUTED_COUNT.fetch_add(1, Ordering::Relaxed);
    }
    res
}

/// Convenience wrapper around [`invoke_sync`] that degrades cleanly to `None` when a native hash
/// is not indexed (e.g. headless unit tests or another engine fork), when SP-dormant, or when
/// called off the main script thread.
///
/// # Safety
/// Same requirements as [`invoke_sync`].
#[inline]
pub unsafe fn invoke_sync_optional(
    hash: u64,
    args: &mut NativeCallArgs,
) -> Option<NativeReturnValue> {
    unsafe { invoke_sync(hash, args) }.ok()
}

thread_local! {
    /// How many of the client's own native calls are running on this thread right now.
    static OWN_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Marks a native call the client makes itself, for as long as the value lives. A hook on a
/// native's entry tells the client's calls from a game script's with [`in_own_call`].
pub struct OwnCall(());

impl OwnCall {
    /// Starts a call of the client's own on this thread.
    pub fn enter() -> Self {
        OWN_CALLS.with(|c| c.set(c.get().saturating_add(1)));
        Self(())
    }
}

impl Drop for OwnCall {
    fn drop(&mut self) {
        OWN_CALLS.with(|c| c.set(c.get().saturating_sub(1)));
    }
}

/// True while this thread is inside a native call the client made itself.
pub fn in_own_call() -> bool {
    OWN_CALLS.with(|c| c.get() > 0)
}

/// Returns `true` when the MP script-thread native invoker is actively armed.
#[inline]
pub fn is_active() -> bool {
    NATIVE_INVOKER_ACTIVE.load(Ordering::Acquire)
}

/// Lock-free deactivation signal safe to call from `DllMain(DLL_PROCESS_DETACH)`.
pub fn deactivate_lockfree() {
    NATIVE_INVOKER_ACTIVE.store(false, Ordering::Release);
    NATIVE_QUEUE_PENDING.store(0, Ordering::Release);
    SCRIPT_MAIN_TID.store(0, Ordering::Release);
}

/// Total times the script-thread native drain callback has fired in this session.
pub fn dispatched_count() -> u64 {
    NATIVE_DISPATCH_HITS.load(Ordering::Relaxed)
}

/// Total queued native calls executed on the script thread in this session.
pub fn executed_count() -> u64 {
    NATIVE_EXECUTED_COUNT.load(Ordering::Relaxed)
}

/// Enqueues a native call onto the global script-thread native invoker queue.
///
/// Rejects immediately with [`NativeCallOutcome::Inactive`] in Singleplayer or after detach.
pub fn enqueue_native(
    handler_addr: usize,
    expected_hash: Option<u64>,
    args: &[u64],
) -> Result<NativeCallResultHandle, NativeCallOutcome> {
    if !is_active() {
        return Err(NativeCallOutcome::Inactive);
    }
    let Ok(mut q) = global_queue().lock() else {
        return Err(NativeCallOutcome::Inactive);
    };
    let res = q.enqueue_native(is_active(), handler_addr, expected_hash, args);
    if res.is_ok() {
        NATIVE_QUEUE_PENDING.store(q.len(), Ordering::Release);
    }
    res
}

/// Drains up to [`MAX_DRAIN_PER_TICK`] queued native calls on the current (script) thread.
///
/// Fast-paths in ~1 ns (zero mutex contention) whenever no native calls are queued.
///
/// # Safety
/// Must only be invoked on the live RAGE9 main script thread (e.g., from `on_script_tick_after`)
/// where queued `handler_addr` pointers are valid Win64 `extern "C" fn(*mut NativeCallContext)`
/// entry points.
pub unsafe fn drain_on_script_thread() -> usize {
    if !is_active() {
        return 0;
    }
    // Keep the authorized script-tick TID synced across RAGE9 worker-pool ticks.
    SCRIPT_MAIN_TID.store(current_os_thread_id(), Ordering::Release);
    if NATIVE_QUEUE_PENDING.load(Ordering::Acquire) == 0 {
        return 0;
    }
    NATIVE_DISPATCH_HITS.fetch_add(1, Ordering::Relaxed);
    // Use `try_lock` so we NEVER block the game's script thread if another thread holds the queue.
    let Ok(mut q) = global_queue().try_lock() else {
        return 0;
    };
    if q.is_empty() {
        NATIVE_QUEUE_PENDING.store(0, Ordering::Release);
        return 0;
    }
    let mem = SelfProcessMemory::new();
    let count = q.drain_with(true, MAX_DRAIN_PER_TICK, &mem, |handler_addr, ctx| {
        type NativeHandlerFn = unsafe extern "C" fn(*mut NativeCallContext);
        // SAFETY: caller guarantees `handler_addr` is a verified RAGE9 native handler entry point
        // and we are executing on the live RAGE9 script thread.
        let handler: NativeHandlerFn = unsafe { std::mem::transmute(handler_addr) };
        let _own = OwnCall::enter();
        unsafe { handler(ctx as *mut NativeCallContext) };
    });
    NATIVE_QUEUE_PENDING.store(q.len(), Ordering::Release);
    if count > 0 {
        NATIVE_EXECUTED_COUNT.fetch_add(count as u64, Ordering::Relaxed);
    }
    count
}

/// Owned handle to the AOB-verified RAGE9 script-thread native invoker.
///
/// Drains queued native calls safely from `on_script_tick_after` on the game's main script thread
/// (avoiding mid-function `EntryDetour` stack misalignment on `RSP % 16 == 0` VM sites).
pub struct NativeInvoker {
    dispatch_site: usize,
}

impl NativeInvoker {
    /// Arms the SP-dormant script-thread native invoker when `mp_enabled == true` and
    /// `script_vm_native_dispatch_site` resolved via AOB.
    ///
    /// Strictly SP-dormant (`mp_enabled == false` returns `None`).
    ///
    /// # Safety
    /// `title_base` and `dispatch_site_rva` must refer to a verified mapped RAGE9 title image.
    pub unsafe fn install(
        title_base: usize,
        dispatch_site_rva: Option<usize>,
        mp_enabled: bool,
    ) -> Option<Self> {
        if !mp_enabled {
            NATIVE_INVOKER_ACTIVE.store(false, Ordering::Release);
            NATIVE_QUEUE_PENDING.store(0, Ordering::Release);
            return None;
        }
        let rva = dispatch_site_rva?;
        let site = title_base.wrapping_add(rva);
        if !is_plausible_handler_addr(site) {
            return None;
        }

        NATIVE_DISPATCH_HITS.store(0, Ordering::Relaxed);
        NATIVE_EXECUTED_COUNT.store(0, Ordering::Relaxed);
        NATIVE_QUEUE_PENDING.store(0, Ordering::Release);
        NATIVE_INVOKER_ACTIVE.store(true, Ordering::Release);

        crate::diag_log::log(
            "native_invoker",
            &format!("armed=true mode=script_tick_drain site=0x{site:x} rva=0x{rva:x}"),
        );
        Some(Self {
            dispatch_site: site,
        })
    }

    /// Scans the title PE32+ `.pdata` table once at boot via [`index_title_natives`] and arms the
    /// SP-dormant script-thread native invoker whenever either the `.pdata` scan indexed handlers
    /// OR `dispatch_site_rva` resolved via AOB.
    ///
    /// Strictly SP-dormant (`mp_enabled == false` does zero scanning and returns `None`).
    ///
    /// # Safety
    /// `title_base` and `title_size` must describe a verified mapped RAGE9 title image.
    pub unsafe fn install_with_pdata(
        title_base: usize,
        title_size: usize,
        dispatch_site_rva: Option<usize>,
        mp_enabled: bool,
    ) -> Option<Self> {
        if !mp_enabled {
            NATIVE_INVOKER_ACTIVE.store(false, Ordering::Release);
            NATIVE_QUEUE_PENDING.store(0, Ordering::Release);
            return None;
        }
        let indexed = if title_base != 0 && title_size > 0 {
            index_title_natives(title_base, title_size)
        } else {
            0
        };
        let site = dispatch_site_rva
            .map(|rva| title_base.wrapping_add(rva))
            .filter(|&addr| is_plausible_handler_addr(addr))
            .unwrap_or(0);
        if indexed == 0 && site == 0 {
            NATIVE_INVOKER_ACTIVE.store(false, Ordering::Release);
            NATIVE_QUEUE_PENDING.store(0, Ordering::Release);
            return None;
        }

        NATIVE_DISPATCH_HITS.store(0, Ordering::Relaxed);
        NATIVE_EXECUTED_COUNT.store(0, Ordering::Relaxed);
        NATIVE_QUEUE_PENDING.store(0, Ordering::Release);
        NATIVE_INVOKER_ACTIVE.store(true, Ordering::Release);

        crate::diag_log::log(
            "native_invoker",
            &format!("armed=true mode=pdata_sync indexed={indexed} site=0x{site:x}"),
        );
        Some(Self {
            dispatch_site: site,
        })
    }

    /// Returns the absolute address of the AOB-verified native dispatch site.
    pub fn dispatch_site(&self) -> usize {
        self.dispatch_site
    }

    /// Cleanly disables the invoker and flushes any pending queued calls with [`NativeCallOutcome::Inactive`].
    pub fn uninstall(&mut self) {
        NATIVE_INVOKER_ACTIVE.store(false, Ordering::Release);
        NATIVE_QUEUE_PENDING.store(0, Ordering::Release);
        clear_script_main_thread();
        if let Ok(mut guard) = global_index_cell().write() {
            *guard = None;
        }
        if let Ok(mut q) = global_queue().lock() {
            q.clear_with_inactive();
        }
    }
}

impl Drop for NativeInvoker {
    fn drop(&mut self) {
        self.uninstall();
    }
}

#[cfg(test)]
mod pdata_sync_tests {
    use super::*;

    /// Synthesizes a minimal mapped PE32+ image with a `.pdata` (`RUNTIME_FUNCTION`) directory
    /// containing `handlers` (`(begin_rva, hash)`) plus non-native decoy functions.
    fn build_synthetic_pe32plus_with_pdata(handlers: &[(u32, u64)]) -> Vec<u8> {
        let mut img = vec![0u8; 0x8000];
        let w16 = |buf: &mut [u8], o: usize, v: u16| buf[o..o + 2].copy_from_slice(&v.to_le_bytes());
        let w32 = |buf: &mut [u8], o: usize, v: u32| buf[o..o + 4].copy_from_slice(&v.to_le_bytes());

        // DOS header
        w16(&mut img, 0x00, 0x5A4D); // MZ
        w32(&mut img, 0x3C, 0x80); // e_lfanew = 0x80

        // PE32+ NT headers at 0x80
        w32(&mut img, 0x80, 0x0000_4550); // "PE\0\0"
        w16(&mut img, 0x80 + 6, 1); // NumberOfSections
        w16(&mut img, 0x80 + 20, 0xF0); // SizeOfOptionalHeader
        let opt = 0x80 + 24;
        w16(&mut img, opt, 0x020B); // PE32+ magic
        w32(&mut img, opt + 0x6C, 16); // NumberOfRvaAndSizes

        // Data Directory #3 (Exception / .pdata) at opt + 0x70 + 3*8
        let pdata_rva = 0x1000u32;
        let total_entries = handlers.len() + 2; // +2 decoy non-native functions
        let pdata_size = (total_entries * 12) as u32;
        w32(&mut img, opt + 0x70 + 24, pdata_rva);
        w32(&mut img, opt + 0x70 + 28, pdata_size);

        // Executable `.text` section covering `[0x2000, 0x7000)`.
        let sec0 = opt + 0xF0;
        img[sec0..sec0 + 5].copy_from_slice(b".text");
        w32(&mut img, sec0 + 8, 0x5000); // VirtualSize
        w32(&mut img, sec0 + 12, 0x2000); // VirtualAddress
        w32(&mut img, sec0 + 36, 0x6000_0020); // IMAGE_SCN_MEM_EXECUTE | READ | CODE

        let mut p_off = pdata_rva as usize;
        // Write valid RAGE9 native handler stubs: `push rbp; mov rcx, imm64; mov [rax], rcx; ret`
        for &(rva, hash) in handlers {
            let end = rva + 0x40;
            w32(&mut img, p_off, rva);
            w32(&mut img, p_off + 4, end);
            w32(&mut img, p_off + 8, 0x7000);
            p_off += 12;

            let f = rva as usize;
            img[f] = 0x55; // push rbp
            img[f + 1] = 0x48;
            img[f + 2] = 0xB9; // mov rcx, imm64
            img[f + 3..f + 11].copy_from_slice(&hash.to_le_bytes());
            img[f + 11] = 0x48;
            img[f + 12] = 0x89;
            img[f + 13] = 0x08; // mov [rax], rcx
            img[f + 14] = 0xC3; // ret
        }

        // Decoy 1: ordinary function with `mov rcx, imm64` WITHOUT `mov [rax], rcx` -> MUST NOT match!
        let decoy1 = 0x4000u32;
        w32(&mut img, p_off, decoy1);
        w32(&mut img, p_off + 4, decoy1 + 0x40);
        w32(&mut img, p_off + 8, 0x7000);
        p_off += 12;
        img[decoy1 as usize] = 0x48;
        img[decoy1 as usize + 1] = 0xB9;
        img[decoy1 as usize + 2..decoy1 as usize + 10]
            .copy_from_slice(&0xDEAD_BEEF_CAFE_BABEu64.to_le_bytes());
        img[decoy1 as usize + 10] = 0xC3;

        // Decoy 2: invalid zero/inverted entry -> skipped safely.
        w32(&mut img, p_off, 0);
        w32(&mut img, p_off + 4, 0);
        w32(&mut img, p_off + 8, 0);

        img
    }

    #[test]
    fn pdata_scanner_indexes_native_stubs_and_ignores_decoys_and_malformed_images() {
        let base = 0x1_4000_0000usize;
        let expected = [
            (0x2000u32, crate::native_hashes::SET_VEHICLE_ENGINE_ON),
            (0x2100u32, crate::native_hashes::SET_PED_INTO_VEHICLE),
            (0x2200u32, crate::native_hashes::HIDE_PED_WEAPONS),
        ];
        let pe = build_synthetic_pe32plus_with_pdata(&expected);

        let index = scan_pe_pdata_natives_slice(&pe, base);
        assert_eq!(index.len(), 3);
        assert_eq!(index.pdata_entries_scanned(), 5);
        for (rva, hash) in expected {
            assert_eq!(index.get(hash), Some(base + rva as usize));
        }
        assert_eq!(index.get(0xDEAD_BEEF_CAFE_BABE), None);

        // Truncated / malformed PE buffers return empty index with zero panics.
        for len in [0usize, 16, 0x40, 0x90, 0x120] {
            let empty = scan_pe_pdata_natives_slice(&pe[..len], base);
            assert!(empty.is_empty());
        }
    }

    #[test]
    fn invoke_sync_enforces_main_thread_sp_dormancy_and_marshals_guid_and_vec3() {
        let mut map = HashMap::new();
        let fake_handler = 0x1_4002_3000usize;
        let hash = crate::native_hashes::SET_ENTITY_ANGULAR_VELOCITY;
        map.insert(hash, fake_handler);
        let index = NativeIndex::from_map(0x1_4000_0000, map);

        let guid = NativeGuid::new(0x0102_0304_0506_0708, 0x090A_0B0C_0D0E_0F10);
        let omega = NativeVec3::new(0.25, -0.5, 1.75);
        let mut args = crate::native_hashes::args_set_entity_angular_velocity(guid, omega);

        // 1. SP-dormant (`active == false`) -> Inactive
        assert_eq!(
            invoke_sync_with(hash, &mut args, &index, false, 100, 100, |_, _| {}),
            Err(SyncInvokeError::Inactive)
        );

        // 2. Unregistered main thread (`expected_tid == 0`) -> MainThreadUnregistered
        assert_eq!(
            invoke_sync_with(hash, &mut args, &index, true, 0, 100, |_, _| {}),
            Err(SyncInvokeError::MainThreadUnregistered)
        );

        // 3. Worker thread mismatch -> REFUSED with WrongThread!
        assert_eq!(
            invoke_sync_with(hash, &mut args, &index, true, 100, 202, |_, _| {
                panic!("worker thread must never execute native handler")
            }),
            Err(SyncInvokeError::WrongThread {
                expected_tid: 100,
                actual_tid: 202,
            })
        );

        // 4. Unknown hash -> UnknownHash
        assert_eq!(
            invoke_sync_with(0x1111, &mut args, &index, true, 100, 100, |_, _| {}),
            Err(SyncInvokeError::UnknownHash(0x1111))
        );

        // 5. Authorized main script thread -> invokes handler synchronously & returns typed values!
        let mut captured_addr = 0usize;
        let mut captured_argc = 0u32;
        let ret = invoke_sync_with(hash, &mut args, &index, true, 100, 100, |addr, ctx| {
            captured_addr = addr;
            captured_argc = ctx.arg_count;
            // SAFETY: `ctx.args` has `arg_count` slots and `ctx.return_value` has 3 slots.
            unsafe {
                let s0 = *ctx.args.add(0);
                let s1 = *ctx.args.add(1);
                let s2 = *ctx.args.add(2);
                let s3 = *ctx.args.add(3);
                assert_eq!(NativeGuid([s0, s1]), guid);
                assert_eq!(NativeVec3::from_slots(s2, s3), omega);
                *ctx.return_value.add(0) = 1;
            }
        })
        .expect("authorized main thread call must succeed");

        assert_eq!(captured_addr, fake_handler);
        assert_eq!(captured_argc, 4);
        assert!(ret.as_bool());
    }

    #[test]
    fn args_overflow_is_rejected_cleanly() {
        let mut args = NativeCallArgs::new();
        for i in 0..(MAX_SYNC_NATIVE_ARGS + 3) {
            args.push_u64(i as u64);
        }
        assert!(args.is_overflowed());
        let index = NativeIndex::default();
        assert_eq!(
            invoke_sync_with(0x42, &mut args, &index, true, 10, 10, |_, _| {}),
            Err(SyncInvokeError::ArgsOverflow)
        );
    }

    #[test]
    fn pdata_scanner_prevents_cross_function_bleed_indexes_offset_160_and_bulk_reads() {
        use std::cell::Cell;

        let mut img = vec![0x90u8; 0x10_000];
        let w16 = |buf: &mut [u8], o: usize, v: u16| buf[o..o + 2].copy_from_slice(&v.to_le_bytes());
        let w32 = |buf: &mut [u8], o: usize, v: u32| buf[o..o + 4].copy_from_slice(&v.to_le_bytes());

        // Minimal PE32+ header
        w16(&mut img, 0x00, 0x5A4D);
        w32(&mut img, 0x3C, 0x80);
        w32(&mut img, 0x80, 0x0000_4550);
        w16(&mut img, 0x80 + 6, 1);
        w16(&mut img, 0x80 + 20, 0xF0);
        let opt = 0x80 + 24;
        w16(&mut img, opt, 0x020B);
        w32(&mut img, opt + 0x6C, 16);

        let pdata_rva = 0x1000u32;
        let total_entries = 66usize; // 2 special + 64 bulk-read functions
        w32(&mut img, opt + 0x70 + 24, pdata_rva);
        w32(&mut img, opt + 0x70 + 28, (total_entries * 12) as u32);

        // Executable `.text` section covering `[0x2000, 0x9000)`.
        let sec0 = opt + 0xF0;
        img[sec0..sec0 + 5].copy_from_slice(b".text");
        w32(&mut img, sec0 + 8, 0x7000);
        w32(&mut img, sec0 + 12, 0x2000);
        w32(&mut img, sec0 + 36, 0x6000_0020);

        let mut p_off = pdata_rva as usize;

        // Entry 0: short 16-byte non-native helper immediately preceding real native at 0x2010!
        w32(&mut img, p_off, 0x2000);
        w32(&mut img, p_off + 4, 0x2010);
        w32(&mut img, p_off + 8, 0x9000);
        p_off += 12;
        img[0x2000..0x2010].fill(0xC3);

        // Entry 1: real native starting at 0x2010 with hash branch at offset +160 (0xA0)!
        let hash_adjacent: u64 = 0x1111_2222_3333_4444;
        w32(&mut img, p_off, 0x2010);
        w32(&mut img, p_off + 4, 0x2010 + 0x100);
        w32(&mut img, p_off + 8, 0x9000);
        p_off += 12;
        // Put the hash branch immediately at +0 of 0x2010 too? No: put a SECOND native at 0x2010
        // with its stub right at +0 (so an unclamped 48B scan of 0x2000 WOULD bleed into 0x2010),
        // AND put another native at 0x2200 whose stub sits at +160!
        let f_adj = 0x2010usize;
        img[f_adj] = 0x48;
        img[f_adj + 1] = 0xB9;
        img[f_adj + 2..f_adj + 10].copy_from_slice(&hash_adjacent.to_le_bytes());
        img[f_adj + 10..f_adj + 13].copy_from_slice(&[0x48, 0x89, 0x08]);

        // Entry 2..65: 64 consecutive functions, with Entry 2 placing its hash at offset +160!
        let hash_far: u64 = 0x5555_6666_7777_8888;
        for i in 0..64usize {
            let rva = (0x2200 + i * 0x120) as u32;
            w32(&mut img, p_off, rva);
            w32(&mut img, p_off + 4, rva + 0x100);
            w32(&mut img, p_off + 8, 0x9000);
            p_off += 12;
            if i == 0 {
                let s = rva as usize + 160;
                img[s] = 0x48;
                img[s + 1] = 0xB9;
                img[s + 2..s + 10].copy_from_slice(&hash_far.to_le_bytes());
                img[s + 10..s + 13].copy_from_slice(&[0x48, 0x89, 0x08]);
            }
        }

        struct CountingMem<'a> {
            base: usize,
            buf: &'a [u8],
            reads: Cell<usize>,
        }
        impl ProcessMemory for CountingMem<'_> {
            fn read_bytes(&self, addr: usize, dst: &mut [u8]) -> bool {
                self.reads.set(self.reads.get() + 1);
                let Some(off) = addr.checked_sub(self.base) else {
                    return false;
                };
                let Some(end) = off.checked_add(dst.len()) else {
                    return false;
                };
                let Some(src) = self.buf.get(off..end) else {
                    return false;
                };
                dst.copy_from_slice(src);
                true
            }
        }

        let base = 0x1_4000_0000usize;
        let mem = CountingMem {
            base,
            buf: &img,
            reads: Cell::new(0),
        };
        let index = scan_pe_pdata_natives(&mem, base, img.len());

        // Short helper at 0x2000 MUST NOT steal hash_adjacent from 0x2010!
        assert_eq!(index.get(hash_adjacent), Some(base + 0x2010));
        // Real native at 0x2200 with hash at offset +160 MUST be indexed!
        assert_eq!(index.get(hash_far), Some(base + 0x2200));
        assert_eq!(index.len(), 2);
        // Bulk `.pdata` + sliding `.text` window must use far fewer reads than 2 * 66 = 132!
        assert!(
            mem.reads.get() <= 20,
            "expected bulk reads (<= 20), got {}",
            mem.reads.get()
        );
    }

    #[test]
    fn native_vec3_to_slots_sanitizes_non_finite_values_and_args_are_16_aligned() {
        assert_eq!(std::mem::align_of::<NativeCallArgs>(), 16);
        assert_eq!(std::mem::align_of::<NativeCallContext>(), 16);
        assert_eq!(std::mem::align_of::<AlignedRetBuf>(), 16);
        assert_eq!(std::mem::align_of::<AlignedQueuedArgs>(), 16);
        assert_eq!(std::mem::align_of::<QueuedNativeCall>(), 16);

        let v = NativeVec3::new(f32::NAN, f32::INFINITY, f32::NEG_INFINITY);
        let (lo, hi) = v.to_slots();
        let back = NativeVec3::from_slots(lo, hi);
        assert_eq!(back, NativeVec3::new(0.0, 0.0, 0.0));

        let finite = NativeVec3::new(1.25, -2.5, 3.75);
        let (lo2, hi2) = finite.to_slots();
        assert_eq!(NativeVec3::from_slots(lo2, hi2), finite);
    }

    #[test]
    fn p1_2_pdata_scanner_excludes_ambiguous_hashes_and_non_executable_sections() {
        let base = 0x1_4000_0000usize;
        let h_unique = 0x1111_2222_3333_4444u64;
        let h_collide = 0xAAAA_BBBB_CCCC_DDDDu64;
        let h_rdata = 0x9999_8888_7777_6666u64;

        let mut img = vec![0u8; 0x9000];
        let w16 = |buf: &mut [u8], o: usize, v: u16| buf[o..o + 2].copy_from_slice(&v.to_le_bytes());
        let w32 = |buf: &mut [u8], o: usize, v: u32| buf[o..o + 4].copy_from_slice(&v.to_le_bytes());

        w16(&mut img, 0x00, 0x5A4D);
        w32(&mut img, 0x3C, 0x80);
        w32(&mut img, 0x80, 0x0000_4550);
        w16(&mut img, 0x80 + 6, 2); // 2 sections: .text (exec) + .rdata (non-exec)
        w16(&mut img, 0x80 + 20, 0xF0);
        let opt = 0x80 + 24;
        w16(&mut img, opt, 0x020B);
        w32(&mut img, opt + 0x6C, 16);

        let pdata_rva = 0x1000u32;
        w32(&mut img, opt + 0x70 + 24, pdata_rva);
        w32(&mut img, opt + 0x70 + 28, 4 * 12);

        // Section 0: `.text` [0x2000, 0x5000), IMAGE_SCN_MEM_EXECUTE set.
        let sec0 = opt + 0xF0;
        img[sec0..sec0 + 5].copy_from_slice(b".text");
        w32(&mut img, sec0 + 8, 0x3000);
        w32(&mut img, sec0 + 12, 0x2000);
        w32(&mut img, sec0 + 36, 0x6000_0020);

        // Section 1: `.rdata` [0x5000, 0x7000), read-only (NOT executable!).
        let sec1 = sec0 + 40;
        img[sec1..sec1 + 6].copy_from_slice(b".rdata");
        w32(&mut img, sec1 + 8, 0x2000);
        w32(&mut img, sec1 + 12, 0x5000);
        w32(&mut img, sec1 + 36, 0x4000_0040);

        let write_stub = |buf: &mut [u8], rva: u32, hash: u64| {
            let f = rva as usize;
            buf[f] = 0x55;
            buf[f + 1] = 0x48;
            buf[f + 2] = 0xB9;
            buf[f + 3..f + 11].copy_from_slice(&hash.to_le_bytes());
            buf[f + 11..f + 14].copy_from_slice(&[0x48, 0x89, 0x08]);
            buf[f + 14] = 0xC3;
        };

        let entries = [
            (0x2000u32, h_unique),
            (0x2100u32, h_collide),
            (0x2200u32, h_collide), // collides with 0x2100 -> BOTH must be excluded!
            (0x5000u32, h_rdata),   // lives in non-executable .rdata -> MUST be ignored!
        ];
        for (i, &(rva, hash)) in entries.iter().enumerate() {
            let p_off = pdata_rva as usize + i * 12;
            w32(&mut img, p_off, rva);
            w32(&mut img, p_off + 4, rva + 0x40);
            w32(&mut img, p_off + 8, 0x7000);
            write_stub(&mut img, rva, hash);
        }

        let index = scan_pe_pdata_natives_slice(&img, base);
        assert_eq!(index.len(), 1, "only the unique executable handler may be indexed");
        assert_eq!(index.ambiguous_count(), 1);
        assert_eq!(index.get(h_unique), Some(base + 0x2000));
        assert_eq!(index.get(h_collide), None, "colliding hash must be rejected");
        assert_eq!(index.get(h_rdata), None, "non-executable section entry must be ignored");
    }

    #[test]
    fn p1_3_invoke_sync_and_drain_pass_16_byte_aligned_return_and_arg_buffers() {
        let mut map = HashMap::new();
        let fake_handler = 0x1_4002_3000usize;
        let hash = 0x1234_5678_9ABC_DEF0u64;
        map.insert(hash, fake_handler);
        let index = NativeIndex::from_map(0x1_4000_0000, map);
        let mut args = NativeCallArgs::new();
        args.push_u64(1);

        let mut ret_aligned = false;
        let mut args_aligned = false;
        let _ = invoke_sync_with(hash, &mut args, &index, true, 100, 100, |_, ctx| {
            ret_aligned = (ctx.return_value as usize).is_multiple_of(16);
            args_aligned = (ctx.args as usize).is_multiple_of(16);
        });
        assert!(ret_aligned, "invoke_sync return_value must be 16-byte aligned");
        assert!(args_aligned, "invoke_sync args must be 16-byte aligned");

        let mut queue = NativeCallQueue::new();
        let _ = queue.enqueue_native(true, fake_handler, None, &[1, 2, 3]);
        struct EmptyMem;
        impl ProcessMemory for EmptyMem {
            fn read_bytes(&self, _addr: usize, _dst: &mut [u8]) -> bool {
                false
            }
        }
        let mut drain_ret_aligned = false;
        let mut drain_args_aligned = false;
        queue.drain_with(true, 1, &EmptyMem, |_, ctx| {
            drain_ret_aligned = (ctx.return_value as usize).is_multiple_of(16);
            drain_args_aligned = (ctx.args as usize).is_multiple_of(16);
        });
        assert!(drain_ret_aligned, "drain_with return_value must be 16-byte aligned");
        assert!(drain_args_aligned, "drain_with args must be 16-byte aligned");
    }
}
