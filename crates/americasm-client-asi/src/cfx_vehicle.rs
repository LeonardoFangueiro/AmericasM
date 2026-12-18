//! Vehicle reads for FiveM's client natives (`GetVehicleNumberOfWheels`,
//! `GetVehicleWheelHealth`, `GetVehicleIndicatorLights`, ...), straight from the game's memory.
//!
//! A vehicle's parts are ECS components found by slot, the way the game's own lookups find them
//! (the same map, stride and pools `world_sync` uses): the entity id is `veh+0x9c`, a vehicle is
//! entity type 2 at `veh+0x30`. On build 1.0.2.1:
//! - slot 50 is the wheels component: `+0x94` the wheel count, `+0x98` the array of wheel
//!   objects, in the game's wheel order (the order `0x52EB880` walks for a wheel id);
//! - a wheel object holds its vehicle at `+0x1160`, its flags at `+0x1198`, the tyre radius at
//!   `+0x1290`, the steer angle (radians) at `+0x12BC` and the tyre's health record at
//!   `+0x12E8`; the tyre health reader `0x959860` gives `*value - *(rec+0x10)` with the value
//!   at `*(rec+8)`, or `*(*rec+0x10)+8` when that is null. Under 1000 the tyre is burst
//!   (`IS_VEHICLE_TYRE_BURST`, `0x4AA6B90`), at 0 it is gone;
//! - `veh+0xFA` is the vehicle type byte (`IS_VEHICLE_TYRE_BURST` refuses types above 8).
//!
//! Every pointer is checked before it is read, and nothing is written.

use crate::discovery::{ResolvedCombatVehicleSync, is_readable_range};

/// The game base and resolved addresses, once the client attached.
#[derive(Clone, Copy, Debug)]
pub struct VehicleAccess {
    pub base: usize,
    pub cv: ResolvedCombatVehicleSync,
}

static ACCESS: std::sync::Mutex<Option<VehicleAccess>> = std::sync::Mutex::new(None);

/// Records where the game is, for the reads below.
pub fn set_vehicle_access(base: usize, cv: ResolvedCombatVehicleSync) {
    *ACCESS.lock().unwrap_or_else(|e| e.into_inner()) = Some(VehicleAccess { base, cv });
}

fn access() -> Option<VehicleAccess> {
    *ACCESS.lock().unwrap_or_else(|e| e.into_inner())
}

/// In a vehicle: its entity type (2 for a vehicle).
pub const ENTITY_TYPE: usize = 0x30;
/// The entity type of a vehicle.
pub const TYPE_VEHICLE: u8 = 2;
/// In a vehicle: its entity id, the key of its components.
pub const ENTITY_ID: usize = 0x9c;
/// In a vehicle: the game's vehicle type.
pub const VEHICLE_TYPE: usize = 0xfa;
/// ECS slot of a vehicle's light keys and of its wheels.
pub const SLOT_LIGHT_KEYS: usize = 28;
pub const SLOT_WHEELS: usize = 50;
/// In the wheels component: the count and the array of wheel objects.
pub const WHEELS_COUNT: usize = 0x94;
pub const WHEELS_ARRAY: usize = 0x98;
/// In a wheel object.
pub const WHEEL_VEHICLE: usize = 0x1160;
pub const WHEEL_FLAGS: usize = 0x1198;
pub const WHEEL_RADIUS: usize = 0x1290;
pub const WHEEL_STEER: usize = 0x12bc;
pub const WHEEL_TYRE: usize = 0x12e8;
/// Slot 1 (`0x4DB7A10`): `+0x460` the top speed modifier `MODIFY_VEHICLE_TOP_SPEED` writes
/// (`0x310FA10` → `0x3D52930`).
pub const SLOT_PHYSICAL: usize = 1;
pub const TOP_SPEED_MODIFIER: usize = 0x460;
/// Slot 9 (`0x4EC34B0`): a bitset at `+0x18`; `SET_VEHICLE_ALARM` sets bit 0
/// (`0x1747230` → `0x4EC35B0(veh, 0, on)` → `0x4EC35F0`).
pub const SLOT_ALARM: usize = 9;
pub const ALARM_BITS: usize = 0x18;
/// Slot 12 (`0x4EC2D10`): `SET_VEHICLE_CHEAT_POWER_INCREASE` copies its record to `+120+64`,
/// the power first (`0x4A9E620` → `0x10488A0`).
pub const SLOT_CHEAT_POWER: usize = 12;
pub const CHEAT_POWER: usize = 120 + 64;
/// More wheels than this is no wheels component.
pub const MAX_WHEELS: u32 = 16;

/// Reads memory; `None` for memory that cannot be read.
pub trait Mem {
    fn u8(&self, at: usize) -> Option<u8>;
    fn u16(&self, at: usize) -> Option<u16>;
    fn u32(&self, at: usize) -> Option<u32>;
    fn u64(&self, at: usize) -> Option<u64>;
    fn f32(&self, at: usize) -> Option<f32> {
        self.u32(at).map(f32::from_bits)
    }
    fn ptr(&self, at: usize) -> Option<usize> {
        let p = self.u64(at)?;
        (p >= 0x1_0000 && p >> 47 == 0).then_some(p as usize)
    }
}

/// The running game's memory.
pub struct GameMem;

macro_rules! read_impl {
    ($name:ident, $t:ty) => {
        fn $name(&self, at: usize) -> Option<$t> {
            is_readable_range(at, std::mem::size_of::<$t>())
                // SAFETY: the bytes are readable.
                .then(|| unsafe { (at as *const $t).read_unaligned() })
        }
    };
}

impl Mem for GameMem {
    read_impl!(u8, u8);
    read_impl!(u16, u16);
    read_impl!(u32, u32);
    read_impl!(u64, u64);
}

/// Where the component lookup is: the per-entity map, its stride and the pools (absolute).
#[derive(Clone, Copy, Debug)]
pub struct CompTables {
    pub map: usize,
    pub stride: usize,
    pub pools: usize,
}

/// The component in `slot` of vehicle `veh`, as the game's own getters find it.
pub fn comp_in_slot(m: &dyn Mem, t: CompTables, veh: usize, slot: usize) -> Option<usize> {
    if m.u8(veh + ENTITY_TYPE)? != TYPE_VEHICLE {
        return None;
    }
    let id = m.u32(veh + ENTITY_ID)?;
    if id & 0x003e_0000 != 0x0004_0000 {
        return None;
    }
    let stride = m.u32(t.stride)? as usize;
    let idx = (id & 0x1_ffff) as usize;
    if idx == 0x1_ffff || !(1..=512).contains(&stride) || slot >= stride {
        return None;
    }
    let map = m.ptr(t.map)?;
    let pools = m.ptr(t.pools)?;
    let at = m.u16(map + 2 * (idx * stride + slot))?;
    if at == 0xffff {
        return None;
    }
    let pool = m.ptr(pools + slot * 16)?;
    let size = m.u64(pools + slot * 16 + 8)? as usize;
    if !(1..=0x4_0000).contains(&size) {
        return None;
    }
    pool.checked_add((at as usize).checked_mul(size)?)
}

/// The wheel objects of vehicle `veh`, in the game's order; each points back at `veh`.
pub fn wheels(m: &dyn Mem, t: CompTables, veh: usize) -> Option<Vec<usize>> {
    let comp = comp_in_slot(m, t, veh, SLOT_WHEELS)?;
    let count = m.u32(comp + WHEELS_COUNT)?;
    if count > MAX_WHEELS {
        return None;
    }
    if count == 0 {
        return Some(Vec::new());
    }
    let arr = m.ptr(comp + WHEELS_ARRAY)?;
    (0..count as usize)
        .map(|i| {
            let w = m.ptr(arr + 8 * i)?;
            (m.ptr(w + WHEEL_VEHICLE)? == veh).then_some(w)
        })
        .collect()
}

/// Wheel `index` of vehicle `veh`.
pub fn wheel(m: &dyn Mem, t: CompTables, veh: usize, index: i64) -> Option<usize> {
    let all = wheels(m, t, veh)?;
    all.get(usize::try_from(index).ok()?).copied()
}

/// A tyre's health: 1000 is whole, under 1000 burst, 0 gone (the game's reader `0x959860`).
pub fn tyre_health(m: &dyn Mem, wheel: usize) -> Option<f32> {
    let rec = m.ptr(wheel + WHEEL_TYRE)?;
    let value_at = match m.ptr(rec + 8) {
        Some(p) => p,
        None => m.ptr(m.ptr(rec)? + 0x10)? + 8,
    };
    let v = m.f32(value_at)? - m.f32(rec + 0x10)?;
    v.is_finite().then_some(v)
}

/// A finite float read.
pub fn finite(v: Option<f32>) -> Option<f32> {
    v.filter(|f| f.is_finite())
}

/// A vehicle handle as the game's functions take it.
#[repr(C, align(16))]
struct GameRef([u64; 2]);

/// Runs `f` with the vehicle behind `handle` (null or not a vehicle gives `None`), under the
/// game's script lock as natives run.
pub fn with_vehicle<R>(
    handle: [u64; 2],
    f: impl FnOnce(&GameMem, CompTables, &VehicleAccess, usize) -> Option<R>,
) -> Option<R> {
    let a = access()?;
    if handle == [0, 0] {
        return None;
    }
    let tables = CompTables {
        map: a.base + a.cv.veh_comp_map?,
        stride: a.base + a.cv.veh_comp_stride?,
        pools: a.base + a.cv.veh_comp_pools?,
    };
    let from_ref = a.base + a.cv.veh_from_ref?;
    let lock = match (
        a.cv.script_lock_object,
        a.cv.script_lock_enter,
        a.cv.script_lock_leave,
    ) {
        (Some(o), Some(e), Some(l)) => Some((a.base + o, a.base + e, a.base + l)),
        _ => None,
    };
    type LockFn = unsafe extern "C" fn(*mut u8);
    type FromRefFn = unsafe extern "C" fn(*const GameRef) -> usize;
    /// Leaves the script lock when dropped, so a panic inside `f` cannot keep it held.
    struct Held(Option<(usize, usize)>);
    impl Drop for Held {
        fn drop(&mut self) {
            if let Some((obj, leave)) = self.0 {
                // SAFETY: the resolved script lock, entered when this was made.
                unsafe { std::mem::transmute::<usize, LockFn>(leave)(obj as *mut u8) };
            }
        }
    }
    americasm_hook::ffi_guard("cfx_vehicle", None, || {
        let _held = Held(lock.map(|(obj, enter, leave)| {
            // SAFETY: the resolved script lock, left by `Held`.
            unsafe { std::mem::transmute::<usize, LockFn>(enter)(obj as *mut u8) };
            (obj, leave)
        }));
        let r = GameRef(handle);
        // SAFETY: the resolved `veh_from_ref`: null unless the handle is a live vehicle.
        let veh = unsafe { std::mem::transmute::<usize, FromRefFn>(from_ref)(&raw const r) };
        (veh >= 0x1_0000 && veh >> 47 == 0)
            .then_some(veh)
            .and_then(|veh| f(&GameMem, tables, &a, veh))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Sparse little-endian memory.
    #[derive(Default)]
    struct Fake(HashMap<usize, u8>);

    impl Fake {
        fn put(&mut self, at: usize, bytes: &[u8]) {
            for (i, b) in bytes.iter().enumerate() {
                self.0.insert(at + i, *b);
            }
        }
        fn get<const N: usize>(&self, at: usize) -> Option<[u8; N]> {
            let mut out = [0u8; N];
            for (i, o) in out.iter_mut().enumerate() {
                *o = *self.0.get(&(at + i))?;
            }
            Some(out)
        }
    }

    impl Mem for Fake {
        fn u8(&self, at: usize) -> Option<u8> {
            self.get::<1>(at).map(|b| b[0])
        }
        fn u16(&self, at: usize) -> Option<u16> {
            self.get(at).map(u16::from_le_bytes)
        }
        fn u32(&self, at: usize) -> Option<u32> {
            self.get(at).map(u32::from_le_bytes)
        }
        fn u64(&self, at: usize) -> Option<u64> {
            self.get(at).map(u64::from_le_bytes)
        }
    }

    const T: CompTables = CompTables {
        map: 0x10_0000,
        stride: 0x10_0010,
        pools: 0x10_0020,
    };
    const VEH: usize = 0x20_0000;
    const MAP: usize = 0x30_0000;
    const POOLS: usize = 0x40_0000;
    const POOL: usize = 0x50_0000;
    const ARR: usize = 0x60_0000;

    /// A car with entity index 3, a wheels component at pool element 2 and `n` wheels.
    fn car(n: u32) -> Fake {
        let mut m = Fake::default();
        m.put(VEH + ENTITY_TYPE, &[TYPE_VEHICLE]);
        m.put(VEH + ENTITY_ID, &(0x0004_0000u32 | 3).to_le_bytes());
        m.put(T.stride, &64u32.to_le_bytes());
        m.put(T.map, &(MAP as u64).to_le_bytes());
        m.put(T.pools, &(POOLS as u64).to_le_bytes());
        m.put(MAP + 2 * (3 * 64 + SLOT_WHEELS), &2u16.to_le_bytes());
        m.put(POOLS + SLOT_WHEELS * 16, &(POOL as u64).to_le_bytes());
        m.put(POOLS + SLOT_WHEELS * 16 + 8, &0x200u64.to_le_bytes());
        let comp = POOL + 2 * 0x200;
        m.put(comp + WHEELS_COUNT, &n.to_le_bytes());
        m.put(comp + WHEELS_ARRAY, &(ARR as u64).to_le_bytes());
        for i in 0..n as usize {
            let w = 0x70_0000 + i * 0x2000;
            m.put(ARR + 8 * i, &(w as u64).to_le_bytes());
            m.put(w + WHEEL_VEHICLE, &(VEH as u64).to_le_bytes());
            m.put(w + WHEEL_STEER, &(0.25f32 * i as f32).to_le_bytes());
            m.put(w + WHEEL_RADIUS, &0.36f32.to_le_bytes());
        }
        m
    }

    #[test]
    fn wheels_come_from_the_wheels_component_in_order() {
        let m = car(4);
        let all = wheels(&m, T, VEH).unwrap();
        assert_eq!(all.len(), 4);
        let w2 = wheel(&m, T, VEH, 2).unwrap();
        assert_eq!(m.f32(w2 + WHEEL_STEER), Some(0.5));
        assert_eq!(wheel(&m, T, VEH, 4), None);
        assert_eq!(wheel(&m, T, VEH, -1), None);
    }

    #[test]
    fn a_wheel_of_another_car_or_a_non_vehicle_reads_nothing() {
        let mut m = car(2);
        m.put(0x70_0000 + WHEEL_VEHICLE, &0x99_0000u64.to_le_bytes());
        assert_eq!(wheels(&m, T, VEH), None);
        let mut ped = car(2);
        ped.put(VEH + ENTITY_TYPE, &[1]);
        assert_eq!(wheels(&ped, T, VEH), None);
        let mut many = car(2);
        many.put(POOL + 2 * 0x200 + WHEELS_COUNT, &40u32.to_le_bytes());
        assert_eq!(wheels(&many, T, VEH), None);
    }

    #[test]
    fn components_in_other_slots_come_from_the_same_map() {
        let mut m = car(0);
        m.put(MAP + 2 * (3 * 64 + SLOT_ALARM), &5u16.to_le_bytes());
        m.put(POOLS + SLOT_ALARM * 16, &(0x90_0000u64).to_le_bytes());
        m.put(POOLS + SLOT_ALARM * 16 + 8, &0x40u64.to_le_bytes());
        assert_eq!(
            comp_in_slot(&m, T, VEH, SLOT_ALARM),
            Some(0x90_0000 + 5 * 0x40)
        );
        // No component in a slot (0xFFFF) and a slot past the stride read nothing.
        m.put(
            MAP + 2 * (3 * 64 + SLOT_CHEAT_POWER),
            &0xffffu16.to_le_bytes(),
        );
        assert_eq!(comp_in_slot(&m, T, VEH, SLOT_CHEAT_POWER), None);
        assert_eq!(comp_in_slot(&m, T, VEH, 64), None);
    }

    #[test]
    fn tyre_health_is_the_value_less_the_damage() {
        let mut m = car(1);
        let w = 0x70_0000;
        let rec = 0x80_0000;
        m.put(w + WHEEL_TYRE, &(rec as u64).to_le_bytes());
        m.put(rec + 8, &(0x81_0000u64).to_le_bytes());
        m.put(0x81_0000, &1000f32.to_le_bytes());
        m.put(rec + 0x10, &250f32.to_le_bytes());
        assert_eq!(tyre_health(&m, w), Some(750.0));
        // A null value pointer falls back to the shared record.
        m.put(rec + 8, &0u64.to_le_bytes());
        m.put(rec, &(0x82_0000u64).to_le_bytes());
        m.put(0x82_0000 + 0x10, &(0x83_0000u64).to_le_bytes());
        m.put(0x83_0000 + 8, &1000f32.to_le_bytes());
        assert_eq!(tyre_health(&m, w), Some(750.0));
    }
}
