//! A car's gearbox for client scripts (`GetVehicleGear`, `SetVehicleGear`, `GetVehicleHighGear`,
//! `SetVehicleHighGear`, `GetVehicleGearRatio`, `SetVehicleGearRatio`).
//!
//! The game has no script natives that read the gear or the ratios. On build b99f876b the
//! gearbox sits in a vehicle component, the one `_GET_NUM_AVAILABLE_VEHICLE_GEARS`
//! (0x5480F51BCA4DD119) and `_SET_VEHICLE_MAXIMUM_AND_MINIMUM_GEAR` (0xAD1695F626AD9EE8) use:
//! `veh_from_ref(&handle)` gives the vehicle (null for anything else), `veh_comp_gearbox_get`
//! takes the vehicle's entity id (`+0x9c`) and gives the component, and the gearbox starts at
//! `+0x10` in it:
//! - `+0x00` the vehicle (a back pointer, checked on every call);
//! - `+0x28` the ratios, one `f32` per gear;
//! - `+0xc4` the gear the car is in, `+0xcc` the gear it is shifting to;
//! - `+0xd4` how many gears there are, reverse included;
//! - `+0xd8` the highest and `+0xdc` the lowest gear the car may shift to.
//!
//! Gear 0 is reverse. Two patterns pin the layout: `veh_gearbox_set_range` is the game's own
//! setter behind the max/min gear native (it reads `+0xd4`, writes `+0xd8`/`+0xdc` and clamps
//! `+0xc4`/`+0xcc`), and `veh_gearbox_top_speed` is the game's top speed estimate, which reads
//! the top gear's ratio through `+0x28` and `+0xd4`. Without every pattern nothing is read.

use crate::discovery::{ResolvedCombatVehicleSync, is_readable_range, is_writable_range};

/// The gearbox inside its component.
pub const GEARBOX_IN_COMP: usize = 0x10;
/// In the gearbox: the vehicle it belongs to.
pub const GB_VEHICLE: usize = 0x00;
/// In the gearbox: the pointer to the ratios (`f32` per gear).
pub const GB_RATIOS: usize = 0x28;
/// In the gearbox: the gear the car is in.
pub const GB_GEAR: usize = 0xc4;
/// In the gearbox: the gear the car is shifting to.
pub const GB_NEXT_GEAR: usize = 0xcc;
/// In the gearbox: how many gears there are, reverse included.
pub const GB_GEAR_COUNT: usize = 0xd4;
/// In the gearbox: the highest gear the car may shift to.
pub const GB_HIGH_GEAR: usize = 0xd8;
/// In the gearbox: the lowest gear the car may shift to.
pub const GB_LOW_GEAR: usize = 0xdc;
/// Bytes of the gearbox read on every call.
pub const GB_SIZE: usize = 0xe0;
/// In a vehicle: its entity id, the key of its components.
pub const VEH_ENTITY_ID: usize = 0x9c;
/// More gears than this is no gearbox.
pub const MAX_GEARS: u32 = 16;

/// A pointer that can be one: in user space, not near zero.
fn plausible(p: u64) -> Option<usize> {
    (p >= 0x1_0000 && p >> 47 == 0).then_some(p as usize)
}

/// The gearbox fields read on each call.
#[derive(Clone, Debug, PartialEq)]
pub struct Gearbox {
    pub gear: u32,
    pub next_gear: u32,
    pub high_gear: u32,
    pub low_gear: u32,
    /// Where the ratios are.
    pub ratios_at: usize,
    pub ratios: Vec<f32>,
}

/// Reads the gearbox at `gb` of vehicle `veh` with `read_u64`/`read_u32` (which give `None` for
/// memory that cannot be read). `None` unless it looks like this vehicle's gearbox: the back
/// pointer is `veh`, there are 1 to [`MAX_GEARS`] gears, every gear number is one of them, the
/// lowest gear is not above the highest, and every ratio is a finite number.
pub fn read_gearbox(
    gb: usize,
    veh: usize,
    read_u64: &dyn Fn(usize) -> Option<u64>,
    read_u32: &dyn Fn(usize) -> Option<u32>,
) -> Option<Gearbox> {
    if read_u64(gb + GB_VEHICLE)? != veh as u64 {
        return None;
    }
    let count = read_u32(gb + GB_GEAR_COUNT)?;
    if count == 0 || count > MAX_GEARS {
        return None;
    }
    let gear_at = |off: usize| read_u32(gb + off).filter(|g| *g < count);
    let gb_state = Gearbox {
        gear: gear_at(GB_GEAR)?,
        next_gear: gear_at(GB_NEXT_GEAR)?,
        high_gear: gear_at(GB_HIGH_GEAR)?,
        low_gear: gear_at(GB_LOW_GEAR)?,
        ratios_at: plausible(read_u64(gb + GB_RATIOS)?)?,
        ratios: Vec::new(),
    };
    if gb_state.low_gear > gb_state.high_gear {
        return None;
    }
    let ratios = (0..count as usize)
        .map(|i| {
            read_u32(gb_state.ratios_at + 4 * i)
                .map(f32::from_bits)
                .filter(|r| r.is_finite())
        })
        .collect::<Option<Vec<f32>>>()?;
    Some(Gearbox { ratios, ..gb_state })
}

/// Whether a script may put the car in `gear`: one the car has.
pub fn gear_allowed(gb: &Gearbox, gear: u32) -> bool {
    (gear as usize) < gb.ratios.len()
}

/// Whether a script may make `gear` the highest gear: a forward gear the car has, not below the
/// lowest it may use.
pub fn high_gear_allowed(gb: &Gearbox, gear: u32) -> bool {
    gear >= gb.low_gear.max(1) && gear_allowed(gb, gear)
}

/// Whether a script may give `gear` this ratio: a gear the car has, a finite ratio that is not
/// 0, with the sign the gear has now (reverse keeps its sign, forward gears theirs).
pub fn ratio_allowed(gb: &Gearbox, gear: u32, ratio: f32) -> bool {
    let Some(&now) = gb.ratios.get(gear as usize) else {
        return false;
    };
    ratio.is_finite()
        && ratio != 0.0
        && f64::from(ratio.abs()) <= americasm_script_lua::MAX_GEAR_RATIO
        && (now == 0.0 || now.is_sign_negative() == ratio.is_sign_negative())
}

/// The resolved addresses (absolute) this module needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GearboxAddrs {
    pub veh_from_ref: usize,
    pub comp_get: usize,
    pub set_range: usize,
    /// The game's script lock (object, enter, leave), held around each call as natives do.
    pub lock: Option<(usize, usize, usize)>,
}

impl GearboxAddrs {
    /// From the game base and the resolved patterns; `None` when one is missing, the layout
    /// check (`veh_gearbox_top_speed`) included.
    pub fn new(base: usize, cv: &ResolvedCombatVehicleSync) -> Option<Self> {
        cv.veh_gearbox_top_speed?;
        let lock = match (
            cv.script_lock_object,
            cv.script_lock_enter,
            cv.script_lock_leave,
        ) {
            (Some(o), Some(e), Some(l)) => Some((base + o, base + e, base + l)),
            _ => None,
        };
        Some(Self {
            veh_from_ref: base + cv.veh_from_ref?,
            comp_get: base + cv.veh_comp_gearbox_get?,
            set_range: base + cv.veh_gearbox_set_range?,
            lock,
        })
    }
}

fn read_u64(at: usize) -> Option<u64> {
    is_readable_range(at, 8)
        // SAFETY: 8 readable bytes at `at`.
        .then(|| unsafe { (at as *const u64).read_unaligned() })
}

fn read_u32(at: usize) -> Option<u32> {
    is_readable_range(at, 4)
        // SAFETY: 4 readable bytes at `at`.
        .then(|| unsafe { (at as *const u32).read_unaligned() })
}

fn write_u32(at: usize, value: u32) -> bool {
    if !is_writable_range(at, 4) {
        return false;
    }
    // SAFETY: 4 writable bytes at `at`.
    unsafe { (at as *mut u32).write_unaligned(value) };
    true
}

/// A vehicle handle as the game's functions take it.
#[repr(C, align(16))]
struct GameRef([u64; 2]);

/// Runs `f` with the vehicle's gearbox address and its fields, under the game's script lock.
///
/// # Safety
/// Main script tick thread; `addrs` resolved from the running game.
unsafe fn with_gearbox<R>(
    addrs: GearboxAddrs,
    handle: [u64; 2],
    f: impl FnOnce(usize, &Gearbox) -> Option<R>,
) -> Option<R> {
    if handle == [0, 0] {
        return None;
    }
    type LockFn = unsafe extern "C" fn(*mut u8);
    type FromRefFn = unsafe extern "C" fn(*const GameRef) -> usize;
    type CompGetFn = unsafe extern "C" fn(u32) -> usize;
    americasm_hook::ffi_guard("vehicle_gearbox", None, || {
        let lock = addrs.lock.map(|(obj, enter, leave)| {
            // SAFETY: the resolved script lock functions.
            unsafe {
                (
                    obj as *mut u8,
                    std::mem::transmute::<usize, LockFn>(enter),
                    std::mem::transmute::<usize, LockFn>(leave),
                )
            }
        });
        if let Some((obj, enter, _)) = lock {
            // SAFETY: the game's script lock, left below.
            unsafe { enter(obj) };
        }
        let out = (|| {
            let r = GameRef(handle);
            // SAFETY: the resolved `veh_from_ref`: null unless the handle is a live vehicle.
            let from_ref: FromRefFn = unsafe { std::mem::transmute(addrs.veh_from_ref) };
            let veh = plausible(unsafe { from_ref(&raw const r) } as u64)?;
            let id = read_u32(veh + VEH_ENTITY_ID)?;
            // SAFETY: the resolved component lookup: null when the vehicle has no gearbox.
            let comp_get: CompGetFn = unsafe { std::mem::transmute(addrs.comp_get) };
            let comp = plausible(unsafe { comp_get(id) } as u64)?;
            let gb = comp + GEARBOX_IN_COMP;
            if !is_readable_range(gb, GB_SIZE) {
                return None;
            }
            let state = read_gearbox(gb, veh, &read_u64, &read_u32)?;
            f(gb, &state)
        })();
        if let Some((obj, _, leave)) = lock {
            // SAFETY: entered above.
            unsafe { leave(obj) };
        }
        out
    })
}

/// The game's gearbox for client Lua. The VM runs only on the main script tick thread.
pub struct GameGearbox(pub GearboxAddrs);

impl americasm_script_lua::VehicleGearboxHost for GameGearbox {
    fn read(&self, vehicle: [u64; 2]) -> Option<americasm_script_lua::GearboxState> {
        // SAFETY: called by the VM on the main script tick thread.
        unsafe {
            with_gearbox(self.0, vehicle, |_, gb| {
                Some(americasm_script_lua::GearboxState {
                    gear: gb.gear,
                    next_gear: gb.next_gear,
                    high_gear: gb.high_gear,
                    ratios: gb.ratios.clone(),
                })
            })
        }
    }

    fn set_gear(&self, vehicle: [u64; 2], gear: u32) -> bool {
        // SAFETY: called by the VM on the main script tick thread.
        unsafe {
            with_gearbox(self.0, vehicle, |at, gb| {
                (gear_allowed(gb, gear)
                    && write_u32(at + GB_GEAR, gear)
                    && write_u32(at + GB_NEXT_GEAR, gear))
                .then_some(())
            })
        }
        .is_some()
    }

    fn set_current_gear(&self, vehicle: [u64; 2], gear: u32) -> bool {
        // SAFETY: called by the VM on the main script tick thread.
        unsafe {
            with_gearbox(self.0, vehicle, |at, gb| {
                (gear_allowed(gb, gear) && write_u32(at + GB_GEAR, gear)).then_some(())
            })
        }
        .is_some()
    }

    fn set_next_gear(&self, vehicle: [u64; 2], gear: u32) -> bool {
        // SAFETY: called by the VM on the main script tick thread.
        unsafe {
            with_gearbox(self.0, vehicle, |at, gb| {
                (gear_allowed(gb, gear) && write_u32(at + GB_NEXT_GEAR, gear)).then_some(())
            })
        }
        .is_some()
    }

    fn set_high_gear(&self, vehicle: [u64; 2], gear: u32) -> bool {
        type SetRangeFn = unsafe extern "C" fn(usize, i32, i32);
        let set_range = self.0.set_range;
        // SAFETY: called by the VM on the main script tick thread.
        unsafe {
            with_gearbox(self.0, vehicle, |at, gb| {
                if !high_gear_allowed(gb, gear) || !is_writable_range(at + GB_GEAR, 0x1c) {
                    return None;
                }
                // SAFETY: the game's own setter of the max/min gear native, on this gearbox;
                // it keeps the lowest gear and clamps the current gear into the range.
                let f: SetRangeFn = std::mem::transmute(set_range);
                f(at, gear as i32, gb.low_gear as i32);
                Some(())
            })
        }
        .is_some()
    }

    fn set_gear_ratio(&self, vehicle: [u64; 2], gear: u32, ratio: f32) -> bool {
        // SAFETY: called by the VM on the main script tick thread.
        unsafe {
            with_gearbox(self.0, vehicle, |_, gb| {
                (ratio_allowed(gb, gear, ratio)
                    && write_u32(gb.ratios_at + 4 * gear as usize, ratio.to_bits()))
                .then_some(())
            })
        }
        .is_some()
    }
}

/// The game's gear count native. Its handler reads the gearbox without checking that the car
/// has one, so on a car nobody has driven yet (no active gearbox) it crashes the game.
pub const GET_NUM_AVAILABLE_VEHICLE_GEARS: u64 = 0x5480F51BCA4DD119;
/// The game's max/min gear native, which reads the same gearbox the same way.
pub const SET_VEHICLE_MAXIMUM_AND_MINIMUM_GEAR: u64 = 0xAD1695F626AD9EE8;

/// What `InvokeNative` does with a call to one of the gearbox natives above.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GearNativeVerdict {
    /// Not a gearbox native, or the car has a gearbox: call the native.
    Call,
    /// The car has no active gearbox: answer 0 (no gears, nothing set) without calling it.
    NoGearbox,
    /// The gearbox cannot be checked on this build: refuse the call.
    Refuse(String),
}

fn is_gear_native(hash: u64) -> bool {
    hash == GET_NUM_AVAILABLE_VEHICLE_GEARS || hash == SET_VEHICLE_MAXIMUM_AND_MINIMUM_GEAR
}

/// Decides a call to `hash`; `has_gearbox` is `None` when the gearbox cannot be looked up.
pub fn gear_native_verdict(hash: u64, has_gearbox: Option<bool>) -> GearNativeVerdict {
    if !is_gear_native(hash) {
        return GearNativeVerdict::Call;
    }
    match has_gearbox {
        Some(true) => GearNativeVerdict::Call,
        Some(false) => GearNativeVerdict::NoGearbox,
        None => GearNativeVerdict::Refuse(format!(
            "native 0x{hash:016x} needs the car's gearbox checked first, which this game build does not allow"
        )),
    }
}

/// The addresses [`check_gear_native`] looks the gearbox up with, once resolved.
static NATIVE_CHECK_ADDRS: std::sync::Mutex<Option<GearboxAddrs>> = std::sync::Mutex::new(None);

/// Lets [`check_gear_native`] look gearboxes up with `addrs`.
pub fn set_native_check_addrs(addrs: GearboxAddrs) {
    *NATIVE_CHECK_ADDRS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(addrs);
}

/// Decides an `InvokeNative` call to `hash` whose packed argument slots are `slots` (the
/// vehicle handle in the first two). Only the gearbox natives look anything up.
///
/// # Safety
/// Main script tick thread, inside the game's active script tick.
pub unsafe fn check_gear_native(hash: u64, slots: &[u64]) -> GearNativeVerdict {
    if !is_gear_native(hash) {
        return GearNativeVerdict::Call;
    }
    let addrs = *NATIVE_CHECK_ADDRS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let has_gearbox = addrs.map(|addrs| {
        let handle = [
            slots.first().copied().unwrap_or(0),
            slots.get(1).copied().unwrap_or(0),
        ];
        // SAFETY: the caller is on the main script tick thread; `addrs` were resolved from
        // the running game.
        unsafe { with_gearbox(addrs, handle, |_, _| Some(())) }.is_some()
    });
    gear_native_verdict(hash, has_gearbox)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn gearbox_natives_wait_for_a_gearbox() {
        use GearNativeVerdict::*;
        for hash in [GET_NUM_AVAILABLE_VEHICLE_GEARS, SET_VEHICLE_MAXIMUM_AND_MINIMUM_GEAR] {
            assert_eq!(gear_native_verdict(hash, Some(true)), Call);
            assert_eq!(gear_native_verdict(hash, Some(false)), NoGearbox);
            assert!(matches!(gear_native_verdict(hash, None), Refuse(_)));
        }
        // Any other native is called as before, gearbox or not.
        for has in [Some(true), Some(false), None] {
            assert_eq!(gear_native_verdict(0x1234, has), Call);
        }
    }

    const VEH: usize = 0x7ff6_0000_1000;
    const GB: usize = 0x7ff6_0000_2000;
    const RATIOS: usize = 0x7ff6_0000_3000;

    /// A gearbox in fake memory: 6 gears (reverse and five forward), in 2nd, high 5, low 1.
    fn memory() -> HashMap<usize, u64> {
        let mut m = HashMap::new();
        m.insert(GB + GB_VEHICLE, VEH as u64);
        m.insert(GB + GB_RATIOS, RATIOS as u64);
        for (off, v) in [
            (GB_GEAR, 2u32),
            (GB_NEXT_GEAR, 2),
            (GB_GEAR_COUNT, 6),
            (GB_HIGH_GEAR, 5),
            (GB_LOW_GEAR, 1),
        ] {
            m.insert(GB + off, u64::from(v));
        }
        for (i, r) in [-3.5f32, 3.3, 2.1, 1.4, 1.0, 0.8].iter().enumerate() {
            m.insert(RATIOS + 4 * i, u64::from(r.to_bits()));
        }
        m
    }

    fn read(m: &HashMap<usize, u64>) -> Option<Gearbox> {
        let r64 = |a: usize| m.get(&a).copied();
        let r32 = |a: usize| m.get(&a).map(|v| *v as u32);
        read_gearbox(GB, VEH, &r64, &r32)
    }

    #[test]
    fn reads_a_gearbox() {
        let gb = read(&memory()).unwrap();
        assert_eq!((gb.gear, gb.next_gear, gb.high_gear, gb.low_gear), (2, 2, 5, 1));
        assert_eq!(gb.ratios, vec![-3.5, 3.3, 2.1, 1.4, 1.0, 0.8]);
        assert_eq!(gb.ratios_at, RATIOS);
    }

    #[test]
    fn refuses_memory_that_is_not_this_cars_gearbox() {
        let mut m = memory();
        m.insert(GB + GB_VEHICLE, (VEH + 0x10) as u64);
        assert_eq!(read(&m), None, "another car's back pointer");
        for count in [0u64, 17, 0xffff_ffff] {
            let mut m = memory();
            m.insert(GB + GB_GEAR_COUNT, count);
            assert_eq!(read(&m), None, "{count} gears");
        }
        let mut m = memory();
        m.insert(GB + GB_GEAR, 6);
        assert_eq!(read(&m), None, "a gear past the last");
        let mut m = memory();
        m.insert(GB + GB_LOW_GEAR, 5);
        m.insert(GB + GB_HIGH_GEAR, 4);
        assert_eq!(read(&m), None, "lowest above highest");
        let mut m = memory();
        m.insert(GB + GB_RATIOS, 0x10);
        assert_eq!(read(&m), None, "no ratio pointer");
        let mut m = memory();
        m.insert(RATIOS + 8, u64::from(f32::NAN.to_bits()));
        assert_eq!(read(&m), None, "a ratio that is no number");
        let mut m = memory();
        m.remove(&(RATIOS + 20));
        assert_eq!(read(&m), None, "ratios that cannot be read");
    }

    #[test]
    fn checks_what_a_script_sets() {
        let gb = read(&memory()).unwrap();
        assert!(gear_allowed(&gb, 0) && gear_allowed(&gb, 5));
        assert!(!gear_allowed(&gb, 6));
        assert!(high_gear_allowed(&gb, 1) && high_gear_allowed(&gb, 5));
        assert!(!high_gear_allowed(&gb, 0), "reverse is no top gear");
        assert!(!high_gear_allowed(&gb, 6));
        assert!(ratio_allowed(&gb, 1, 4.0));
        assert!(ratio_allowed(&gb, 0, -4.0));
        assert!(!ratio_allowed(&gb, 0, 4.0), "reverse keeps its sign");
        assert!(!ratio_allowed(&gb, 1, -4.0), "a forward gear keeps its sign");
        assert!(!ratio_allowed(&gb, 1, 0.0));
        assert!(!ratio_allowed(&gb, 1, f32::INFINITY));
        assert!(!ratio_allowed(&gb, 1, 101.0));
        assert!(!ratio_allowed(&gb, 6, 1.0));
    }
}
