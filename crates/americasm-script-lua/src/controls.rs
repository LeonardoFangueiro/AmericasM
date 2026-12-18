//! FiveM-style control (input) state for client Lua: `IsControlPressed(group, control)` and
//! friends, `DisableControlAction`, and the frame/tick bookkeeping behind them.
//!
//! The control indices (`INPUT_*`, 0..=360) and their default keyboard, mouse and pad inputs come
//! from the public FiveM controls reference, kept as data in `fivem_controls.txt`. The host feeds
//! one [`ControlFrame`] per game frame (keys down, pad buttons, wheel), and the script runtime
//! calls [`ControlState::begin_tick`] before each script tick: what happened between two ticks is
//! what the scripts see during the second one, so a press shorter than a tick is still reported
//! once by `IsControlJustPressed`.
//!
//! Disabling is per script tick, as in FiveM: `DisableControlAction` lasts until the next tick
//! starts, so a script disables a control by calling it every tick. While disabled,
//! `IsControlPressed` reports the control up and `IsDisabledControlPressed` still reads it.
//! [`ControlState::block_masks`] turns the disabled controls into the keys and pad buttons the
//! host hides from the game.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Highest control index in the table.
pub const MAX_CONTROL_ID: usize = 360;

const CONTROLS_DATA: &str = include_str!("fivem_controls.txt");

/// Input indices: `0..256` Windows virtual keys, then pad buttons, the triggers and the wheel.
const PAD_BASE: usize = 256;
/// GameInput gamepad button bits (`Menu`/START = 0x1 ... right stick click = 0x2000).
const PAD_BUTTON_BITS: usize = 14;
const INPUT_LT: usize = PAD_BASE + PAD_BUTTON_BITS;
const INPUT_RT: usize = INPUT_LT + 1;
const INPUT_WHEEL_UP: usize = INPUT_RT + 1;
const INPUT_WHEEL_DOWN: usize = INPUT_WHEEL_UP + 1;
const INPUT_COUNT: usize = INPUT_WHEEL_DOWN + 1;
const INPUT_WORDS: usize = INPUT_COUNT.div_ceil(64);

/// A trigger counts as a button press past this.
pub const TRIGGER_PRESS: f32 = 0.5;

/// How long a published block set stays valid without a new script tick.
pub const BLOCK_STALE_AFTER: Duration = Duration::from_millis(500);

const VK_ESCAPE: usize = 0x1B;

/// A set of inputs (keys, pad buttons, triggers, wheel steps).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputSet([u64; INPUT_WORDS]);

impl InputSet {
    pub fn insert(&mut self, i: usize) {
        if i < INPUT_COUNT {
            self.0[i / 64] |= 1 << (i % 64);
        }
    }

    pub fn contains(&self, i: usize) -> bool {
        i < INPUT_COUNT && self.0[i / 64] & (1 << (i % 64)) != 0
    }

    pub fn is_empty(&self) -> bool {
        self.0.iter().all(|w| *w == 0)
    }

    fn intersects(&self, o: &InputSet) -> bool {
        self.0.iter().zip(o.0.iter()).any(|(a, b)| a & b != 0)
    }

    fn or(mut self, o: &InputSet) -> InputSet {
        for (a, b) in self.0.iter_mut().zip(o.0.iter()) {
            *a |= b;
        }
        self
    }

    fn and_not(mut self, o: &InputSet) -> InputSet {
        for (a, b) in self.0.iter_mut().zip(o.0.iter()) {
            *a &= !b;
        }
        self
    }

    fn and(mut self, o: &InputSet) -> InputSet {
        for (a, b) in self.0.iter_mut().zip(o.0.iter()) {
            *a &= b;
        }
        self
    }

    fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        (0..INPUT_COUNT).filter(|i| self.contains(*i))
    }
}

/// One control of the table.
#[derive(Debug, Clone)]
pub struct ControlDef {
    pub id: u16,
    pub name: &'static str,
    /// Keyboard and mouse column of the reference, as written there.
    pub keyboard: &'static str,
    /// Pad column of the reference.
    pub pad: &'static str,
    /// The inputs that press it.
    pub inputs: InputSet,
}

/// Movement axes whose keyboard column names only one side: the other key is added, and
/// `GetControlNormal` reads -1 for the first key, +1 for the second.
const KEY_AXES: &[(u16, usize, usize)] = &[
    (9, 0x41, 0x44),   // SCRIPTED_FLY_LR: A / D
    (30, 0x41, 0x44),  // MOVE_LR
    (59, 0x41, 0x44),  // VEH_MOVE_LR
    (146, 0x41, 0x44), // PARACHUTE_TURN_LR
    (195, 0x41, 0x44), // FRONTEND_AXIS_X
    (218, 0x41, 0x44), // SCRIPT_LEFT_AXIS_X
    (8, 0x57, 0x53),   // SCRIPTED_FLY_UD: W / S
    (31, 0x57, 0x53),  // MOVE_UD
    (149, 0x57, 0x53), // PARACHUTE_PITCH_UD
    (196, 0x57, 0x53), // FRONTEND_AXIS_Y
    (219, 0x57, 0x53), // SCRIPT_LEFT_AXIS_Y
];

/// Raw mouse counts in one frame that read as 1.0 on a look axis. Faster movement reads more,
/// as the mouse does in the game.
pub const MOUSE_COUNTS_PER_UNIT: f32 = 40.0;
/// Stick positions below this read 0.
pub const STICK_DEAD_ZONE: f32 = 0.15;

/// Which side of an axis a control reads.
#[derive(Clone, Copy)]
enum Part {
    Both,
    Positive,
    Negative,
}

impl Part {
    fn of(self, v: f32) -> f32 {
        match self {
            Part::Both => v,
            Part::Positive => v.max(0.0),
            Part::Negative => (-v).max(0.0),
        }
    }
}

/// Look axes: the mouse, or the right stick. Axis 0 is right positive, 1 is down positive.
const LOOK_AXES: &[(u16, usize, Part)] = &[
    (1, 0, Part::Both),     // LOOK_LR
    (2, 1, Part::Both),     // LOOK_UD
    (3, 1, Part::Negative), // LOOK_UP_ONLY
    (4, 1, Part::Positive), // LOOK_DOWN_ONLY
    (5, 0, Part::Negative), // LOOK_LEFT_ONLY
    (6, 0, Part::Positive), // LOOK_RIGHT_ONLY
    (12, 1, Part::Both),    // WEAPON_WHEEL_UD
    (13, 0, Part::Both),    // WEAPON_WHEEL_LR
    (66, 0, Part::Both),    // VEH_GUN_LR
    (67, 1, Part::Both),    // VEH_GUN_UD
    (95, 1, Part::Both),    // VEH_CINEMATIC_UD
    (98, 0, Part::Both),    // VEH_CINEMATIC_LR
    (220, 0, Part::Both),   // SCRIPT_RIGHT_AXIS_X
    (221, 1, Part::Both),   // SCRIPT_RIGHT_AXIS_Y
    (290, 0, Part::Both),   // SCALED_LOOK_LR
    (291, 1, Part::Both),   // SCALED_LOOK_UD
];

/// The input a keyboard/mouse name of the reference stands for: `Some(None)` for names with no
/// button (mouse movement, `(NONE)`), `None` for names this table does not know.
fn keyboard_input(name: &str) -> Option<Option<usize>> {
    let n = name.trim();
    let vk = match n {
        "(NONE)" | "" | "MOUSE RIGHT" | "MOUSE DOWN" => return Some(None),
        "LEFT MOUSE BUTTON" => 0x01,
        "RIGHT MOUSE BUTTON" => 0x02,
        "SCROLLWHEEL BUTTON (PRESS)" => 0x04,
        "SCROLLWHEEL UP" => return Some(Some(INPUT_WHEEL_UP)),
        "SCROLLWHEEL DOWN" => return Some(Some(INPUT_WHEEL_DOWN)),
        "BACKSPACE" => 0x08,
        "TAB" => 0x09,
        "ENTER" | "NUMPAD ENTER" => 0x0D,
        "CAPSLOCK" => 0x14,
        "ESC" => 0x1B,
        "SPACEBAR" => 0x20,
        "PAGEUP" => 0x21,
        "PAGEDOWN" => 0x22,
        "HOME" => 0x24,
        "ARROW LEFT" => 0x25,
        "ARROW UP" => 0x26,
        "ARROW RIGHT" => 0x27,
        "ARROW DOWN" => 0x28,
        "INSERT" => 0x2D,
        "DELETE" => 0x2E,
        "NUMPAD+" => 0x6B,
        "NUMPAD-" => 0x6D,
        "LEFT SHIFT" => 0xA0,
        "LEFT CTRL" => 0xA2,
        "LEFT ALT" => 0xA4,
        "=" => 0xBB,
        "," => 0xBC,
        "-" => 0xBD,
        "." => 0xBE,
        "~" => 0xC0,
        "[" => 0xDB,
        "]" => 0xDD,
        _ => {
            if let Some(d) = n.strip_prefix("NUMPAD ") {
                let d: u8 = d.parse().ok().filter(|d| *d <= 9)?;
                0x60 + usize::from(d)
            } else if let Some(f) = n.strip_prefix('F').and_then(|f| f.parse::<u8>().ok()) {
                if !(1..=24).contains(&f) {
                    return None;
                }
                0x70 + usize::from(f - 1)
            } else if n.len() == 1 && n.as_bytes()[0].is_ascii_alphanumeric() {
                usize::from(n.as_bytes()[0].to_ascii_uppercase())
            } else {
                return None;
            }
        }
    };
    Some(Some(vk))
}

/// The input a pad name of the reference stands for (sticks are axes: no button).
fn pad_input(name: &str) -> Option<Option<usize>> {
    let bit = match name.trim() {
        "(NONE)" | "" | "LEFT STICK" | "RIGHT STICK" => return Some(None),
        "START" => 0,
        "BACK" => 1,
        "A" => 2,
        "B" => 3,
        "X" => 4,
        "Y" => 5,
        "DPAD UP" => 6,
        "DPAD DOWN" => 7,
        "DPAD LEFT" => 8,
        "DPAD RIGHT" => 9,
        "LB" => 10,
        "RB" => 11,
        "L3" => 12,
        "R3" => 13,
        "LT" => return Some(Some(INPUT_LT)),
        "RT" => return Some(Some(INPUT_RT)),
        _ => return None,
    };
    Some(Some(PAD_BASE + bit))
}

/// Parses the data file; `Err` names the first line it cannot read.
fn parse_table() -> Result<Vec<Option<ControlDef>>, String> {
    let mut out: Vec<Option<ControlDef>> = vec![None; MAX_CONTROL_ID + 1];
    for line in CONTROLS_DATA.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('|').collect();
        let [id, name, keyboard, pad] = cols[..] else {
            return Err(format!("bad line: {line}"));
        };
        let id: u16 = id.parse().map_err(|_| format!("bad id: {line}"))?;
        if usize::from(id) > MAX_CONTROL_ID {
            return Err(format!("id out of range: {line}"));
        }
        let mut inputs = InputSet::default();
        for k in keyboard.split(" / ") {
            match keyboard_input(k) {
                Some(Some(i)) => inputs.insert(i),
                Some(None) => {}
                None => return Err(format!("unknown key '{k}': {line}")),
            }
        }
        match pad_input(pad) {
            Some(Some(i)) => inputs.insert(i),
            Some(None) => {}
            None => return Err(format!("unknown pad input '{pad}': {line}")),
        }
        if let Some(&(_, neg, pos)) = KEY_AXES.iter().find(|a| a.0 == id) {
            inputs.insert(neg);
            inputs.insert(pos);
        }
        out[usize::from(id)] = Some(ControlDef {
            id,
            name,
            keyboard,
            pad,
            inputs,
        });
    }
    Ok(out)
}

/// The control table, indexed by control id.
pub fn control_table() -> &'static [Option<ControlDef>] {
    static TABLE: OnceLock<Vec<Option<ControlDef>>> = OnceLock::new();
    TABLE.get_or_init(|| parse_table().unwrap_or_else(|_| vec![None; MAX_CONTROL_ID + 1]))
}

/// The control `id`, if the table has it.
pub fn control(id: i64) -> Option<&'static ControlDef> {
    usize::try_from(id)
        .ok()
        .and_then(|i| control_table().get(i))
        .and_then(Option::as_ref)
}

/// The virtual keys the host polls each frame: every virtual key (1..=254), for the controls,
/// the string form `IsControlJustPressed("K")` and the raw key reads.
pub fn polled_vks() -> &'static [u8] {
    static VKS: OnceLock<Vec<u8>> = OnceLock::new();
    VKS.get_or_init(|| {
        let mut all = InputSet::default();
        for def in control_table().iter().flatten() {
            all = all.or(&def.inputs);
        }
        // Every virtual key, for the raw key reads (`IsRawKeyDown` and friends).
        for vk in 0x01..=0xFE {
            all.insert(vk);
        }
        for vk in [0x23, 0x10, 0x11, 0x12] {
            all.insert(vk);
        }
        all.iter()
            .filter(|i| *i > 0 && *i < PAD_BASE)
            .map(|i| i as u8)
            .collect()
    })
}

/// The virtual key for a key name of the string form (`"E"`, `"F5"`, `"SPACE"`, `"LSHIFT"`).
pub fn key_name_vk(name: &str) -> Option<usize> {
    let n = name.trim().to_ascii_uppercase();
    let vk = match n.as_str() {
        "TAB" => 0x09,
        "ENTER" | "RETURN" => 0x0D,
        "BACK" | "BACKSPACE" => 0x08,
        "ESC" | "ESCAPE" => 0x1B,
        "SPACE" | "SPACEBAR" => 0x20,
        "PAGEUP" => 0x21,
        "PAGEDOWN" => 0x22,
        "END" => 0x23,
        "HOME" => 0x24,
        "LEFT" => 0x25,
        "UP" => 0x26,
        "RIGHT" => 0x27,
        "DOWN" => 0x28,
        "INSERT" => 0x2D,
        "DELETE" => 0x2E,
        "CAPSLOCK" | "CAPITAL" => 0x14,
        "SHIFT" | "LSHIFT" => 0xA0,
        "CTRL" | "CONTROL" | "LCTRL" | "LCONTROL" => 0xA2,
        "ALT" | "LALT" | "MENU" | "LMENU" => 0xA4,
        _ => {
            if n.len() == 1 && n.as_bytes()[0].is_ascii_alphanumeric() {
                usize::from(n.as_bytes()[0])
            } else {
                let f = n
                    .strip_prefix('F')
                    .and_then(|f| f.parse::<u8>().ok())
                    .filter(|f| (1..=12).contains(f))?;
                0x70 + usize::from(f - 1)
            }
        }
    };
    Some(vk)
}

/// What the host read in one game frame.
#[derive(Debug, Clone, Copy, Default)]
pub struct ControlFrame {
    /// Virtual keys down (bit `vk`).
    pub keys: [u64; 4],
    /// GameInput gamepad buttons.
    pub pad_buttons: u32,
    /// Left and right trigger, 0..1.
    pub pad_triggers: [f32; 2],
    /// Wheel movement since the last frame (`WHEEL_DELTA` units, up positive).
    pub wheel: i32,
    /// Mouse movement since the last frame, in raw counts (right and down positive).
    pub mouse: [i32; 2],
    /// Pad sticks: left X, left Y, right X, right Y, -1..1, up positive.
    pub sticks: [f32; 4],
    /// Chat, the console, a focused NUI or another overlay owns the input.
    pub suppressed: bool,
}

impl ControlFrame {
    pub fn set_key(&mut self, vk: usize) {
        if vk < 256 {
            self.keys[vk / 64] |= 1 << (vk % 64);
        }
    }

    fn inputs(&self) -> InputSet {
        let mut s = InputSet::default();
        s.0[..4].copy_from_slice(&self.keys);
        for bit in 0..PAD_BUTTON_BITS {
            if self.pad_buttons & (1 << bit) != 0 {
                s.insert(PAD_BASE + bit);
            }
        }
        if self.pad_triggers[0] > TRIGGER_PRESS {
            s.insert(INPUT_LT);
        }
        if self.pad_triggers[1] > TRIGGER_PRESS {
            s.insert(INPUT_RT);
        }
        s
    }
}

/// What a raw key read asks (`IsRawKeyDown`, `IsRawKeyUp`, `IsRawKeyPressed`,
/// `IsRawKeyReleased`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawKeyRead {
    /// Down now, or went down since the last tick.
    Down,
    /// Not down.
    Up,
    /// Went down since the last tick.
    Pressed,
    /// Let go since the last tick.
    Released,
}

/// Keys and pad inputs the host hides from the game while scripts disable their controls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlockMasks {
    /// Virtual keys (bit `vk`).
    pub vks: [u64; 4],
    /// GameInput gamepad buttons.
    pub pad_buttons: u32,
    pub left_trigger: bool,
    pub right_trigger: bool,
}

impl BlockMasks {
    pub fn is_empty(&self) -> bool {
        *self == BlockMasks::default()
    }

    pub fn blocks_vk(&self, vk: usize) -> bool {
        vk < 256 && self.vks[vk / 64] & (1 << (vk % 64)) != 0
    }
}

/// Control ids as a bit set.
#[derive(Debug, Clone, Copy, Default)]
struct IdSet([u64; (MAX_CONTROL_ID + 1).div_ceil(64)]);

impl IdSet {
    fn set(&mut self, id: usize, on: bool) {
        if id <= MAX_CONTROL_ID {
            if on {
                self.0[id / 64] |= 1 << (id % 64);
            } else {
                self.0[id / 64] &= !(1 << (id % 64));
            }
        }
    }

    fn has(&self, id: usize) -> bool {
        id <= MAX_CONTROL_ID && self.0[id / 64] & (1 << (id % 64)) != 0
    }
}

/// The input state the scripts read and the controls they disable.
#[derive(Debug)]
pub struct ControlState {
    /// Inputs down at the last frame (after suppression).
    down: InputSet,
    /// Held while input was suppressed: ignored until let go, so the key that closed the chat
    /// is not a fresh press.
    latched: InputSet,
    rose: InputSet,
    fell: InputSet,
    /// What the current script tick sees.
    view_down: InputSet,
    view_rose: InputSet,
    view_fell: InputSet,
    disabled: IdSet,
    enabled: IdSet,
    all_disabled: bool,
    keyboard_last: bool,
    frames: u64,
    /// Mouse counts and frames since the tick began, and what the current tick sees.
    mouse_sum: [i64; 2],
    mouse_frames: u32,
    view_mouse: [f32; 2],
    sticks: [f32; 4],
    view_sticks: [f32; 4],
    tick_secs: f32,
    last_tick: Option<Instant>,
    logged: IdSet,
    logged_out_of_range: bool,
    /// Virtual keys `DisableRawKeyThisFrame` hid from the raw key reads this tick.
    raw_disabled: [u64; 4],
}

impl Default for ControlState {
    fn default() -> Self {
        Self {
            down: InputSet::default(),
            latched: InputSet::default(),
            rose: InputSet::default(),
            fell: InputSet::default(),
            view_down: InputSet::default(),
            view_rose: InputSet::default(),
            view_fell: InputSet::default(),
            disabled: IdSet::default(),
            enabled: IdSet::default(),
            all_disabled: false,
            keyboard_last: true,
            frames: 0,
            mouse_sum: [0; 2],
            mouse_frames: 0,
            view_mouse: [0.0; 2],
            sticks: [0.0; 4],
            view_sticks: [0.0; 4],
            tick_secs: 1.0 / 60.0,
            last_tick: None,
            logged: IdSet::default(),
            logged_out_of_range: false,
            raw_disabled: [0; 4],
        }
    }
}

fn wheel_inputs(wheel: i32) -> InputSet {
    let mut s = InputSet::default();
    if wheel > 0 {
        s.insert(INPUT_WHEEL_UP);
    } else if wheel < 0 {
        s.insert(INPUT_WHEEL_DOWN);
    }
    s
}

fn pad_inputs() -> InputSet {
    let mut s = InputSet::default();
    for i in PAD_BASE..INPUT_WHEEL_UP {
        s.insert(i);
    }
    s
}

impl ControlState {
    /// One game frame of input.
    pub fn feed(&mut self, frame: &ControlFrame) {
        self.frames = self.frames.wrapping_add(1);
        let raw = frame.inputs();
        let eff = if frame.suppressed {
            self.latched = self.latched.or(&raw);
            InputSet::default()
        } else {
            self.latched = self.latched.and(&raw);
            raw.and_not(&self.latched)
        };
        let new = eff.and_not(&self.down);
        if !new.is_empty() {
            self.keyboard_last = !new.intersects(&pad_inputs());
        }
        self.rose = self.rose.or(&new);
        self.fell = self.fell.or(&self.down.and_not(&eff));
        self.mouse_frames = self.mouse_frames.saturating_add(1);
        if frame.suppressed {
            self.sticks = [0.0; 4];
        } else {
            self.mouse_sum[0] += i64::from(frame.mouse[0]);
            self.mouse_sum[1] += i64::from(frame.mouse[1]);
            self.sticks = frame.sticks.map(|v| {
                if v.is_finite() {
                    v.clamp(-1.0, 1.0)
                } else {
                    0.0
                }
            });
            if frame.mouse != [0, 0] {
                self.keyboard_last = true;
            } else if self.sticks.iter().any(|v| v.abs() > STICK_DEAD_ZONE) {
                self.keyboard_last = false;
            }
        }
        self.down = eff;
        if !frame.suppressed {
            // A wheel step is a press and a release within the frame.
            let w = wheel_inputs(frame.wheel);
            self.rose = self.rose.or(&w);
            self.fell = self.fell.or(&w);
            if !w.is_empty() {
                self.keyboard_last = true;
            }
        }
    }

    /// Start of a script tick: what happened since the last one becomes what the scripts see,
    /// and the controls disabled during the last tick are enabled again.
    pub fn begin_tick(&mut self, now: Instant) {
        self.view_down = self.down;
        self.view_rose = self.rose;
        self.view_fell = self.fell;
        let frames = self.mouse_frames.max(1) as f32;
        self.view_mouse = self
            .mouse_sum
            .map(|c| c as f32 / frames / MOUSE_COUNTS_PER_UNIT);
        self.mouse_sum = [0; 2];
        self.mouse_frames = 0;
        self.view_sticks = self.sticks;
        self.rose = InputSet::default();
        self.fell = InputSet::default();
        self.disabled = IdSet::default();
        self.enabled = IdSet::default();
        self.all_disabled = false;
        self.raw_disabled = [0; 4];
        if let Some(last) = self.last_tick {
            self.tick_secs = now.saturating_duration_since(last).as_secs_f32().min(1.0);
        }
        self.last_tick = Some(now);
    }

    /// The inputs of `id`, logging once when it has none or is out of range.
    fn inputs_of(&mut self, id: i64) -> Option<InputSet> {
        match control(id) {
            Some(def) if !def.inputs.is_empty() => Some(def.inputs),
            Some(def) => {
                if !self.logged.has(usize::from(def.id)) {
                    self.logged.set(usize::from(def.id), true);
                    tracing::warn!(
                        control = def.id,
                        name = def.name,
                        "control has no key or button input here; it always reads up"
                    );
                }
                None
            }
            None => {
                let in_range = usize::try_from(id).is_ok_and(|i| i <= MAX_CONTROL_ID);
                if in_range && !self.logged.has(id as usize) {
                    self.logged.set(id as usize, true);
                    tracing::warn!(control = id, "unknown control id; it always reads up");
                } else if !in_range && !self.logged_out_of_range {
                    self.logged_out_of_range = true;
                    tracing::warn!(control = id, "control id out of range; it always reads up");
                }
                None
            }
        }
    }

    /// Whether `id` is disabled this tick.
    pub fn is_disabled(&self, id: i64) -> bool {
        let Ok(i) = usize::try_from(id) else {
            return false;
        };
        (self.all_disabled || self.disabled.has(i)) && !self.enabled.has(i)
    }

    /// `IsDisabledControlPressed`: down now, or pressed since the last tick.
    pub fn raw_pressed(&mut self, id: i64) -> bool {
        self.inputs_of(id)
            .is_some_and(|m| self.view_down.intersects(&m) || self.view_rose.intersects(&m))
    }

    /// Look axis `axis` (0 = right, 1 = down): the mouse, or the right stick when it is out of
    /// its dead zone.
    fn look(&self, axis: usize) -> f32 {
        let stick = if axis == 0 {
            self.view_sticks[2]
        } else {
            -self.view_sticks[3]
        };
        if stick.abs() > STICK_DEAD_ZONE {
            stick
        } else {
            self.view_mouse[axis]
        }
    }

    /// The left stick for a movement axis of [`KEY_AXES`] (right and down positive).
    fn left_stick(&self, id: i64) -> f32 {
        let x_axis = KEY_AXES.iter().any(|a| i64::from(a.0) == id && a.1 == 0x41);
        let v = if x_axis {
            self.view_sticks[0]
        } else {
            -self.view_sticks[1]
        };
        if v.abs() > STICK_DEAD_ZONE { v } else { 0.0 }
    }

    /// `IsDisabledControlJustPressed`: pressed since the last tick.
    pub fn raw_just_pressed(&mut self, id: i64) -> bool {
        self.inputs_of(id)
            .is_some_and(|m| self.view_rose.intersects(&m))
    }

    /// `IsDisabledControlJustReleased`: let go since the last tick.
    pub fn raw_just_released(&mut self, id: i64) -> bool {
        self.inputs_of(id)
            .is_some_and(|m| self.view_fell.intersects(&m))
    }

    /// `GetDisabledControlNormal`: the look axes from the mouse or right stick, -1..1 for the movement
    /// axes on keys or the left stick, 0/1 for buttons.
    pub fn raw_normal(&mut self, id: i64) -> f32 {
        if let Some(&(_, axis, part)) = LOOK_AXES.iter().find(|a| i64::from(a.0) == id) {
            return part.of(self.look(axis));
        }
        if let Some(&(_, neg, pos)) = KEY_AXES.iter().find(|a| i64::from(a.0) == id) {
            let on = |vk: usize| self.view_down.contains(vk) || self.view_rose.contains(vk);
            let keys = f32::from(u8::from(on(pos))) - f32::from(u8::from(on(neg)));
            let stick = self.left_stick(id);
            return if stick.abs() > keys.abs() {
                stick
            } else {
                keys
            };
        }
        if self.raw_pressed(id) { 1.0 } else { 0.0 }
    }

    pub fn pressed(&mut self, id: i64) -> bool {
        !self.is_disabled(id) && self.raw_pressed(id)
    }

    pub fn just_pressed(&mut self, id: i64) -> bool {
        !self.is_disabled(id) && self.raw_just_pressed(id)
    }

    pub fn just_released(&mut self, id: i64) -> bool {
        !self.is_disabled(id) && self.raw_just_released(id)
    }

    pub fn normal(&mut self, id: i64) -> f32 {
        if self.is_disabled(id) {
            0.0
        } else {
            self.raw_normal(id)
        }
    }

    /// Whether the key `vk` went down since the last tick (string form of
    /// `IsControlJustPressed`).
    pub fn key_just_pressed(&self, vk: usize) -> bool {
        vk < 256 && self.view_rose.contains(vk)
    }

    /// A virtual key index from a script (1..=254), or `None`.
    fn raw_vk(vk: i64) -> Option<usize> {
        usize::try_from(vk).ok().filter(|v| (1..=0xFE).contains(v))
    }

    /// `DisableRawKeyThisFrame(vk)`: hides `vk` from the `IsRawKey*` reads until the next
    /// script tick (the `IsDisabledRawKey*` reads still see it; the game is not affected).
    /// False for a number that is no virtual key.
    pub fn disable_raw_key(&mut self, vk: i64) -> bool {
        let Some(v) = Self::raw_vk(vk) else {
            return false;
        };
        self.raw_disabled[v / 64] |= 1 << (v % 64);
        true
    }

    fn raw_key_disabled(&self, v: usize) -> bool {
        self.raw_disabled[v / 64] & (1 << (v % 64)) != 0
    }

    /// Raw key read `what` of virtual key `vk` this tick; `honor_disable` makes a key hidden
    /// with [`Self::disable_raw_key`] read as up and never pressed or released.
    pub fn raw_key(&self, vk: i64, what: RawKeyRead, honor_disable: bool) -> bool {
        let Some(v) = Self::raw_vk(vk) else {
            return what == RawKeyRead::Up;
        };
        if honor_disable && self.raw_key_disabled(v) {
            return what == RawKeyRead::Up;
        }
        match what {
            RawKeyRead::Down => self.view_down.contains(v) || self.view_rose.contains(v),
            RawKeyRead::Up => !(self.view_down.contains(v) || self.view_rose.contains(v)),
            RawKeyRead::Pressed => self.view_rose.contains(v),
            RawKeyRead::Released => self.view_fell.contains(v),
        }
    }

    pub fn disable(&mut self, id: i64) {
        if let Ok(i) = usize::try_from(id) {
            self.disabled.set(i, true);
            self.enabled.set(i, false);
        }
    }

    pub fn enable(&mut self, id: i64) {
        if let Ok(i) = usize::try_from(id) {
            self.disabled.set(i, false);
            if self.all_disabled {
                self.enabled.set(i, true);
            }
        }
    }

    pub fn disable_all(&mut self) {
        self.all_disabled = true;
        self.enabled = IdSet::default();
    }

    /// Clears all live input and disabled-control state (e.g. on server disconnect or full
    /// resource unload) so no stale blocks or latched inputs carry across sessions.
    pub fn reset(&mut self) {
        self.down = InputSet::default();
        self.latched = InputSet::default();
        self.rose = InputSet::default();
        self.fell = InputSet::default();
        self.view_down = InputSet::default();
        self.view_rose = InputSet::default();
        self.view_fell = InputSet::default();
        self.disabled = IdSet::default();
        self.enabled = IdSet::default();
        self.all_disabled = false;
        self.raw_disabled = [0; 4];
        self.last_tick = None;
    }

    /// The last input came from the keyboard or mouse (not the pad).
    pub fn using_keyboard(&self) -> bool {
        self.keyboard_last
    }

    /// Game frames fed so far.
    pub fn frame_count(&self) -> u64 {
        self.frames
    }

    /// Seconds between the last two script ticks.
    pub fn tick_secs(&self) -> f32 {
        self.tick_secs
    }

    /// Keys and pad inputs of the controls disabled in the last script tick, for the host to
    /// hide from the game. Empty once no tick ran for [`BLOCK_STALE_AFTER`] (resources stopped).
    /// `DisableAllControlActions` never hides Esc: only an explicit
    /// `DisableControlAction` of a control on Esc does.
    pub fn block_masks(&self, now: Instant) -> BlockMasks {
        let fresh = self
            .last_tick
            .is_some_and(|t| now.saturating_duration_since(t) < BLOCK_STALE_AFTER);
        if !fresh || (!self.all_disabled && self.disabled.0.iter().all(|w| *w == 0)) {
            return BlockMasks::default();
        }
        let mut blocked = InputSet::default();
        let mut kept = InputSet::default();
        for def in control_table().iter().flatten() {
            let id = usize::from(def.id);
            if self.enabled.has(id) {
                kept = kept.or(&def.inputs);
            } else if self.disabled.has(id) {
                blocked = blocked.or(&def.inputs);
            } else if self.all_disabled {
                let mut m = def.inputs;
                if m.contains(VK_ESCAPE) {
                    m.0[VK_ESCAPE / 64] &= !(1 << (VK_ESCAPE % 64));
                }
                blocked = blocked.or(&m);
            }
        }
        let blocked = blocked.and_not(&kept);
        let mut out = BlockMasks::default();
        out.add_inputs(&blocked);
        out
    }
}

// --- Pure helpers ------------------------------------------------------------------------

/// Distance between two points; `use_z == false` ignores height.
pub fn distance(a: [f64; 3], b: [f64; 3], use_z: bool) -> f64 {
    distance2(a, b, use_z).sqrt()
}

/// Squared distance between two points.
pub fn distance2(a: [f64; 3], b: [f64; 3], use_z: bool) -> f64 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = if use_z { a[2] - b[2] } else { 0.0 };
    dx * dx + dy * dy + dz * dz
}

/// Heading in degrees (0 = north, +Y; counter-clockwise, so west is 90) of the direction
/// `(dx, dy)`, in `0..360`.
pub fn heading_from_vector_2d(dx: f64, dy: f64) -> f64 {
    if dx == 0.0 && dy == 0.0 {
        return 0.0;
    }
    (-dx).atan2(dy).to_degrees().rem_euclid(360.0)
}

/// Milliseconds since the scripting layer first asked (monotonic), for `GetGameTimer`.
pub fn game_timer_ms() -> i64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as i64
}

impl BlockMasks {
    /// Also hides every input of the controls `ids` from the game (scripts still read them).
    pub fn block_controls(&mut self, ids: &[i64]) {
        let mut set = InputSet::default();
        for def in ids.iter().filter_map(|&id| control(id)) {
            set = set.or(&def.inputs);
        }
        self.add_inputs(&set);
    }

    fn add_inputs(&mut self, blocked: &InputSet) {
        let out = self;
        for i in blocked.iter() {
            if i < PAD_BASE {
                out.vks[i / 64] |= 1 << (i % 64);
                // The game may poll the side-neutral key too.
                let neutral = match i {
                    0xA0 | 0xA1 => Some(0x10),
                    0xA2 | 0xA3 => Some(0x11),
                    0xA4 | 0xA5 => Some(0x12),
                    _ => None,
                };
                if let Some(n) = neutral {
                    out.vks[n / 64] |= 1 << (n % 64);
                }
            } else if i < INPUT_LT {
                out.pad_buttons |= 1 << (i - PAD_BASE);
            } else if i == INPUT_LT {
                out.left_trigger = true;
            } else if i == INPUT_RT {
                out.right_trigger = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(vks: &[usize]) -> ControlFrame {
        let mut f = ControlFrame::default();
        for &vk in vks {
            f.set_key(vk);
        }
        f
    }

    #[test]
    fn the_whole_table_parses() {
        let t = parse_table().expect("table parses");
        assert_eq!(t.iter().flatten().count(), MAX_CONTROL_ID + 1);
        let with_inputs = t.iter().flatten().filter(|d| !d.inputs.is_empty()).count();
        assert!(with_inputs > 300, "only {with_inputs} controls have inputs");
    }

    #[test]
    fn common_controls_map_to_their_keys_and_buttons() {
        let has = |id: i64, input: usize| control(id).unwrap().inputs.contains(input);
        assert!(has(38, 0x45) && has(51, 0x45) && has(38, PAD_BASE + 10)); // E, LB
        assert!(has(22, 0x20) && has(22, PAD_BASE + 4)); // Space, X
        assert!(has(21, 0xA0) && has(36, 0xA2) && has(19, 0xA4)); // Shift, Ctrl, Alt
        assert!(has(44, 0x51) && has(47, 0x47) && has(74, 0x48) && has(23, 0x46));
        assert!(has(73, 0x58) && has(26, 0x43) && has(245, 0x54) && has(246, 0x59));
        assert!(has(249, 0x4E) && has(10, 0x21) && has(11, 0x22));
        assert!(has(166, 0x74) && has(167, 0x75) && has(168, 0x76) && has(169, 0x77));
        assert!(has(170, 0x72) && has(288, 0x70) && has(289, 0x71)); // F3, F1, F2
        assert!(has(172, 0x26) && has(173, 0x28) && has(174, 0x25) && has(175, 0x27));
        assert!(has(176, 0x0D) && has(191, 0x0D) && has(201, 0x0D));
        assert!(has(177, 0x08) && has(177, 0x1B) && has(194, 0x08) && has(202, 0x1B));
        assert!(has(199, 0x50) && has(199, PAD_BASE) && has(200, 0x1B));
        assert!(has(24, 0x01) && has(24, INPUT_RT) && has(25, 0x02) && has(25, INPUT_LT));
        assert!(has(32, 0x57) && has(33, 0x53) && has(34, 0x41) && has(35, 0x44));
        assert!(has(30, 0x41) && has(30, 0x44) && has(31, 0x57) && has(31, 0x53));
        assert!(has(14, INPUT_WHEEL_DOWN) && has(15, INPUT_WHEEL_UP));
        assert!(control(361).is_none() && control(-1).is_none());
        assert!(control(1).unwrap().inputs.is_empty()); // mouse look: an axis
    }

    #[test]
    fn a_tap_between_two_ticks_is_reported_once() {
        let mut s = ControlState::default();
        let t0 = Instant::now();
        s.begin_tick(t0);
        s.feed(&frame(&[0x45])); // E down
        s.feed(&frame(&[])); // and up again before the next tick
        s.begin_tick(t0 + Duration::from_millis(50));
        assert!(s.just_pressed(38));
        assert!(s.pressed(38));
        assert!(s.just_released(38));
        assert!(s.just_pressed(51)); // E is also INPUT_CONTEXT
        assert!(!s.just_pressed(44));
        s.begin_tick(t0 + Duration::from_millis(100));
        assert!(!s.just_pressed(38));
        assert!(!s.pressed(38));
        assert!(!s.just_released(38));
    }

    #[test]
    fn a_held_key_is_just_pressed_once_then_pressed_then_just_released() {
        let mut s = ControlState::default();
        let t0 = Instant::now();
        s.feed(&frame(&[0x20]));
        s.begin_tick(t0);
        assert!(s.just_pressed(22) && s.pressed(22));
        s.feed(&frame(&[0x20]));
        s.feed(&frame(&[0x20]));
        s.begin_tick(t0 + Duration::from_millis(50));
        assert!(!s.just_pressed(22) && s.pressed(22) && !s.just_released(22));
        s.feed(&frame(&[]));
        s.begin_tick(t0 + Duration::from_millis(100));
        assert!(!s.pressed(22) && s.just_released(22));
    }

    #[test]
    fn suppressed_input_is_not_seen_and_a_key_held_through_it_is_not_a_press() {
        let mut s = ControlState::default();
        let t0 = Instant::now();
        let mut f = frame(&[0x0D]);
        f.suppressed = true;
        s.feed(&f); // Enter while the chat is open
        s.begin_tick(t0);
        assert!(!s.raw_pressed(176) && !s.raw_just_pressed(176));
        s.feed(&frame(&[0x0D])); // chat closed, Enter still held
        s.begin_tick(t0 + Duration::from_millis(50));
        assert!(!s.raw_just_pressed(176) && !s.raw_pressed(176));
        s.feed(&frame(&[]));
        s.feed(&frame(&[0x0D])); // a fresh press counts
        s.begin_tick(t0 + Duration::from_millis(100));
        assert!(s.just_pressed(176));
    }

    #[test]
    fn disabling_lasts_one_tick_and_disabled_reads_still_work() {
        let mut s = ControlState::default();
        let t0 = Instant::now();
        s.feed(&frame(&[0x51])); // Q
        s.begin_tick(t0);
        s.disable(44);
        assert!(!s.pressed(44) && !s.just_pressed(44));
        assert!(s.raw_pressed(44) && s.raw_just_pressed(44));
        assert_eq!(s.normal(44), 0.0);
        assert_eq!(s.raw_normal(44), 1.0);
        let m = s.block_masks(t0);
        assert!(m.blocks_vk(0x51) && m.pad_buttons & (1 << 11) != 0); // Q and RB
        assert!(!m.blocks_vk(0x45));
        s.begin_tick(t0 + Duration::from_millis(50));
        assert!(s.pressed(44));
        assert!(s.block_masks(t0 + Duration::from_millis(50)).is_empty());
    }

    #[test]
    fn disable_all_with_exceptions_and_esc() {
        let mut s = ControlState::default();
        let t0 = Instant::now();
        s.feed(&frame(&[0x45, 0x1B]));
        s.begin_tick(t0);
        s.disable_all();
        s.enable(38);
        assert!(s.pressed(38));
        assert!(!s.pressed(200));
        let m = s.block_masks(t0);
        assert!(!m.blocks_vk(0x45), "E is kept by EnableControlAction(38)");
        assert!(m.blocks_vk(0x51) && m.blocks_vk(0x01));
        assert!(!m.blocks_vk(0x1B), "DisableAll never hides Esc");
        s.disable(200);
        assert!(s.block_masks(t0).blocks_vk(0x1B));
        // Stale: no tick for a while, nothing stays blocked.
        assert!(s.block_masks(t0 + BLOCK_STALE_AFTER).is_empty());
    }

    #[test]
    fn shift_blocks_the_neutral_key_too() {
        let mut s = ControlState::default();
        let t0 = Instant::now();
        s.begin_tick(t0);
        s.disable(21);
        let m = s.block_masks(t0);
        assert!(m.blocks_vk(0xA0) && m.blocks_vk(0x10));
    }

    #[test]
    fn look_axes_read_the_mouse_per_frame_and_the_sticks() {
        let mut s = ControlState::default();
        let t0 = Instant::now();
        s.begin_tick(t0);
        // Three frames, 120 counts right and 60 up in all: 40 and -20 per frame.
        for _ in 0..3 {
            s.feed(&ControlFrame {
                mouse: [40, -20],
                ..ControlFrame::default()
            });
        }
        s.begin_tick(t0 + Duration::from_millis(50));
        assert_eq!(s.normal(1), 1.0);
        assert_eq!(s.normal(2), -0.5);
        assert_eq!((s.normal(6), s.normal(5)), (1.0, 0.0));
        assert_eq!((s.normal(3), s.normal(4)), (0.5, 0.0));
        assert!(s.using_keyboard());
        // The tick after a still mouse reads 0; a disabled axis reads 0.
        s.feed(&ControlFrame::default());
        s.begin_tick(t0 + Duration::from_millis(100));
        assert_eq!(s.normal(1), 0.0);
        // Sticks: right stick for look (down positive), left stick for moving.
        s.feed(&ControlFrame {
            sticks: [0.5, 0.8, -0.6, 0.4],
            ..ControlFrame::default()
        });
        s.begin_tick(t0 + Duration::from_millis(150));
        assert_eq!((s.normal(1), s.normal(2)), (-0.6, -0.4));
        assert_eq!((s.normal(30), s.normal(31)), (0.5, -0.8));
        assert!(!s.using_keyboard());
        s.disable(1);
        assert_eq!((s.normal(1), s.raw_normal(1)), (0.0, -0.6));
        // A key beats a stick in its dead zone; input owned by the chat reads nothing.
        s.feed(&ControlFrame {
            sticks: [0.1, 0.0, 0.0, 0.0],
            ..frame(&[0x41])
        });
        s.begin_tick(t0 + Duration::from_millis(200));
        assert_eq!(s.normal(30), -1.0);
        s.feed(&ControlFrame {
            mouse: [400, 0],
            sticks: [1.0; 4],
            suppressed: true,
            ..ControlFrame::default()
        });
        s.begin_tick(t0 + Duration::from_millis(250));
        assert_eq!((s.normal(1), s.normal(30)), (0.0, 0.0));
    }

    #[test]
    fn pad_triggers_wheel_and_axes() {
        let mut s = ControlState::default();
        let t0 = Instant::now();
        let f = ControlFrame {
            pad_triggers: [0.0, 0.9],
            pad_buttons: 0x4,
            ..ControlFrame::default()
        };
        s.feed(&f);
        s.begin_tick(t0);
        assert!(s.pressed(24) && s.pressed(21) && !s.pressed(25));
        assert!(!s.using_keyboard());
        s.feed(&ControlFrame {
            wheel: -120,
            ..ControlFrame::default()
        });
        s.feed(&frame(&[0x41]));
        s.begin_tick(t0 + Duration::from_millis(50));
        assert!(s.just_pressed(14) && !s.just_pressed(15));
        assert!(s.using_keyboard());
        assert_eq!(s.normal(30), -1.0);
        assert!(s.pressed(30) && s.pressed(34));
    }

    #[test]
    fn unknown_controls_read_up() {
        let mut s = ControlState::default();
        s.feed(&frame(&[0x45]));
        s.begin_tick(Instant::now());
        assert!(!s.pressed(9999) && !s.pressed(-3) && !s.pressed(156) && !s.pressed(1));
        assert_eq!(s.normal(1), 0.0);
    }

    #[test]
    fn string_form_keys() {
        assert_eq!(key_name_vk("e"), Some(0x45));
        assert_eq!(key_name_vk("F5"), Some(0x74));
        assert_eq!(key_name_vk("Alt"), Some(0xA4));
        assert_eq!(key_name_vk("nope"), None);
        let polled = polled_vks();
        assert!(polled.contains(&0x45) && polled.contains(&0xA4) && polled.contains(&0x01));
        assert!(!polled.contains(&0));
    }

    #[test]
    fn math_helpers() {
        assert!((distance([0.0, 0.0, 0.0], [3.0, 4.0, 12.0], true) - 13.0).abs() < 1e-9);
        assert!((distance([0.0, 0.0, 0.0], [3.0, 4.0, 12.0], false) - 5.0).abs() < 1e-9);
        assert!((distance2([1.0, 1.0, 1.0], [2.0, 2.0, 2.0], true) - 3.0).abs() < 1e-9);
        let h = |dx, dy| heading_from_vector_2d(dx, dy);
        assert!((h(0.0, 1.0) - 0.0).abs() < 1e-9);
        assert!((h(-1.0, 0.0) - 90.0).abs() < 1e-9);
        assert!((h(0.0, -1.0) - 180.0).abs() < 1e-9);
        assert!((h(1.0, 0.0) - 270.0).abs() < 1e-9);
        assert_eq!(h(0.0, 0.0), 0.0);
        let a = game_timer_ms();
        assert!(game_timer_ms() >= a);
        // Non-finite inputs never panic.
        assert!(distance([f64::NAN, 0.0, 0.0], [0.0, 0.0, 0.0], true).is_nan());
        assert!(heading_from_vector_2d(f64::NAN, 1.0).is_nan());
    }

    #[test]
    fn enable_without_disable_all_does_not_clobber_sibling_control_on_same_key() {
        let mut s = ControlState::default();
        let t0 = Instant::now();
        s.feed(&frame(&[0x45])); // E -> both 38 (INPUT_PICKUP) and 51 (INPUT_CONTEXT)
        s.begin_tick(t0);
        s.disable(38);
        // Enabling an unrelated control (51) that was never disabled must not unblock 38's key.
        s.enable(51);
        assert!(!s.pressed(38));
        assert!(s.pressed(51));
        assert!(s.block_masks(t0).blocks_vk(0x45));
        // Enabling 38 itself does lift the block.
        s.enable(38);
        assert!(s.pressed(38));
        assert!(s.block_masks(t0).is_empty());
    }

    #[test]
    fn reset_clears_disabled_controls_latches_and_block_masks() {
        let mut s = ControlState::default();
        let t0 = Instant::now();
        let mut suppressed = frame(&[0x45]);
        suppressed.suppressed = true;
        s.feed(&suppressed);
        s.begin_tick(t0);
        s.disable_all();
        assert!(!s.block_masks(t0).is_empty());
        s.reset();
        assert!(s.block_masks(t0).is_empty());
        assert!(!s.is_disabled(38));
        // Previously latched key counts cleanly on a fresh frame after reset.
        s.feed(&frame(&[0x45]));
        s.begin_tick(t0 + Duration::from_millis(50));
        assert!(s.just_pressed(38));
    }

    #[test]
    fn block_controls_hides_the_controls_keys() {
        let mut m = BlockMasks::default();
        m.block_controls(&[37]);
        assert!(m.blocks_vk(0x09), "INPUT_SELECT_WEAPON is on Tab");
        assert_ne!(m.pad_buttons, 0, "and on a pad button");
        m.block_controls(&[]);
        let mut none = BlockMasks::default();
        none.block_controls(&[-1, 99_999]);
        assert!(none.is_empty());
    }
}
