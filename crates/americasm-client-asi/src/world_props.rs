//! Replicated world props (`SpawnWorldProp`) as real engine objects, made the way the game makes
//! its own (build b99f876b, ported from AmericanM's `objects.rs`).
//!
//! Found on b99f876b:
//! * `object_desc_init(desc, model index, entity type)` fills a creation description (0xa0
//!   bytes: rotation rows at +0x00/+0x10/+0x20, position at +0x30, model index at +0x4c, type at
//!   +0x60, population kind at +0x8c). `object_create_from_desc(desc)` makes the object and
//!   returns it. The game's own spawn clears bit 0 of +0x91 before that call, and then adds the
//!   object to the world with the same call as a new ped (`ped_post_create(entity, 0, 0)`).
//! * `object_delete(object, 1)` takes the object apart now. Without the `1` the game may park it
//!   in a ring of objects to reuse, where it stays standing (seen in a game test).
//! * Objects live in the pool behind the `object_pool` global (entity type 4). An entity handle
//!   is its pool slot (17 bits), type (5) and the slot's generation (10). A handle is good while
//!   the slot's word in the pool's flags (`[pool+0x28]`) has that generation from bit 17 on and
//!   all of the pool's "used" bits (`[pool+0x30]`).
//!
//! A prop is made when the local player comes within [`SHOW_WITHIN_M`] of it, kept where the
//! server has it (put back when knocked more than [`DRIFT_M`] away), and deleted when the server
//! drops it or the player goes past [`HIDE_BEYOND_M`]. Model loading goes through the game's
//! model streaming request by model index, asked again every [`ASK_EVERY`] for at most
//! [`MAX_ASKS`] times.

#![deny(unsafe_op_in_unsafe_fn)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, Instant};

use americasm_proto::NetEntityId;

use crate::discovery::{ResolvedWorld3dSync, ResolvedWorldSync};
use crate::world_sync::{
    ENTITY_HANDLE_OFF, MODEL_TYPE_PED, MODEL_TYPE_VEHICLE, ReplicatedWorldProp,
    engine_get_model_info_from_hash, engine_have_assets_loaded, engine_request_vehicle_model,
    engine_set_ped_pos, is_plausible_user_ptr, read_entity_pos, read_u8_safe, read_u32_safe,
    read_u64_safe,
};

/// Props closer than this are made.
pub const SHOW_WITHIN_M: f32 = 150.0;
/// Props farther than this are deleted again (more than [`SHOW_WITHIN_M`], so a player at the
/// edge does not make and delete one every tick).
pub const HIDE_BEYOND_M: f32 = 180.0;
/// How far an object may be from the server's position before it is put back.
pub const DRIFT_M: f32 = 0.25;
/// How often a model that is not loaded is asked for again, and at most how often.
pub const ASK_EVERY: Duration = Duration::from_secs(2);
pub const MAX_ASKS: u32 = 30;
/// Tries to make one prop before giving up on it for the session.
pub const MAX_TRIES: u32 = 3;
/// How often made objects are checked against the server's positions.
const CHECK_EVERY: Duration = Duration::from_millis(500);

const ENTITY_TYPE_OBJECT: u32 = 4;
const DESC_POSITION: usize = 0x30;
const DESC_POPULATION: usize = 0x8c;
const DESC_FLAGS: usize = 0x91;
/// A script's own population kind, which the game leaves alone (the default, 0xd, is ambient:
/// counted against a budget and removed as the game likes).
const POPULATION_SCRIPT: u16 = 7;
const MODEL_INFO_TYPE_OFF: usize = 0x99;
const MODEL_TYPE_MASK: u8 = 0x07;
/// Bit 0 of an object's +0xb0: the game is about to free it.
const GOING_OFF: usize = 0xb0;
const POOL_FLAGS_OFF: usize = 0x28;
const POOL_USED_OFF: usize = 0x30;

/// The right, forward and up rows of a matrix turned by `heading` radians about Z.
pub fn heading_rows(heading: f32) -> [[f32; 4]; 3] {
    let (s, c) = if heading.is_finite() {
        heading.sin_cos()
    } else {
        (0.0, 1.0)
    };
    [[c, s, 0.0, 0.0], [-s, c, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]]
}

/// Whether `handle` still names the object it was given for: `word` is its slot's word in the
/// pool's flags, `used` the pool's "used" bits.
pub fn handle_good(handle: u32, word: u32, used: u32) -> bool {
    (word >> 17) & 0x3ff == handle >> 22 && word & used == used
}

/// Planar-and-height distance between two points.
pub fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    (0..3).map(|i| (a[i] - b[i]).powi(2)).sum::<f32>().sqrt()
}

/// What to do about a model that is not loaded yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    First,
    Again,
    GiveUp,
    Wait,
}

/// The models asked for, by model index: when last and how often.
#[derive(Debug, Default)]
pub struct Asks(HashMap<u32, (Instant, u32)>);

impl Asks {
    /// Whether to ask for `model` now: once every [`ASK_EVERY`] until loaded, at most
    /// [`MAX_ASKS`] times. `GiveUp` comes once.
    pub fn due(&mut self, model: u32, now: Instant) -> Ask {
        let Some((last, times)) = self.0.get_mut(&model) else {
            self.0.insert(model, (now, 1));
            return Ask::First;
        };
        if *times > MAX_ASKS || now.saturating_duration_since(*last) < ASK_EVERY {
            return Ask::Wait;
        }
        *last = now;
        *times += 1;
        if *times > MAX_ASKS {
            Ask::GiveUp
        } else {
            Ask::Again
        }
    }

    /// `model` loaded: forget it.
    pub fn loaded(&mut self, model: u32) {
        self.0.remove(&model);
    }

    /// Whether `model` already exhausted [`MAX_ASKS`] requests without loading.
    pub fn timed_out(&self, model: u32) -> bool {
        self.0.get(&model).is_some_and(|(_, times)| *times > MAX_ASKS)
    }
}

/// Maximum number of lifecycle transition events retained when callers do not drain them.
const MAX_TRANSITION_LOG: usize = 512;
/// Maximum number of terminal [`PropLifecycleState::Retired`] records retained for inspection.
const MAX_RETAINED_RETIRED: usize = 256;

/// Explicit reason why a world prop stopped retrying for its current model hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PropFailureReason {
    /// Model hash is not registered in the game's model info table.
    MissingModel,
    /// Model hash resolved to a ped or vehicle model rather than a prop/object.
    InvalidModelType(u8),
    /// Model streaming requests reached [`MAX_ASKS`] without finishing.
    ModelLoadTimeout,
    /// Native object creation failed [`MAX_TRIES`] consecutive times.
    CreateFailed,
}

/// Explicit lifecycle state of a replicated world prop tracked by [`EnginePropMirror`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PropLifecycleState {
    /// Known from the server snapshot, awaiting streaming or retry.
    Registered,
    /// Within [`SHOW_WITHIN_M`] and actively waiting for engine model streaming to complete.
    Streamed,
    /// Active native engine object currently exists in the world.
    Rendered { handle: u32 },
    /// Present in the server snapshot, currently outside streaming distance.
    Culled,
    /// Throttled for the current model hash due to a permanent or exhausted failure.
    Failed(PropFailureReason),
    /// Removed from the server snapshot or mirror torn down; terminal state for that ID's run.
    Retired,
}

/// Snapshot of a tracked prop's lifecycle state, model generation, and consecutive failure count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PropLifecycleRecord {
    pub state: PropLifecycleState,
    pub model_hash: u64,
    pub model_generation: u32,
    pub consecutive_failures: u32,
}

/// Typed transition emitted whenever a prop changes lifecycle state or model generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PropLifecycleTransition {
    pub net_id: NetEntityId,
    pub from: Option<PropLifecycleState>,
    pub to: PropLifecycleState,
    pub model_hash: u64,
    pub model_generation: u32,
}

#[derive(Debug)]
struct Shown {
    object: usize,
    handle: u32,
    heading: f32,
    model_hash: u64,
}

/// Engine operations required by [`EnginePropMirror`], abstracted so lifecycle and retry logic
/// can be verified with deterministic unit tests without raw game memory.
trait PropBackend {
    fn model_info(&mut self, model_hash: u64) -> Option<(u32, u8)>;
    fn have_assets_loaded(&mut self, model_index: u32) -> bool;
    fn request_model(&mut self, model_index: u32);
    fn create_object(&mut self, model_index: u32, pos: [f32; 3], heading: f32) -> Option<(usize, u32)>;
    fn delete_object(&mut self, o: &Shown) -> &'static str;
    fn object_alive(&mut self, o: &Shown) -> bool;
    fn is_going_away(&mut self, object: usize) -> bool;
    fn read_pos(&mut self, object: usize) -> Option<[f32; 3]>;
    fn set_transform(&mut self, object: usize, pos: [f32; 3], heading: f32);
}

struct LivePropBackend<'a> {
    base: usize,
    ws: &'a ResolvedWorldSync,
    w3d: &'a ResolvedWorld3dSync,
}

impl PropBackend for LivePropBackend<'_> {
    fn model_info(&mut self, model_hash: u64) -> Option<(u32, u8)> {
        let (info, model_index, _) =
            unsafe { engine_get_model_info_from_hash(self.base, self.ws, model_hash) }?;
        let model_type = read_u8_safe(info + MODEL_INFO_TYPE_OFF).unwrap_or(0) & MODEL_TYPE_MASK;
        Some((model_index, model_type))
    }

    fn have_assets_loaded(&mut self, model_index: u32) -> bool {
        unsafe { engine_have_assets_loaded(self.base, self.ws, model_index) }
    }

    fn request_model(&mut self, model_index: u32) {
        unsafe { engine_request_vehicle_model(self.base, self.ws, model_index) };
    }

    fn create_object(
        &mut self,
        model_index: u32,
        pos: [f32; 3],
        heading: f32,
    ) -> Option<(usize, u32)> {
        let object = unsafe {
            create_object(self.base, self.w3d, self.ws, model_index, pos, heading)
        };
        let handle = read_u32_safe(object + ENTITY_HANDLE_OFF).filter(|_| object != 0)?;
        Some((object, handle))
    }

    fn delete_object(&mut self, o: &Shown) -> &'static str {
        unsafe { delete_object(self.base, self.w3d, o) }
    }

    fn object_alive(&mut self, o: &Shown) -> bool {
        object_alive(self.base, self.w3d, o)
    }

    fn is_going_away(&mut self, object: usize) -> bool {
        read_u8_safe(object + GOING_OFF).is_some_and(|b| b & 1 != 0)
    }

    fn read_pos(&mut self, object: usize) -> Option<[f32; 3]> {
        read_entity_pos(object)
    }

    fn set_transform(&mut self, object: usize, pos: [f32; 3], heading: f32) {
        unsafe {
            face(object, heading);
            engine_set_ped_pos(self.base, self.ws, object, pos, false, true);
        }
    }
}

/// The engine objects made for the server's world props.
#[derive(Debug, Default)]
pub struct EnginePropMirror {
    shown: BTreeMap<NetEntityId, Shown>,
    lifecycle: BTreeMap<NetEntityId, PropLifecycleRecord>,
    retired_order: VecDeque<NetEntityId>,
    transitions: VecDeque<PropLifecycleTransition>,
    asks: Asks,
    last_check: Option<Instant>,
}

impl EnginePropMirror {
    /// How many props stand in the world as engine objects.
    pub fn len(&self) -> usize {
        self.shown.len()
    }

    pub fn is_empty(&self) -> bool {
        self.shown.is_empty()
    }

    /// The engine objects standing in the world for synced props.
    pub fn object_ptrs(&self) -> impl Iterator<Item = usize> + '_ {
        self.shown.values().map(|s| s.object)
    }

    /// Current explicit lifecycle state for `id`, if it has been observed by this mirror.
    pub fn lifecycle_state(&self, id: NetEntityId) -> Option<PropLifecycleState> {
        self.lifecycle.get(&id).map(|rec| rec.state)
    }

    /// Current lifecycle record (state, model hash, model generation, consecutive failures) for
    /// `id`, if tracked.
    pub fn lifecycle_record(&self, id: NetEntityId) -> Option<PropLifecycleRecord> {
        self.lifecycle.get(&id).copied()
    }

    /// Read-only view of all tracked prop lifecycle records (active + recently retired).
    pub fn lifecycle_records(&self) -> &BTreeMap<NetEntityId, PropLifecycleRecord> {
        &self.lifecycle
    }

    /// Drains queued typed lifecycle transitions emitted since the previous drain.
    pub fn drain_transitions(&mut self) -> Vec<PropLifecycleTransition> {
        self.transitions.drain(..).collect()
    }

    fn push_transition(&mut self, tr: PropLifecycleTransition) {
        if self.transitions.len() >= MAX_TRANSITION_LOG {
            self.transitions.pop_front();
        }
        self.transitions.push_back(tr);
    }

    fn record_retired_retention(&mut self, id: NetEntityId) {
        self.retired_order.push_back(id);
        while self.retired_order.len() > MAX_RETAINED_RETIRED {
            if let Some(old_id) = self.retired_order.pop_front()
                && self
                    .lifecycle
                    .get(&old_id)
                    .is_some_and(|r| r.state == PropLifecycleState::Retired)
            {
                self.lifecycle.remove(&old_id);
            }
        }
    }

    fn set_state(&mut self, id: NetEntityId, next: PropLifecycleState) {
        let Some(rec) = self.lifecycle.get_mut(&id) else {
            return;
        };
        if rec.state == next {
            return;
        }
        let from = Some(rec.state);
        rec.state = next;
        let model_hash = rec.model_hash;
        let model_generation = rec.model_generation;
        self.push_transition(PropLifecycleTransition {
            net_id: id,
            from,
            to: next,
            model_hash,
            model_generation,
        });
        if next == PropLifecycleState::Retired {
            self.record_retired_retention(id);
        }
    }

    /// Ensures `id` has an active lifecycle record for `model_hash`, resetting consecutive failure
    /// state and advancing `model_generation` whenever `model_hash` changes or a retired ID is
    /// re-registered.
    fn ensure_registered(&mut self, id: NetEntityId, model_hash: u64) {
        match self.lifecycle.get_mut(&id) {
            None => {
                self.lifecycle.insert(
                    id,
                    PropLifecycleRecord {
                        state: PropLifecycleState::Registered,
                        model_hash,
                        model_generation: 1,
                        consecutive_failures: 0,
                    },
                );
                self.push_transition(PropLifecycleTransition {
                    net_id: id,
                    from: None,
                    to: PropLifecycleState::Registered,
                    model_hash,
                    model_generation: 1,
                });
            }
            Some(rec)
                if rec.state == PropLifecycleState::Retired || rec.model_hash != model_hash =>
            {
                let prev = rec.state;
                let next_gen = rec.model_generation.saturating_add(1);
                rec.state = PropLifecycleState::Registered;
                rec.model_hash = model_hash;
                rec.model_generation = next_gen;
                rec.consecutive_failures = 0;
                self.push_transition(PropLifecycleTransition {
                    net_id: id,
                    from: Some(prev),
                    to: PropLifecycleState::Registered,
                    model_hash,
                    model_generation: next_gen,
                });
            }
            Some(_) => {}
        }
    }

    fn retire_all_active(&mut self) {
        let active_ids: Vec<NetEntityId> = self
            .lifecycle
            .iter()
            .filter_map(|(&id, rec)| (rec.state != PropLifecycleState::Retired).then_some(id))
            .collect();
        for id in active_ids {
            self.set_state(id, PropLifecycleState::Retired);
        }
        self.asks = Asks::default();
        self.last_check = None;
    }

    /// Makes, keeps in place and deletes engine objects to match `props`.
    ///
    /// # Safety
    /// On the game's main script thread with the world running and `base` the game image.
    pub unsafe fn tick(
        &mut self,
        base: usize,
        ws: &ResolvedWorldSync,
        w3d: &ResolvedWorld3dSync,
        props: &BTreeMap<NetEntityId, ReplicatedWorldProp>,
        local_pos: [f32; 3],
        now: Instant,
    ) {
        let (Some(_), Some(_), Some(_), Some(_)) = (
            w3d.object_desc_init,
            w3d.object_create_from_desc,
            w3d.object_delete,
            w3d.object_pool,
        ) else {
            return;
        };
        let mut backend = LivePropBackend { base, ws, w3d };
        self.tick_with_backend(&mut backend, props, local_pos, now);
    }

    fn tick_with_backend<B: PropBackend>(
        &mut self,
        backend: &mut B,
        props: &BTreeMap<NetEntityId, ReplicatedWorldProp>,
        local_pos: [f32; 3],
        now: Instant,
    ) {
        let has_active_lifecycle = self
            .lifecycle
            .values()
            .any(|rec| rec.state != PropLifecycleState::Retired);
        if props.is_empty() && self.shown.is_empty() && !has_active_lifecycle {
            return;
        }
        if self
            .last_check
            .is_some_and(|t| now.saturating_duration_since(t) < CHECK_EVERY)
        {
            return;
        }
        self.last_check = Some(now);

        // Gone from the server, or far away: delete ours.
        let drop: Vec<(NetEntityId, bool)> = self
            .shown
            .keys()
            .filter_map(|&id| match props.get(&id) {
                None => Some((id, true)),
                Some(p) if dist(p.pos, local_pos) > HIDE_BEYOND_M => Some((id, false)),
                Some(_) => None,
            })
            .collect();
        for (id, removed_from_server) in drop {
            if let Some(o) = self.shown.remove(&id) {
                let how = backend.delete_object(&o);
                crate::diag_log::log("world_prop_removed", &format!("net_id={id:?} {how}"));
            }
            if removed_from_server {
                self.set_state(id, PropLifecycleState::Retired);
            } else {
                self.set_state(id, PropLifecycleState::Culled);
            }
        }

        // Retire any remaining active props that disappeared from the server snapshot (even if
        // they were culled, streaming, or failed rather than currently rendered).
        let retired_ids: Vec<NetEntityId> = self
            .lifecycle
            .iter()
            .filter_map(|(&id, rec)| {
                (rec.state != PropLifecycleState::Retired && !props.contains_key(&id)).then_some(id)
            })
            .collect();
        for id in retired_ids {
            self.set_state(id, PropLifecycleState::Retired);
        }

        for (&id, prop) in props {
            // If an already rendered prop swapped to a different model hash, delete the old native
            // object first so ensure_registered advances model_generation and respawns cleanly.
            if self
                .shown
                .get(&id)
                .is_some_and(|o| o.model_hash != prop.model_hash)
                && let Some(o) = self.shown.remove(&id)
            {
                let how = backend.delete_object(&o);
                crate::diag_log::log(
                    "world_prop_removed",
                    &format!("net_id={id:?} model_swap {how}"),
                );
            }

            self.ensure_registered(id, prop.model_hash);

            if let Some(o) = self.shown.get_mut(&id) {
                if !backend.object_alive(o) {
                    self.shown.remove(&id);
                    self.set_state(id, PropLifecycleState::Registered);
                    crate::diag_log::log(
                        "world_prop_lost",
                        &format!("net_id={id:?}: the game deleted it; made again"),
                    );
                    continue;
                }
                if backend.is_going_away(o.object) {
                    continue;
                }
                let at = backend.read_pos(o.object);
                if at.is_none_or(|a| dist(a, prop.pos) > DRIFT_M) || o.heading != prop.heading {
                    backend.set_transform(o.object, prop.pos, prop.heading);
                    o.heading = prop.heading;
                }
                continue;
            }

            let is_failed = self
                .lifecycle
                .get(&id)
                .is_some_and(|rec| matches!(rec.state, PropLifecycleState::Failed(_)));

            if dist(prop.pos, local_pos) > SHOW_WITHIN_M {
                if !is_failed {
                    self.set_state(id, PropLifecycleState::Culled);
                }
                continue;
            }

            if is_failed
                || self
                    .lifecycle
                    .get(&id)
                    .is_some_and(|rec| rec.consecutive_failures >= MAX_TRIES)
            {
                continue;
            }

            let Some((model_index, model_type)) = backend.model_info(prop.model_hash) else {
                if let Some(rec) = self.lifecycle.get_mut(&id) {
                    rec.consecutive_failures = MAX_TRIES;
                }
                self.set_state(
                    id,
                    PropLifecycleState::Failed(PropFailureReason::MissingModel),
                );
                crate::diag_log::log(
                    "world_prop_no_model",
                    &format!(
                        "net_id={id:?} model=0x{:016x}: not in this game",
                        prop.model_hash
                    ),
                );
                continue;
            };
            if model_type == MODEL_TYPE_PED || model_type == MODEL_TYPE_VEHICLE {
                if let Some(rec) = self.lifecycle.get_mut(&id) {
                    rec.consecutive_failures = MAX_TRIES;
                }
                self.set_state(
                    id,
                    PropLifecycleState::Failed(PropFailureReason::InvalidModelType(model_type)),
                );
                crate::diag_log::log(
                    "world_prop_no_model",
                    &format!(
                        "net_id={id:?} model=0x{:016x}: a ped or vehicle model (type {model_type})",
                        prop.model_hash
                    ),
                );
                continue;
            }
            if !backend.have_assets_loaded(model_index) {
                match self.asks.due(model_index, now) {
                    Ask::First | Ask::Again => {
                        backend.request_model(model_index);
                        self.set_state(id, PropLifecycleState::Streamed);
                    }
                    Ask::GiveUp => {
                        self.set_state(
                            id,
                            PropLifecycleState::Failed(PropFailureReason::ModelLoadTimeout),
                        );
                        crate::diag_log::log(
                            "world_prop_model_timeout",
                            &format!(
                                "model=0x{:016x} not loaded after {MAX_ASKS} requests",
                                prop.model_hash
                            ),
                        );
                    }
                    Ask::Wait => {
                        if self.asks.timed_out(model_index) {
                            self.set_state(
                                id,
                                PropLifecycleState::Failed(PropFailureReason::ModelLoadTimeout),
                            );
                        } else {
                            self.set_state(id, PropLifecycleState::Streamed);
                        }
                    }
                }
                continue;
            }
            self.asks.loaded(model_index);
            let Some((object, handle)) = backend.create_object(model_index, prop.pos, prop.heading)
            else {
                let exhausted = if let Some(rec) = self.lifecycle.get_mut(&id) {
                    rec.consecutive_failures = rec.consecutive_failures.saturating_add(1);
                    rec.consecutive_failures >= MAX_TRIES
                } else {
                    false
                };
                if exhausted {
                    self.set_state(
                        id,
                        PropLifecycleState::Failed(PropFailureReason::CreateFailed),
                    );
                } else {
                    self.set_state(id, PropLifecycleState::Registered);
                }
                crate::diag_log::log(
                    "world_prop_create_failed",
                    &format!("net_id={id:?} model=0x{:016x}", prop.model_hash),
                );
                continue;
            };
            if let Some(rec) = self.lifecycle.get_mut(&id) {
                rec.consecutive_failures = 0;
            }
            crate::diag_log::log(
                "world_prop_made",
                &format!(
                    "net_id={id:?} model=0x{:016x} index=0x{model_index:x} handle=0x{handle:08x} pos=[{:.1},{:.1},{:.1}]",
                    prop.model_hash, prop.pos[0], prop.pos[1], prop.pos[2]
                ),
            );
            let displaced: Vec<NetEntityId> = self
                .shown
                .iter()
                .filter_map(|(&other_id, o)| {
                    (other_id != id && o.object == object).then_some(other_id)
                })
                .collect();
            for other_id in displaced {
                self.shown.remove(&other_id);
                self.set_state(other_id, PropLifecycleState::Registered);
            }
            self.shown.insert(
                id,
                Shown {
                    object,
                    handle,
                    heading: prop.heading,
                    model_hash: prop.model_hash,
                },
            );
            self.set_state(id, PropLifecycleState::Rendered { handle });
        }
    }

    /// Deletes every object made here (leaving the server, detaching).
    ///
    /// # Safety
    /// As [`Self::tick`].
    pub unsafe fn remove_all(&mut self, base: usize, w3d: &ResolvedWorld3dSync) {
        for (_, o) in std::mem::take(&mut self.shown) {
            let _ = unsafe { delete_object(base, w3d, &o) };
        }
        self.retire_all_active();
    }

    /// Forgets the objects without touching the game (its world is gone).
    pub fn forget_all(&mut self) {
        self.shown.clear();
        self.retire_all_active();
    }
}

/// Whether the object we made is still ours: it holds the handle it had, and the pool has not
/// freed or reused the slot.
fn object_alive(base: usize, w3d: &ResolvedWorld3dSync, o: &Shown) -> bool {
    if read_u32_safe(o.object + ENTITY_HANDLE_OFF) != Some(o.handle) {
        return false;
    }
    let Some(pool_rva) = w3d.object_pool else {
        return false;
    };
    let word = || {
        let pool = crate::runtime::untag_ptr(read_u64_safe(base + pool_rva)?);
        if !is_plausible_user_ptr(pool) {
            return None;
        }
        let flags = crate::runtime::untag_ptr(read_u64_safe(pool + POOL_FLAGS_OFF)?);
        if !is_plausible_user_ptr(flags) {
            return None;
        }
        let word = read_u32_safe(flags + (o.handle & 0x1_ffff) as usize * 4)?;
        Some((word, read_u32_safe(pool + POOL_USED_OFF)?))
    };
    word().is_some_and(|(word, used)| handle_good(o.handle, word, used))
}

/// Turns the object to `heading`: the rotation rows of its matrix at +0x40.
///
/// # Safety
/// `object` is a live entity, on the main thread.
unsafe fn face(object: usize, heading: f32) {
    let m = (object + 0x40) as *mut f32;
    for (r, row) in heading_rows(heading).iter().enumerate() {
        for (j, v) in row.iter().take(3).enumerate() {
            unsafe { m.add(r * 4 + j).write_volatile(*v) };
        }
    }
}

#[repr(C, align(16))]
struct Desc([u8; 0xc0]);

/// Makes an object of model `index` at `pos`, adds it to the world and puts it in place.
/// Returns the object, or 0.
///
/// # Safety
/// On the main thread with the world running and the model loaded.
unsafe fn create_object(
    base: usize,
    w3d: &ResolvedWorld3dSync,
    ws: &ResolvedWorldSync,
    index: u32,
    pos: [f32; 3],
    heading: f32,
) -> usize {
    let (Some(init_rva), Some(create_rva)) = (w3d.object_desc_init, w3d.object_create_from_desc)
    else {
        return 0;
    };
    let mut d = Desc([0; 0xc0]);
    let at = d.0.as_mut_ptr() as usize;
    type InitFn = unsafe extern "C" fn(usize, u32, u32) -> usize;
    type CreateFn = unsafe extern "C" fn(usize) -> usize;
    type AddFn = unsafe extern "C" fn(usize, u32, u32);
    let object = unsafe {
        let init: InitFn = std::mem::transmute(base + init_rva);
        init(at, index, ENTITY_TYPE_OBJECT);
        for (r, row) in heading_rows(heading).iter().enumerate() {
            for (j, v) in row.iter().enumerate() {
                ((at + r * 16 + j * 4) as *mut f32).write(*v);
            }
        }
        for (j, v) in pos.iter().enumerate() {
            ((at + DESC_POSITION + j * 4) as *mut f32).write(*v);
        }
        ((at + DESC_POPULATION) as *mut u16).write(POPULATION_SCRIPT);
        let flags = (at + DESC_FLAGS) as *mut u8;
        flags.write(flags.read() & !1);
        let create: CreateFn = std::mem::transmute(base + create_rva);
        crate::runtime::untag_ptr(create(at) as u64)
    };
    if !is_plausible_user_ptr(object) {
        return 0;
    }
    unsafe {
        let add: AddFn = std::mem::transmute(base + ws.ped_post_create);
        add(object, 0, 0);
        engine_set_ped_pos(base, ws, object, pos, true, true);
        face(object, heading);
    }
    object
}

/// Deletes an object we made, if it is still ours. Says what came of it.
///
/// # Safety
/// On the main thread.
unsafe fn delete_object(base: usize, w3d: &ResolvedWorld3dSync, o: &Shown) -> &'static str {
    if !object_alive(base, w3d, o) {
        return "the game had deleted it";
    }
    let Some(delete_rva) = w3d.object_delete else {
        return "no delete function";
    };
    type DeleteFn = unsafe extern "C" fn(usize, u32);
    unsafe {
        let f: DeleteFn = std::mem::transmute(base + delete_rva);
        f(o.object, 1);
    }
    if object_alive(base, w3d, o) {
        "delete queued"
    } else {
        "deleted"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODEL_GOOD_A: u64 = 0x1111_2222_3333_4444;
    const MODEL_GOOD_B: u64 = 0x5555_6666_7777_8888;
    const MODEL_MISSING: u64 = 0xDEAD_BEEF_0000_0001;
    const MODEL_BROKEN_CREATE: u64 = 0xDEAD_BEEF_0000_0002;
    const MODEL_TYPE_OBJECT: u8 = 1;

    struct FakePropBackend {
        models: HashMap<u64, (u32, u8)>,
        loaded: HashMap<u32, bool>,
        fail_create_for: HashMap<u32, u32>,
        next_obj: usize,
        next_handle: u32,
        live_objects: HashMap<usize, (u32, [f32; 3], f32)>,
        create_calls: u32,
        delete_calls: u32,
        request_calls: u32,
    }

    impl FakePropBackend {
        fn new() -> Self {
            let mut models = HashMap::new();
            models.insert(MODEL_GOOD_A, (101, MODEL_TYPE_OBJECT));
            models.insert(MODEL_GOOD_B, (102, MODEL_TYPE_OBJECT));
            models.insert(MODEL_BROKEN_CREATE, (103, MODEL_TYPE_OBJECT));
            let mut loaded = HashMap::new();
            loaded.insert(101, true);
            loaded.insert(102, true);
            loaded.insert(103, true);
            let mut fail_create_for = HashMap::new();
            fail_create_for.insert(103, u32::MAX);
            Self {
                models,
                loaded,
                fail_create_for,
                next_obj: 0x10_0000,
                next_handle: 0x0008_0001,
                live_objects: HashMap::new(),
                create_calls: 0,
                delete_calls: 0,
                request_calls: 0,
            }
        }
    }

    impl PropBackend for FakePropBackend {
        fn model_info(&mut self, model_hash: u64) -> Option<(u32, u8)> {
            self.models.get(&model_hash).copied()
        }

        fn have_assets_loaded(&mut self, model_index: u32) -> bool {
            self.loaded.get(&model_index).copied().unwrap_or(false)
        }

        fn request_model(&mut self, _model_index: u32) {
            self.request_calls += 1;
        }

        fn create_object(
            &mut self,
            model_index: u32,
            pos: [f32; 3],
            heading: f32,
        ) -> Option<(usize, u32)> {
            self.create_calls += 1;
            if let Some(remaining_fails) = self.fail_create_for.get_mut(&model_index)
                && *remaining_fails > 0
            {
                if *remaining_fails != u32::MAX {
                    *remaining_fails -= 1;
                }
                return None;
            }
            let obj = self.next_obj;
            self.next_obj += 0x100;
            let handle = self.next_handle;
            self.next_handle += 1;
            self.live_objects.insert(obj, (handle, pos, heading));
            Some((obj, handle))
        }

        fn delete_object(&mut self, o: &Shown) -> &'static str {
            self.delete_calls += 1;
            if self.live_objects.remove(&o.object).is_some() {
                "deleted"
            } else {
                "the game had deleted it"
            }
        }

        fn object_alive(&mut self, o: &Shown) -> bool {
            self.live_objects
                .get(&o.object)
                .is_some_and(|(h, _, _)| *h == o.handle)
        }

        fn is_going_away(&mut self, _object: usize) -> bool {
            false
        }

        fn read_pos(&mut self, object: usize) -> Option<[f32; 3]> {
            self.live_objects.get(&object).map(|(_, p, _)| *p)
        }

        fn set_transform(&mut self, object: usize, pos: [f32; 3], heading: f32) {
            if let Some((_, p, h)) = self.live_objects.get_mut(&object) {
                *p = pos;
                *h = heading;
            }
        }
    }

    fn make_prop(net_id: NetEntityId, model_hash: u64, pos: [f32; 3]) -> ReplicatedWorldProp {
        ReplicatedWorldProp {
            net_id,
            model_hash,
            pos,
            heading: 0.0,
            frozen: true,
            routing_bucket: 0,
            owner_resource: "test-resource".to_owned(),
            meta_json: "{}".to_owned(),
        }
    }

    #[test]
    fn b01_five_distance_cull_visits_spawn_prop_every_time() {
        let mut mirror = EnginePropMirror::default();
        let mut backend = FakePropBackend::new();
        let prop_id = NetEntityId(42);
        let mut props = BTreeMap::new();
        props.insert(prop_id, make_prop(prop_id, MODEL_GOOD_A, [0.0, 0.0, 10.0]));

        let mut now = Instant::now();
        let near = [10.0, 0.0, 10.0];
        let far = [HIDE_BEYOND_M + 50.0, 0.0, 10.0];

        for visit in 1..=5u32 {
            now += CHECK_EVERY;
            mirror.tick_with_backend(&mut backend, &props, near, now);
            assert_eq!(
                mirror.len(),
                1,
                "visit {visit}: prop must spawn after prior successful visits + distance culls"
            );
            assert_eq!(backend.create_calls, visit);

            now += CHECK_EVERY;
            mirror.tick_with_backend(&mut backend, &props, far, now);
            assert_eq!(mirror.len(), 0, "visit {visit}: prop must cull beyond HIDE_BEYOND_M");
            assert_eq!(backend.delete_calls, visit);
        }
    }

    #[test]
    fn b01_transient_failures_reset_after_success() {
        let mut mirror = EnginePropMirror::default();
        let mut backend = FakePropBackend::new();
        // Fail twice, then succeed on 3rd attempt.
        backend.fail_create_for.insert(101, 2);

        let prop_id = NetEntityId(43);
        let mut props = BTreeMap::new();
        props.insert(prop_id, make_prop(prop_id, MODEL_GOOD_A, [0.0, 0.0, 10.0]));

        let mut now = Instant::now();
        let near = [5.0, 0.0, 10.0];
        let far = [HIDE_BEYOND_M + 50.0, 0.0, 10.0];

        for _ in 0..2 {
            now += CHECK_EVERY;
            mirror.tick_with_backend(&mut backend, &props, near, now);
            assert_eq!(mirror.len(), 0);
        }
        // 3rd try succeeds
        now += CHECK_EVERY;
        mirror.tick_with_backend(&mut backend, &props, near, now);
        assert_eq!(mirror.len(), 1);

        // Distance cull and return with 2 more transient failures -> must still succeed on 3rd try
        now += CHECK_EVERY;
        mirror.tick_with_backend(&mut backend, &props, far, now);
        assert_eq!(mirror.len(), 0);

        backend.fail_create_for.insert(101, 2);
        for _ in 0..2 {
            now += CHECK_EVERY;
            mirror.tick_with_backend(&mut backend, &props, near, now);
            assert_eq!(mirror.len(), 0);
        }
        now += CHECK_EVERY;
        mirror.tick_with_backend(&mut backend, &props, near, now);
        assert_eq!(
            mirror.len(),
            1,
            "consecutive failure budget must reset after prior success"
        );
    }

    #[test]
    fn b01_model_generation_change_clears_failure_throttle() {
        let mut mirror = EnginePropMirror::default();
        let mut backend = FakePropBackend::new();
        let prop_id = NetEntityId(44);
        let mut props = BTreeMap::new();
        props.insert(prop_id, make_prop(prop_id, MODEL_MISSING, [0.0, 0.0, 10.0]));

        let mut now = Instant::now();
        let near = [0.0, 0.0, 10.0];

        // First tick hits missing model -> throttled.
        now += CHECK_EVERY;
        mirror.tick_with_backend(&mut backend, &props, near, now);
        assert_eq!(mirror.len(), 0);

        // Model hash changes to a valid object model -> must clear throttle and spawn.
        props.insert(prop_id, make_prop(prop_id, MODEL_GOOD_B, [0.0, 0.0, 10.0]));
        now += CHECK_EVERY;
        mirror.tick_with_backend(&mut backend, &props, near, now);
        assert_eq!(
            mirror.len(),
            1,
            "changing prop model_hash must reset prior failure throttle"
        );
    }

    #[test]
    fn b01_broken_model_still_throttles_after_max_tries() {
        let mut mirror = EnginePropMirror::default();
        let mut backend = FakePropBackend::new();
        let prop_id = NetEntityId(45);
        let mut props = BTreeMap::new();
        props.insert(
            prop_id,
            make_prop(prop_id, MODEL_BROKEN_CREATE, [0.0, 0.0, 10.0]),
        );

        let mut now = Instant::now();
        let near = [0.0, 0.0, 10.0];
        for _ in 0..(MAX_TRIES + 3) {
            now += CHECK_EVERY;
            mirror.tick_with_backend(&mut backend, &props, near, now);
        }
        assert_eq!(mirror.len(), 0);
        assert_eq!(
            backend.create_calls, MAX_TRIES,
            "genuinely broken model must stop retrying after MAX_TRIES consecutive failures"
        );
        assert_eq!(
            mirror.lifecycle_state(prop_id),
            Some(PropLifecycleState::Failed(PropFailureReason::CreateFailed))
        );
    }

    #[test]
    fn x08_lifecycle_transitions_registered_streamed_rendered_culled_and_retired() {
        let mut mirror = EnginePropMirror::default();
        let mut backend = FakePropBackend::new();
        // Model A starts unloaded so we observe Registered -> Streamed -> Rendered.
        backend.loaded.insert(101, false);

        let prop_id = NetEntityId(100);
        let mut props = BTreeMap::new();
        props.insert(prop_id, make_prop(prop_id, MODEL_GOOD_A, [0.0, 0.0, 10.0]));

        let mut now = Instant::now();
        let near = [5.0, 0.0, 10.0];
        let far = [HIDE_BEYOND_M + 40.0, 0.0, 10.0];

        // 1. In range, model not yet loaded -> Registered -> Streamed.
        now += CHECK_EVERY;
        mirror.tick_with_backend(&mut backend, &props, near, now);
        assert_eq!(mirror.lifecycle_state(prop_id), Some(PropLifecycleState::Streamed));
        assert_eq!(backend.request_calls, 1);

        // 2. Model finishes loading -> Rendered with live handle.
        backend.loaded.insert(101, true);
        now += CHECK_EVERY;
        mirror.tick_with_backend(&mut backend, &props, near, now);
        let rendered_handle = match mirror.lifecycle_state(prop_id) {
            Some(PropLifecycleState::Rendered { handle }) => handle,
            other => panic!("expected Rendered, got {other:?}"),
        };
        assert_eq!(
            mirror.lifecycle_record(prop_id),
            Some(PropLifecycleRecord {
                state: PropLifecycleState::Rendered {
                    handle: rendered_handle,
                },
                model_hash: MODEL_GOOD_A,
                model_generation: 1,
                consecutive_failures: 0,
            })
        );

        // 3. Player leaves beyond HIDE_BEYOND_M -> Culled.
        now += CHECK_EVERY;
        mirror.tick_with_backend(&mut backend, &props, far, now);
        assert_eq!(mirror.lifecycle_state(prop_id), Some(PropLifecycleState::Culled));
        assert_eq!(mirror.len(), 0);

        // 4. Player returns -> Rendered again.
        now += CHECK_EVERY;
        mirror.tick_with_backend(&mut backend, &props, near, now);
        assert!(matches!(
            mirror.lifecycle_state(prop_id),
            Some(PropLifecycleState::Rendered { .. })
        ));

        // 5. Server removes prop (e.g. resource stop) -> terminal Retired.
        props.clear();
        now += CHECK_EVERY;
        mirror.tick_with_backend(&mut backend, &props, near, now);
        assert_eq!(mirror.lifecycle_state(prop_id), Some(PropLifecycleState::Retired));
        assert_eq!(mirror.len(), 0);

        let states: Vec<PropLifecycleState> = mirror
            .drain_transitions()
            .into_iter()
            .map(|t| t.to)
            .collect();
        assert_eq!(states.len(), 6);
        assert_eq!(states[0], PropLifecycleState::Registered);
        assert_eq!(states[1], PropLifecycleState::Streamed);
        assert!(matches!(states[2], PropLifecycleState::Rendered { .. }));
        assert_eq!(states[3], PropLifecycleState::Culled);
        assert!(matches!(states[4], PropLifecycleState::Rendered { .. }));
        assert_eq!(states[5], PropLifecycleState::Retired);
    }

    #[test]
    fn x08_distinguishes_missing_model_wrong_type_timeout_create_failure_and_cull() {
        let mut mirror = EnginePropMirror::default();
        let mut backend = FakePropBackend::new();

        const MODEL_VEHICLE: u64 = 0xCAFE_0001;
        const MODEL_STUCK_STREAM: u64 = 0xCAFE_0002;
        backend.models.insert(MODEL_VEHICLE, (201, MODEL_TYPE_VEHICLE));
        backend.loaded.insert(201, true);
        backend.models.insert(MODEL_STUCK_STREAM, (202, MODEL_TYPE_OBJECT));
        backend.loaded.insert(202, false);

        let id_missing = NetEntityId(201);
        let id_vehicle = NetEntityId(202);
        let id_timeout = NetEntityId(203);
        let id_create = NetEntityId(204);
        let id_culled = NetEntityId(205);

        let mut props = BTreeMap::new();
        props.insert(id_missing, make_prop(id_missing, MODEL_MISSING, [0.0, 0.0, 0.0]));
        props.insert(id_vehicle, make_prop(id_vehicle, MODEL_VEHICLE, [1.0, 0.0, 0.0]));
        props.insert(
            id_timeout,
            make_prop(id_timeout, MODEL_STUCK_STREAM, [2.0, 0.0, 0.0]),
        );
        props.insert(
            id_create,
            make_prop(id_create, MODEL_BROKEN_CREATE, [3.0, 0.0, 0.0]),
        );
        props.insert(
            id_culled,
            make_prop(id_culled, MODEL_GOOD_A, [SHOW_WITHIN_M + 50.0, 0.0, 0.0]),
        );

        let mut now = Instant::now();
        let near = [0.0, 0.0, 0.0];
        for _ in 0..=(MAX_ASKS + 1) {
            now += ASK_EVERY;
            mirror.tick_with_backend(&mut backend, &props, near, now);
        }

        assert_eq!(
            mirror.lifecycle_state(id_missing),
            Some(PropLifecycleState::Failed(PropFailureReason::MissingModel))
        );
        assert_eq!(
            mirror.lifecycle_state(id_vehicle),
            Some(PropLifecycleState::Failed(
                PropFailureReason::InvalidModelType(MODEL_TYPE_VEHICLE)
            ))
        );
        assert_eq!(
            mirror.lifecycle_state(id_timeout),
            Some(PropLifecycleState::Failed(
                PropFailureReason::ModelLoadTimeout
            ))
        );
        assert_eq!(
            mirror.lifecycle_state(id_create),
            Some(PropLifecycleState::Failed(PropFailureReason::CreateFailed))
        );
        assert_eq!(
            mirror.lifecycle_state(id_culled),
            Some(PropLifecycleState::Culled)
        );

        // Resource stop removes all props -> every ID (including culled and failed ones) reaches Retired.
        props.clear();
        now += CHECK_EVERY;
        mirror.tick_with_backend(&mut backend, &props, near, now);
        for id in [id_missing, id_vehicle, id_timeout, id_create, id_culled] {
            assert_eq!(
                mirror.lifecycle_state(id),
                Some(PropLifecycleState::Retired),
                "prop {id:?} must reach terminal Retired state on server removal"
            );
        }
    }

    #[test]
    fn x08_rendered_model_swap_replaces_object_and_bumps_generation() {
        let mut mirror = EnginePropMirror::default();
        let mut backend = FakePropBackend::new();
        let prop_id = NetEntityId(301);
        let mut props = BTreeMap::new();
        props.insert(prop_id, make_prop(prop_id, MODEL_GOOD_A, [0.0, 0.0, 0.0]));

        let mut now = Instant::now();
        now += CHECK_EVERY;
        mirror.tick_with_backend(&mut backend, &props, [0.0, 0.0, 0.0], now);
        let rec1 = mirror.lifecycle_record(prop_id).unwrap();
        assert_eq!(rec1.model_generation, 1);
        assert_eq!(rec1.model_hash, MODEL_GOOD_A);
        assert!(matches!(rec1.state, PropLifecycleState::Rendered { .. }));

        // Swap to MODEL_GOOD_B on the same NetEntityId.
        props.insert(prop_id, make_prop(prop_id, MODEL_GOOD_B, [0.0, 0.0, 0.0]));
        now += CHECK_EVERY;
        mirror.tick_with_backend(&mut backend, &props, [0.0, 0.0, 0.0], now);
        let rec2 = mirror.lifecycle_record(prop_id).unwrap();
        assert_eq!(rec2.model_generation, 2);
        assert_eq!(rec2.model_hash, MODEL_GOOD_B);
        assert_eq!(rec2.consecutive_failures, 0);
        assert!(matches!(rec2.state, PropLifecycleState::Rendered { .. }));
        assert_ne!(rec1.state, rec2.state);
        assert_eq!(backend.delete_calls, 1);
        assert_eq!(backend.create_calls, 2);
    }

    #[test]
    fn x08_forget_all_and_engine_deletion_retire_or_recover_cleanly() {
        let mut mirror = EnginePropMirror::default();
        let mut backend = FakePropBackend::new();
        let prop_id = NetEntityId(401);
        let mut props = BTreeMap::new();
        props.insert(prop_id, make_prop(prop_id, MODEL_GOOD_A, [0.0, 0.0, 0.0]));

        let mut now = Instant::now();
        now += CHECK_EVERY;
        mirror.tick_with_backend(&mut backend, &props, [0.0, 0.0, 0.0], now);
        assert!(matches!(
            mirror.lifecycle_state(prop_id),
            Some(PropLifecycleState::Rendered { .. })
        ));

        // Simulate engine deleting the object out from under the mirror -> transitions to Registered,
        // then respawns cleanly on the following tick without losing retry budget.
        backend.live_objects.clear();
        now += CHECK_EVERY;
        mirror.tick_with_backend(&mut backend, &props, [0.0, 0.0, 0.0], now);
        assert_eq!(
            mirror.lifecycle_state(prop_id),
            Some(PropLifecycleState::Registered)
        );
        now += CHECK_EVERY;
        mirror.tick_with_backend(&mut backend, &props, [0.0, 0.0, 0.0], now);
        assert!(matches!(
            mirror.lifecycle_state(prop_id),
            Some(PropLifecycleState::Rendered { .. })
        ));

        // World teardown via forget_all retires all active IDs without touching engine memory.
        let deletes_before = backend.delete_calls;
        mirror.forget_all();
        assert_eq!(backend.delete_calls, deletes_before);
        assert_eq!(mirror.len(), 0);
        assert_eq!(
            mirror.lifecycle_state(prop_id),
            Some(PropLifecycleState::Retired)
        );
    }

    #[test]
    fn x08_retired_retention_and_transition_log_remain_bounded() {
        let mut mirror = EnginePropMirror::default();
        let mut backend = FakePropBackend::new();
        let mut now = Instant::now();

        for idx in 1..=(MAX_RETAINED_RETIRED as u32 + 40) {
            let id = NetEntityId(10_000 + idx);
            let mut props = BTreeMap::new();
            props.insert(id, make_prop(id, MODEL_GOOD_A, [0.0, 0.0, 0.0]));
            now += CHECK_EVERY;
            mirror.tick_with_backend(&mut backend, &props, [0.0, 0.0, 0.0], now);
            props.clear();
            now += CHECK_EVERY;
            mirror.tick_with_backend(&mut backend, &props, [0.0, 0.0, 0.0], now);
        }

        assert!(mirror.lifecycle_records().len() <= MAX_RETAINED_RETIRED);
        let drained = mirror.drain_transitions();
        assert!(drained.len() <= MAX_TRANSITION_LOG);
        assert!(mirror.drain_transitions().is_empty());
    }
}
