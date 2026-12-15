use crate::device::TouchpadBounds;
use evdev::{AbsoluteAxisType, EventType, InputEvent, Key};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;
const MT_TOOL_PALM: i32 = 2;

const PENDING_STATIONARY_TIMEOUT: Duration = Duration::from_millis(450);
const PENDING_STATIONARY_MAX_MOVE_MM: f64 = 1.0;
/// Unconditional maximum time a touch may stay buffered in `Pending` (prevents diagonal/slow wedges)
const PENDING_HARD_DEADLINE: Duration = Duration::from_millis(550);
/// Hard cap on buffered events in `Pending` to prevent unbounded memory growth
const PENDING_MAX_BUFFERED_EVENTS: usize = 256;
const MAX_SLIDE_STEPS_PER_FRAME: usize = 16;

const TAP_MAX_DURATION: Duration = Duration::from_millis(190);
const TAP_MAX_MOVE_MM: f64 = 2.8;
const DOUBLE_TAP_WINDOW: Duration = Duration::from_millis(280);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    pub fn is_vertical(self) -> bool {
        matches!(self, Edge::Left | Edge::Right)
    }

    pub fn inward_direction(self) -> Direction {
        match self {
            Edge::Left => Direction::Right,
            Edge::Right => Direction::Left,
            Edge::Top => Direction::Down,
            Edge::Bottom => Direction::Up,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

/// 3-way position along an edge:
/// - For Top/Bottom: Start = Left, Center = Center, End = Right
/// - For Left/Right: Start = Top, Center = Center, End = Bottom
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TapZone {
    Start,
    Center,
    End,
}

impl TapZone {
    pub fn from_norm(pos: f64) -> Self {
        if pos < 0.333 {
            TapZone::Start
        } else if pos <= 0.667 {
            TapZone::Center
        } else {
            TapZone::End
        }
    }

    pub fn index(self) -> usize {
        match self {
            TapZone::Start => 0,
            TapZone::Center => 1,
            TapZone::End => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeMode {
    Disabled,
    Slider,
    Swipe,
}

#[derive(Debug, Clone, Copy)]
pub struct EdgeSettings {
    pub mode: EdgeMode,
    /// Fraction of touchpad width (Left/Right) or height (Top/Bottom)
    pub size: f64,
    /// Physical mm travel along the edge before locking into edge gesture
    pub deadzone_mm: f64,
    /// Physical mm inward travel (combined with angle > ~40°) to cancel into passthrough
    pub escape_mm: f64,
    /// For Slider mode: physical mm travel per base step
    pub step_mm: f64,
    /// For Swipe mode (and inward pull): physical mm travel to trigger a swipe
    pub swipe_threshold_mm: f64,
    /// Enable velocity-based acceleration for sliders (slow = fine, fast = full sweep)
    pub acceleration: bool,
    /// Per-zone single-tap presence: [Start, Center, End]
    pub tap_zones: [bool; 3],
    /// Per-zone double-tap presence: [Start, Center, End]
    pub double_tap_zones: [bool; 3],
    /// Whether pulling inward from this edge triggers a swipe (e.g., Top -> Down)
    pub allow_inward_swipe: bool,
}

impl EdgeSettings {
    pub fn has_any_tap(&self) -> bool {
        self.tap_zones.iter().any(|&v| v)
    }

    pub fn has_any_double_tap(&self) -> bool {
        self.double_tap_zones.iter().any(|&v| v)
    }

    pub fn has_tap_in(&self, zone: TapZone) -> bool {
        self.tap_zones[zone.index()]
    }

    pub fn has_double_tap_in(&self, zone: TapZone) -> bool {
        self.double_tap_zones[zone.index()]
    }

    pub fn is_active(&self) -> bool {
        self.mode != EdgeMode::Disabled
            || self.has_any_tap()
            || self.has_any_double_tap()
            || self.allow_inward_swipe
    }

    pub fn supports_motion(&self) -> bool {
        self.mode != EdgeMode::Disabled || self.allow_inward_swipe
    }
}

impl Default for EdgeSettings {
    fn default() -> Self {
        Self {
            mode: EdgeMode::Disabled,
            size: 0.08,
            deadzone_mm: 2.2,
            escape_mm: 4.5,
            step_mm: 2.0,
            swipe_threshold_mm: 15.0,
            acceleration: true,
            tap_zones: [false; 3],
            double_tap_zones: [false; 3],
            allow_inward_swipe: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GestureConfig {
    pub left: EdgeSettings,
    pub right: EdgeSettings,
    pub top: EdgeSettings,
    pub bottom: EdgeSettings,
}

impl Default for GestureConfig {
    fn default() -> Self {
        Self {
            left: EdgeSettings {
                mode: EdgeMode::Slider,
                size: 0.08,
                step_mm: 2.0,
                ..Default::default()
            },
            right: EdgeSettings {
                mode: EdgeMode::Slider,
                size: 0.08,
                step_mm: 2.0,
                ..Default::default()
            },
            top: EdgeSettings {
                mode: EdgeMode::Swipe,
                size: 0.10,
                swipe_threshold_mm: 15.0,
                allow_inward_swipe: true,
                ..Default::default()
            },
            bottom: EdgeSettings {
                mode: EdgeMode::Slider,
                size: 0.13,
                step_mm: 3.0,
                tap_zones: [true; 3],
                ..Default::default()
            },
        }
    }
}

impl GestureConfig {
    pub fn settings_for(&self, edge: Edge) -> &EdgeSettings {
        match edge {
            Edge::Left => &self.left,
            Edge::Right => &self.right,
            Edge::Top => &self.top,
            Edge::Bottom => &self.bottom,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GestureEvent {
    SlideStep {
        edge: Edge,
        direction: Direction,
        /// Normalized 0.0..1.0 finger position along the edge
        norm_pos: f64,
    },
    Swipe {
        edge: Edge,
        direction: Direction,
    },
    Tap {
        edge: Edge,
        zone: TapZone,
    },
    DoubleTap {
        edge: Edge,
        zone: TapZone,
    },
}

#[derive(Debug, Default)]
pub struct FrameDecision {
    pub forward_events: Vec<InputEvent>,
    /// If `Some(slot)`, indicates `VirtualTouchpad` should ensure `ABS_MT_SLOT == slot`
    /// before emitting the FIRST frame of `forward_events`.
    pub resync_slot: Option<i32>,
    pub gestures: Vec<GestureEvent>,
}

#[derive(Debug, Default, Clone, Copy)]
struct SlotState {
    active: bool,
    x: i32,
    y: i32,
    is_palm: bool,
}

#[derive(Debug)]
enum State {
    Idle,
    Passthrough,
    /// Suppresses remaining contacts/buttons after a gesture lifts until pad is completely clear
    Draining,
    Pending {
        slot_id: i32,
        /// Slot active at the very start of `buffered` (for accurate Protocol B flush resync)
        entry_slot: i32,
        vert_edge: Option<Edge>,
        horiz_edge: Option<Edge>,
        start_nx: f64,
        start_ny: f64,
        start_x_mm: f64,
        start_y_mm: f64,
        max_move_mm: f64,
        started_at: Instant,
        buffered: Vec<InputEvent>,
    },
    EdgeSliding {
        slot_id: i32,
        edge: Edge,
        last_pos: f64,
        accum: f64,
        last_dir: Option<Direction>,
        last_at: Instant,
        velocity_mm_s: f64,
    },
    EdgeSwiping {
        slot_id: i32,
        edge: Edge,
        start_along: f64,
        start_cross: f64,
        fired: bool,
    },
    EdgeInwardSwiping {
        slot_id: i32,
        edge: Edge,
        start_x_mm: f64,
        start_y_mm: f64,
        fired: bool,
    },
}

pub struct GestureEngine {
    bounds: TouchpadBounds,
    config: GestureConfig,
    state: State,
    current_slot: i32,
    slots: BTreeMap<i32, SlotState>,
    btn_left_down: bool,
    btn_touch_down: bool,
    tool_mask: u8,
    swallowed_since_forward: bool,
    pending_frame: Vec<InputEvent>,
    last_tap: Option<(Edge, TapZone, Instant)>,
    debug: bool,
}

impl GestureEngine {
    pub fn new(bounds: TouchpadBounds, config: GestureConfig) -> Self {
        Self {
            bounds,
            config,
            state: State::Idle,
            current_slot: 0,
            slots: BTreeMap::new(),
            btn_left_down: false,
            btn_touch_down: false,
            tool_mask: 0,
            swallowed_since_forward: false,
            pending_frame: Vec::with_capacity(16),
            last_tap: None,
            debug: false,
        }
    }

    pub fn with_debug(mut self, debug: bool) -> Self {
        self.debug = debug;
        self
    }

    pub fn update_config(&mut self, config: GestureConfig) {
        self.config = config;
        self.last_tap = None;
        // Cleanly drain any in-flight gesture whose edge mode may have changed
        match self.state {
            State::EdgeSliding { .. }
            | State::EdgeSwiping { .. }
            | State::EdgeInwardSwiping { .. } => {
                self.state = State::Draining;
                self.swallowed_since_forward = true;
            }
            _ => {}
        }
    }

    pub fn push_event(&mut self, ev: InputEvent, suppress_edges: bool) -> Option<FrameDecision> {
        self.push_event_at(ev, Instant::now(), suppress_edges)
    }

    pub fn push_event_at(
        &mut self,
        ev: InputEvent,
        now: Instant,
        suppress_edges: bool,
    ) -> Option<FrameDecision> {
        // Handle kernel evdev ring overrun cleanly: reset tracking without forwarding SYN_DROPPED
        if ev.event_type() == EventType::SYNCHRONIZATION && ev.code() == SYN_DROPPED {
            self.pending_frame.clear();
            self.slots.clear();
            self.btn_left_down = false;
            self.btn_touch_down = false;
            self.tool_mask = 0;
            self.last_tap = None;
            self.state = State::Idle;
            self.swallowed_since_forward = true;
            return None;
        }

        self.update_tracking(&ev);
        self.pending_frame.push(ev);

        if ev.event_type() == EventType::SYNCHRONIZATION && ev.code() == SYN_REPORT {
            if !self.btn_touch_down && self.tool_mask == 0 && self.has_any_touch_btn_seen() {
                for slot in self.slots.values_mut() {
                    slot.active = false;
                    slot.is_palm = false;
                }
            }
            let frame = std::mem::take(&mut self.pending_frame);
            return Some(self.process_frame(frame, now, suppress_edges));
        }

        None
    }

    fn has_any_touch_btn_seen(&self) -> bool {
        self.pending_frame.iter().any(|e| {
            e.event_type() == EventType::KEY
                && matches!(
                    Key(e.code()),
                    Key::BTN_TOUCH
                        | Key::BTN_TOOL_FINGER
                        | Key::BTN_TOOL_DOUBLETAP
                        | Key::BTN_TOOL_TRIPLETAP
                        | Key::BTN_TOOL_QUADTAP
                        | Key::BTN_TOOL_QUINTTAP
                )
        })
    }

    fn update_tracking(&mut self, ev: &InputEvent) {
        match ev.event_type() {
            EventType::ABSOLUTE => match AbsoluteAxisType(ev.code()) {
                AbsoluteAxisType::ABS_MT_SLOT => {
                    if ev.value() >= 0 {
                        self.current_slot = ev.value();
                    }
                }
                AbsoluteAxisType::ABS_MT_TRACKING_ID => {
                    let slot = self.slots.entry(self.current_slot).or_default();
                    slot.active = ev.value() >= 0;
                    if !slot.active {
                        slot.is_palm = false;
                    }
                }
                AbsoluteAxisType::ABS_MT_POSITION_X => {
                    let slot = self.slots.entry(self.current_slot).or_default();
                    slot.x = ev.value();
                }
                AbsoluteAxisType::ABS_MT_POSITION_Y => {
                    let slot = self.slots.entry(self.current_slot).or_default();
                    slot.y = ev.value();
                }
                AbsoluteAxisType::ABS_MT_TOOL_TYPE => {
                    let slot = self.slots.entry(self.current_slot).or_default();
                    slot.is_palm = ev.value() == MT_TOOL_PALM;
                }
                _ => {}
            },
            EventType::KEY => {
                let down = ev.value() != 0;
                match Key(ev.code()) {
                    Key::BTN_LEFT => self.btn_left_down = down,
                    Key::BTN_TOUCH => self.btn_touch_down = down,
                    Key::BTN_TOOL_FINGER => set_bit(&mut self.tool_mask, 0, down),
                    Key::BTN_TOOL_DOUBLETAP => set_bit(&mut self.tool_mask, 1, down),
                    Key::BTN_TOOL_TRIPLETAP => set_bit(&mut self.tool_mask, 2, down),
                    Key::BTN_TOOL_QUADTAP => set_bit(&mut self.tool_mask, 3, down),
                    Key::BTN_TOOL_QUINTTAP => set_bit(&mut self.tool_mask, 4, down),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn active_slots(&self) -> Vec<(i32, SlotState)> {
        self.slots
            .iter()
            .filter(|(_, s)| s.active)
            .map(|(k, v)| (*k, *v))
            .collect()
    }

    fn detect_candidate_edges(&self, nx: f64, ny: f64) -> (Option<Edge>, Option<Edge>) {
        let vert = if self.config.left.is_active() && nx <= self.config.left.size {
            Some(Edge::Left)
        } else if self.config.right.is_active() && nx >= 1.0 - self.config.right.size {
            Some(Edge::Right)
        } else {
            None
        };

        let horiz = if self.config.top.is_active() && ny <= self.config.top.size {
            Some(Edge::Top)
        } else if self.config.bottom.is_active() && ny >= 1.0 - self.config.bottom.size {
            Some(Edge::Bottom)
        } else {
            None
        };

        (vert, horiz)
    }

    fn emit_forward(
        &mut self,
        decision: &mut FrameDecision,
        events: Vec<InputEvent>,
        initial_slot: i32,
    ) {
        if self.swallowed_since_forward {
            decision.resync_slot = Some(initial_slot);
            self.swallowed_since_forward = false;
        }
        decision.forward_events = events;
    }

    fn return_idle(&mut self) {
        self.state = State::Idle;
        self.slots.retain(|_, s| s.active);
    }

    fn process_frame(
        &mut self,
        frame: Vec<InputEvent>,
        now: Instant,
        suppress_edges: bool,
    ) -> FrameDecision {
        let mut decision = FrameDecision::default();
        let active = self.active_slots();
        let active_count = active.len();
        let any_palm = active.iter().any(|(_, s)| s.is_palm);
        let cur_slot = self.current_slot;

        match &mut self.state {
            State::Idle => {
                if active_count == 0 {
                    self.emit_forward(&mut decision, frame, cur_slot);
                    self.slots.retain(|_, s| s.active);
                    return decision;
                }
                if active_count == 1 && !self.btn_left_down && !any_palm && !suppress_edges {
                    let (slot_id, slot) = active[0];
                    let (nx, ny) = self.bounds.normalize(slot.x, slot.y);
                    let (x_mm, y_mm) = self.bounds.to_mm(slot.x, slot.y);
                    let (vert_edge, horiz_edge) = self.detect_candidate_edges(nx, ny);
                    if vert_edge.is_some() || horiz_edge.is_some() {
                        if self.debug {
                            println!(
                                "[DEBUG] Touch down slot={slot_id} ({nx:.2}, {ny:.2}) -> Pending (vert={vert_edge:?}, horiz={horiz_edge:?})"
                            );
                        }
                        self.state = State::Pending {
                            slot_id,
                            entry_slot: slot_id,
                            vert_edge,
                            horiz_edge,
                            start_nx: nx,
                            start_ny: ny,
                            start_x_mm: x_mm,
                            start_y_mm: y_mm,
                            max_move_mm: 0.0,
                            started_at: now,
                            buffered: frame,
                        };
                        return decision;
                    }
                } else if suppress_edges && active_count == 1 && self.debug {
                    println!("[DEBUG] Touch down suppressed by Disable-While-Typing -> Passthrough");
                }
                self.last_tap = None;
                self.state = State::Passthrough;
                self.emit_forward(&mut decision, frame, cur_slot);
            }

            State::Passthrough => {
                self.emit_forward(&mut decision, frame, cur_slot);
                if active_count == 0 && !self.btn_left_down {
                    self.return_idle();
                }
            }

            State::Draining => {
                self.swallowed_since_forward = true;
                if active_count == 0 && !self.btn_left_down {
                    self.return_idle();
                }
            }

            State::Pending {
                slot_id,
                entry_slot,
                vert_edge,
                horiz_edge,
                start_nx,
                start_ny,
                start_x_mm,
                start_y_mm,
                max_move_mm,
                started_at,
                buffered,
            } => {
                let slot_id = *slot_id;
                let entry_slot = *entry_slot;
                let vert_edge = *vert_edge;
                let horiz_edge = *horiz_edge;
                let start_nx = *start_nx;
                let start_ny = *start_ny;
                let start_x_mm = *start_x_mm;
                let start_y_mm = *start_y_mm;
                let started_at = *started_at;
                buffered.extend(frame);

                // Check multi-finger, physical click, or palm FIRST
                if active_count > 1 || self.btn_left_down || any_palm {
                    if self.debug {
                        println!("[DEBUG] Pending -> Passthrough (multi-finger/click/palm)");
                    }
                    let flushed = std::mem::take(buffered);
                    self.last_tap = None;
                    self.state = if active_count == 0 && !self.btn_left_down {
                        State::Idle
                    } else {
                        State::Passthrough
                    };
                    self.emit_forward(&mut decision, flushed, entry_slot);
                    return decision;
                }

                let pinned = self.slots.get(&slot_id).copied();
                let pinned_active = pinned.is_some_and(|s| s.active);

                if let Some(s) = pinned {
                    let (x_mm, y_mm) = self.bounds.to_mm(s.x, s.y);
                    let dist = (x_mm - start_x_mm).hypot(y_mm - start_y_mm);
                    if dist > *max_move_mm {
                        *max_move_mm = dist;
                    }
                }
                let recorded_max_move = *max_move_mm;

                if !pinned_active || active_count == 0 {
                    let dur = now.saturating_duration_since(started_at);
                    let tap_match = [horiz_edge, vert_edge].into_iter().flatten().find_map(|e| {
                        let s = self.config.settings_for(e);
                        let zone_pos = if e.is_vertical() { start_ny } else { start_nx };
                        let zone = TapZone::from_norm(zone_pos);
                        if s.has_tap_in(zone) || s.has_double_tap_in(zone) {
                            Some((e, zone, *s))
                        } else {
                            None
                        }
                    });

                    if let Some((edge, zone, settings)) = tap_match {
                        if dur <= TAP_MAX_DURATION && recorded_max_move <= TAP_MAX_MOVE_MM {
                            let is_double = self.last_tap.is_some_and(|(le, lz, lt)| {
                                le == edge
                                    && lz == zone
                                    && now.saturating_duration_since(lt) <= DOUBLE_TAP_WINDOW
                            });

                            if is_double && settings.has_double_tap_in(zone) {
                                self.last_tap = None;
                                if self.debug {
                                    println!("[DEBUG] Pending -> DoubleTap({edge:?}, {zone:?})");
                                }
                                decision
                                    .gestures
                                    .push(GestureEvent::DoubleTap { edge, zone });
                            } else if settings.has_tap_in(zone) {
                                self.last_tap = Some((edge, zone, now));
                                if self.debug {
                                    println!("[DEBUG] Pending -> Tap({edge:?}, {zone:?})");
                                }
                                decision.gestures.push(GestureEvent::Tap { edge, zone });
                            } else if settings.has_double_tap_in(zone) {
                                self.last_tap = Some((edge, zone, now));
                                if self.debug {
                                    println!(
                                        "[DEBUG] Pending -> First tap recorded for DoubleTap({edge:?}, {zone:?})"
                                    );
                                }
                            }

                            self.swallowed_since_forward = true;
                            self.return_idle();
                            return decision;
                        }
                    }

                    let flushed = std::mem::take(buffered);
                    self.last_tap = None;
                    self.return_idle();
                    self.emit_forward(&mut decision, flushed, entry_slot);
                    return decision;
                }

                let Some(((nx, ny), (x_mm, y_mm))) = slot_pos(&self.slots, self.bounds, slot_id)
                else {
                    return decision;
                };

                let dx = x_mm - start_x_mm;
                let dy = y_mm - start_y_mm;

                // Resolve corner candidates by dominant axis (ignoring tap-only edges during motion)
                let v_motion = vert_edge.filter(|&e| self.config.settings_for(e).supports_motion());
                let h_motion =
                    horiz_edge.filter(|&e| self.config.settings_for(e).supports_motion());
                let chosen = match (v_motion, h_motion) {
                    (Some(v), Some(h)) => {
                        if dy.abs() >= dx.abs() {
                            v
                        } else {
                            h
                        }
                    }
                    (Some(v), None) => v,
                    (None, Some(h)) => h,
                    (None, None) => {
                        // Tap-only edge(s): once movement exceeds tap radius, flush immediately
                        if recorded_max_move > TAP_MAX_MOVE_MM {
                            let flushed = std::mem::take(buffered);
                            self.last_tap = None;
                            self.state = State::Passthrough;
                            self.emit_forward(&mut decision, flushed, entry_slot);
                        }
                        return decision;
                    }
                };

                let settings = *self.config.settings_for(chosen);
                let (along, inward, signed_along, current_along, current_cross) = match chosen {
                    Edge::Left => (dy.abs(), dx, dy, y_mm, x_mm),
                    Edge::Right => (dy.abs(), -dx, dy, y_mm, x_mm),
                    Edge::Top => (dx.abs(), dy, dx, x_mm, y_mm),
                    Edge::Bottom => (dx.abs(), -dy, dx, x_mm, y_mm),
                };

                // 1. Check inward movement (pull-down swipe OR escape to cursor passthrough)
                if settings.allow_inward_swipe
                    && inward >= settings.deadzone_mm
                    && inward > along * 1.15
                {
                    if self.debug {
                        println!("[DEBUG] Pending -> EdgeInwardSwiping({chosen:?})");
                    }
                    self.last_tap = None;
                    self.swallowed_since_forward = true;
                    let mut fired = false;
                    if inward >= settings.swipe_threshold_mm && inward > along * 1.25 {
                        fired = true;
                        decision.gestures.push(GestureEvent::Swipe {
                            edge: chosen,
                            direction: chosen.inward_direction(),
                        });
                    }
                    self.state = State::EdgeInwardSwiping {
                        slot_id,
                        edge: chosen,
                        start_x_mm,
                        start_y_mm,
                        fired,
                    };
                    return decision;
                }

                if inward >= settings.escape_mm && inward > along * 0.85 {
                    if self.debug {
                        println!(
                            "[DEBUG] Pending({chosen:?}) -> Passthrough (inward={inward:.1}mm, along={along:.1}mm)"
                        );
                    }
                    let flushed = std::mem::take(buffered);
                    self.last_tap = None;
                    self.state = State::Passthrough;
                    self.emit_forward(&mut decision, flushed, entry_slot);
                    return decision;
                }

                // 2. Check along-edge lock BEFORE dwell timeouts
                if along >= settings.deadzone_mm && along >= inward * 1.15 {
                    self.last_tap = None;
                    match settings.mode {
                        EdgeMode::Slider => {
                            if self.debug {
                                println!("[DEBUG] Pending -> EdgeSliding({chosen:?})");
                            }
                            self.swallowed_since_forward = true;
                            let first_dir = dir_from_signed(chosen, signed_along);
                            let norm_pos = if chosen.is_vertical() { ny } else { nx };
                            decision.gestures.push(GestureEvent::SlideStep {
                                edge: chosen,
                                direction: first_dir,
                                norm_pos,
                            });

                            let dt_s = now
                                .saturating_duration_since(started_at)
                                .as_secs_f64()
                                .clamp(0.01, 0.25);
                            let init_vel = (along / dt_s).min(200.0);
                            let overshoot = (along - settings.deadzone_mm).max(0.0)
                                * signed_along.signum();

                            self.state = State::EdgeSliding {
                                slot_id,
                                edge: chosen,
                                last_pos: current_along,
                                accum: overshoot,
                                last_dir: Some(first_dir),
                                last_at: now,
                                velocity_mm_s: init_vel,
                            };
                            return decision;
                        }
                        EdgeMode::Swipe => {
                            if self.debug {
                                println!("[DEBUG] Pending -> EdgeSwiping({chosen:?})");
                            }
                            self.swallowed_since_forward = true;
                            let start_along = if chosen.is_vertical() {
                                start_y_mm
                            } else {
                                start_x_mm
                            };
                            let start_cross = if chosen.is_vertical() {
                                start_x_mm
                            } else {
                                start_y_mm
                            };
                            let mut fired = false;
                            if let Some(ev) = check_swipe(
                                chosen,
                                start_along,
                                current_along,
                                start_cross,
                                current_cross,
                                settings.swipe_threshold_mm,
                            ) {
                                fired = true;
                                decision.gestures.push(ev);
                            }
                            self.state = State::EdgeSwiping {
                                slot_id,
                                edge: chosen,
                                start_along,
                                start_cross,
                                fired,
                            };
                            return decision;
                        }
                        EdgeMode::Disabled => {
                            let flushed = std::mem::take(buffered);
                            self.state = State::Passthrough;
                            self.emit_forward(&mut decision, flushed, entry_slot);
                            return decision;
                        }
                    }
                }

                // 3. Hard bounds: stationary dwell timeout, unconditional max deadline, or buffer cap
                let elapsed = now.saturating_duration_since(started_at);
                let stationary_timeout = elapsed >= PENDING_STATIONARY_TIMEOUT
                    && recorded_max_move < PENDING_STATIONARY_MAX_MOVE_MM;
                let hard_timeout =
                    elapsed >= PENDING_HARD_DEADLINE || buffered.len() >= PENDING_MAX_BUFFERED_EVENTS;

                if stationary_timeout || hard_timeout {
                    if self.debug {
                        println!("[DEBUG] Pending -> Passthrough (dwell/deadline/cap)");
                    }
                    let flushed = std::mem::take(buffered);
                    self.last_tap = None;
                    self.state = State::Passthrough;
                    self.emit_forward(&mut decision, flushed, entry_slot);
                }
            }

            State::EdgeSliding {
                slot_id,
                edge,
                last_pos,
                accum,
                last_dir,
                last_at,
                velocity_mm_s,
            } => {
                self.swallowed_since_forward = true;
                let slot_id = *slot_id;
                let edge = *edge;
                let Some(((nx, ny), (x_mm, y_mm))) = slot_pos(&self.slots, self.bounds, slot_id)
                else {
                    if active_count == 0 && !self.btn_left_down {
                        self.return_idle();
                    } else {
                        self.state = State::Draining;
                    }
                    return decision;
                };

                let settings = *self.config.settings_for(edge);
                let raw_pos = if edge.is_vertical() { y_mm } else { x_mm };
                let delta = raw_pos - *last_pos;
                *last_pos = raw_pos;

                let dt = now
                    .saturating_duration_since(*last_at)
                    .as_secs_f64()
                    .clamp(0.004, 0.15);
                *last_at = now;

                let inst_vel = delta.abs() / dt;
                *velocity_mm_s = 0.30 * inst_vel + 0.70 * *velocity_mm_s;

                let gain = if settings.acceleration {
                    1.0 + ((*velocity_mm_s - 35.0) / 85.0).clamp(0.0, 1.2)
                } else {
                    1.0
                };

                *accum += delta * gain;

                let step = settings.step_mm.max(0.5);
                let rev_step = step * 1.15;
                let norm_pos = if edge.is_vertical() { ny } else { nx };
                let mut emitted = 0usize;

                while accum.abs() >= step && emitted < MAX_SLIDE_STEPS_PER_FRAME {
                    let step_dir = dir_from_signed(edge, *accum);
                    let required = if *last_dir.as_ref().unwrap_or(&step_dir) != step_dir {
                        rev_step
                    } else {
                        step
                    };
                    if accum.abs() < required {
                        break;
                    }
                    if *accum > 0.0 {
                        *accum -= required;
                    } else {
                        *accum += required;
                    }
                    *last_dir = Some(step_dir);
                    decision.gestures.push(GestureEvent::SlideStep {
                        edge,
                        direction: step_dir,
                        norm_pos,
                    });
                    emitted += 1;
                }
                if emitted >= MAX_SLIDE_STEPS_PER_FRAME {
                    *accum = 0.0;
                }
            }

            State::EdgeSwiping {
                slot_id,
                edge,
                start_along,
                start_cross,
                fired,
            } => {
                self.swallowed_since_forward = true;
                let slot_id = *slot_id;
                let edge = *edge;
                let Some((_, (x_mm, y_mm))) = slot_pos(&self.slots, self.bounds, slot_id) else {
                    if active_count == 0 && !self.btn_left_down {
                        self.return_idle();
                    } else {
                        self.state = State::Draining;
                    }
                    return decision;
                };
                if !*fired {
                    let threshold = self.config.settings_for(edge).swipe_threshold_mm;
                    let (cur_along, cur_cross) = if edge.is_vertical() {
                        (y_mm, x_mm)
                    } else {
                        (x_mm, y_mm)
                    };
                    if let Some(ev) = check_swipe(
                        edge,
                        *start_along,
                        cur_along,
                        *start_cross,
                        cur_cross,
                        threshold,
                    ) {
                        *fired = true;
                        decision.gestures.push(ev);
                    }
                }
            }

            State::EdgeInwardSwiping {
                slot_id,
                edge,
                start_x_mm,
                start_y_mm,
                fired,
            } => {
                self.swallowed_since_forward = true;
                let slot_id = *slot_id;
                let edge = *edge;
                let Some((_, (x_mm, y_mm))) = slot_pos(&self.slots, self.bounds, slot_id) else {
                    if active_count == 0 && !self.btn_left_down {
                        self.return_idle();
                    } else {
                        self.state = State::Draining;
                    }
                    return decision;
                };
                if !*fired {
                    let threshold = self.config.settings_for(edge).swipe_threshold_mm;
                    let dx = x_mm - *start_x_mm;
                    let dy = y_mm - *start_y_mm;
                    let (inward, along) = match edge {
                        Edge::Left => (dx, dy.abs()),
                        Edge::Right => (-dx, dy.abs()),
                        Edge::Top => (dy, dx.abs()),
                        Edge::Bottom => (-dy, dx.abs()),
                    };
                    if inward >= threshold && inward > along * 1.25 {
                        *fired = true;
                        decision.gestures.push(GestureEvent::Swipe {
                            edge,
                            direction: edge.inward_direction(),
                        });
                    }
                }
            }
        }

        decision
    }
}

fn slot_pos(
    slots: &BTreeMap<i32, SlotState>,
    bounds: TouchpadBounds,
    slot_id: i32,
) -> Option<((f64, f64), (f64, f64))> {
    let s = slots.get(&slot_id)?;
    if !s.active {
        return None;
    }
    Some((bounds.normalize(s.x, s.y), bounds.to_mm(s.x, s.y)))
}

fn set_bit(mask: &mut u8, bit: u8, on: bool) {
    if on {
        *mask |= 1 << bit;
    } else {
        *mask &= !(1 << bit);
    }
}

fn dir_from_signed(edge: Edge, delta: f64) -> Direction {
    if edge.is_vertical() {
        if delta < 0.0 {
            Direction::Up
        } else {
            Direction::Down
        }
    } else if delta >= 0.0 {
        Direction::Right
    } else {
        Direction::Left
    }
}

fn check_swipe(
    edge: Edge,
    start_along: f64,
    current_along: f64,
    start_cross: f64,
    current_cross: f64,
    threshold_mm: f64,
) -> Option<GestureEvent> {
    let delta = current_along - start_along;
    let cross = (current_cross - start_cross).abs();
    if delta.abs() >= threshold_mm && delta.abs() > cross * 1.4 {
        Some(GestureEvent::Swipe {
            edge,
            direction: dir_from_signed(edge, delta),
        })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds() -> TouchpadBounds {
        TouchpadBounds {
            min_x: 0,
            max_x: 3840,
            min_y: 0,
            max_y: 2400,
            res_x: 32,
            res_y: 32,
        }
    }

    fn syn() -> InputEvent {
        InputEvent::new(EventType::SYNCHRONIZATION, 0, 0)
    }

    fn abs(axis: AbsoluteAxisType, val: i32) -> InputEvent {
        InputEvent::new(EventType::ABSOLUTE, axis.0, val)
    }

    fn key(k: Key, val: i32) -> InputEvent {
        InputEvent::new(EventType::KEY, k.0, val)
    }

    fn send_frame(
        engine: &mut GestureEngine,
        events: &[InputEvent],
        t: Instant,
        dwt: bool,
    ) -> FrameDecision {
        let mut last = None;
        for &ev in events {
            last = engine.push_event_at(ev, t, dwt);
        }
        engine.push_event_at(syn(), t, dwt).or(last).unwrap()
    }

    #[test]
    fn center_touch_passes_through_immediately() {
        let mut engine = GestureEngine::new(bounds(), GestureConfig::default());
        let t = Instant::now();
        let d = send_frame(
            &mut engine,
            &[
                abs(AbsoluteAxisType::ABS_MT_SLOT, 0),
                abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, 1),
                abs(AbsoluteAxisType::ABS_MT_POSITION_X, 1920),
                abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 1200),
            ],
            t,
            false,
        );
        assert!(!d.forward_events.is_empty());
        assert!(d.gestures.is_empty());
    }

    #[test]
    fn bottom_edge_single_tap_zones_work() {
        let mut engine = GestureEngine::new(bounds(), GestureConfig::default());
        let t = Instant::now();

        for (x, expected_zone) in [
            (400, TapZone::Start),
            (1920, TapZone::Center),
            (3400, TapZone::End),
        ] {
            let d1 = send_frame(
                &mut engine,
                &[
                    abs(AbsoluteAxisType::ABS_MT_SLOT, 0),
                    abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, 1),
                    abs(AbsoluteAxisType::ABS_MT_POSITION_X, x),
                    abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 2320),
                ],
                t,
                false,
            );
            assert!(d1.forward_events.is_empty());

            let d2 = send_frame(
                &mut engine,
                &[abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, -1)],
                t + Duration::from_millis(60),
                false,
            );
            assert!(d2.forward_events.is_empty());
            assert_eq!(
                d2.gestures,
                vec![GestureEvent::Tap {
                    edge: Edge::Bottom,
                    zone: expected_zone
                }]
            );
        }
    }

    #[test]
    fn bottom_edge_double_tap_works() {
        let mut cfg = GestureConfig::default();
        cfg.bottom.tap_zones = [false; 3];
        cfg.bottom.double_tap_zones = [true; 3];
        let mut engine = GestureEngine::new(bounds(), cfg);
        let t = Instant::now();

        let _ = send_frame(
            &mut engine,
            &[
                abs(AbsoluteAxisType::ABS_MT_SLOT, 0),
                abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, 1),
                abs(AbsoluteAxisType::ABS_MT_POSITION_X, 1920),
                abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 2320),
            ],
            t,
            false,
        );
        let d1 = send_frame(
            &mut engine,
            &[abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, -1)],
            t + Duration::from_millis(50),
            false,
        );
        assert!(d1.gestures.is_empty());

        let _ = send_frame(
            &mut engine,
            &[
                abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, 2),
                abs(AbsoluteAxisType::ABS_MT_POSITION_X, 1920),
                abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 2320),
            ],
            t + Duration::from_millis(140),
            false,
        );
        let d2 = send_frame(
            &mut engine,
            &[abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, -1)],
            t + Duration::from_millis(190),
            false,
        );
        assert_eq!(
            d2.gestures,
            vec![GestureEvent::DoubleTap {
                edge: Edge::Bottom,
                zone: TapZone::Center
            }]
        );
    }

    #[test]
    fn top_edge_pull_down_inward_swipe_works() {
        let mut engine = GestureEngine::new(bounds(), GestureConfig::default());
        let t = Instant::now();

        let d1 = send_frame(
            &mut engine,
            &[
                abs(AbsoluteAxisType::ABS_MT_SLOT, 0),
                abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, 1),
                abs(AbsoluteAxisType::ABS_MT_POSITION_X, 1920),
                abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 64),
            ],
            t,
            false,
        );
        assert!(d1.forward_events.is_empty());

        let d2 = send_frame(
            &mut engine,
            &[abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 640)],
            t + Duration::from_millis(45),
            false,
        );
        assert!(d2.forward_events.is_empty());
        assert_eq!(
            d2.gestures,
            vec![GestureEvent::Swipe {
                edge: Edge::Top,
                direction: Direction::Down
            }]
        );
    }

    #[test]
    fn dwt_suppresses_right_edge_palm_while_typing() {
        let mut engine = GestureEngine::new(bounds(), GestureConfig::default());
        let t = Instant::now();

        let d = send_frame(
            &mut engine,
            &[
                abs(AbsoluteAxisType::ABS_MT_SLOT, 0),
                abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, 1),
                abs(AbsoluteAxisType::ABS_MT_POSITION_X, 3780),
                abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 1200),
            ],
            t,
            true,
        );
        assert!(!d.forward_events.is_empty());
        assert!(d.gestures.is_empty());
    }

    #[test]
    fn left_edge_slide_from_bottom_corner_works() {
        let mut engine = GestureEngine::new(bounds(), GestureConfig::default());
        let t = Instant::now();

        let _ = send_frame(
            &mut engine,
            &[
                abs(AbsoluteAxisType::ABS_MT_SLOT, 0),
                abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, 1),
                abs(AbsoluteAxisType::ABS_MT_POSITION_X, 64),
                abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 2368),
            ],
            t,
            false,
        );
        let d2 = send_frame(
            &mut engine,
            &[abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 2240)],
            t + Duration::from_millis(20),
            false,
        );
        assert_eq!(d2.gestures.len(), 1);
        assert!(matches!(
            d2.gestures[0],
            GestureEvent::SlideStep {
                edge: Edge::Left,
                direction: Direction::Up,
                ..
            }
        ));
    }

    #[test]
    fn physical_click_on_bottom_edge_aborts_tap_and_passes_through() {
        let mut engine = GestureEngine::new(bounds(), GestureConfig::default());
        let t = Instant::now();

        let _ = send_frame(
            &mut engine,
            &[
                abs(AbsoluteAxisType::ABS_MT_SLOT, 0),
                abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, 1),
                abs(AbsoluteAxisType::ABS_MT_POSITION_X, 1920),
                abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 2320),
            ],
            t,
            false,
        );
        let d2 = send_frame(&mut engine, &[key(Key::BTN_LEFT, 1)], t, false);
        assert!(!d2.forward_events.is_empty());
        assert!(d2.gestures.is_empty());
    }

    #[test]
    fn pending_hard_deadline_prevents_wedge_after_small_move() {
        let mut engine = GestureEngine::new(bounds(), GestureConfig::default());
        let t = Instant::now();

        // Touch down on left edge
        let _ = send_frame(
            &mut engine,
            &[
                abs(AbsoluteAxisType::ABS_MT_SLOT, 0),
                abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, 1),
                abs(AbsoluteAxisType::ABS_MT_POSITION_X, 64),
                abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 1200),
            ],
            t,
            false,
        );
        // Move 1.5mm (> 1.0mm stationary limit, < 2.2mm deadzone) and stall
        let d1 = send_frame(
            &mut engine,
            &[abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 1152)],
            t + Duration::from_millis(100),
            false,
        );
        assert!(d1.forward_events.is_empty());

        // Past hard 550ms deadline -> MUST flush to Passthrough (never wedge!)
        let d2 = send_frame(
            &mut engine,
            &[abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 1150)],
            t + Duration::from_millis(600),
            false,
        );
        assert!(!d2.forward_events.is_empty());
    }

    #[test]
    fn secondary_finger_during_slide_does_not_hijack_pinned_slot() {
        let mut engine = GestureEngine::new(bounds(), GestureConfig::default());
        let t = Instant::now();

        let _ = send_frame(
            &mut engine,
            &[
                abs(AbsoluteAxisType::ABS_MT_SLOT, 0),
                abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, 1),
                abs(AbsoluteAxisType::ABS_MT_POSITION_X, 1000),
                abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 2320),
            ],
            t,
            false,
        );
        let d1 = send_frame(
            &mut engine,
            &[abs(AbsoluteAxisType::ABS_MT_POSITION_X, 1128)],
            t + Duration::from_millis(30),
            false,
        );
        assert_eq!(d1.gestures.len(), 1);

        let d2 = send_frame(
            &mut engine,
            &[
                abs(AbsoluteAxisType::ABS_MT_SLOT, 1),
                abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, 2),
                abs(AbsoluteAxisType::ABS_MT_POSITION_X, 3000),
                abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 1000),
            ],
            t + Duration::from_millis(50),
            false,
        );
        assert!(d2.gestures.is_empty());

        let d3 = send_frame(
            &mut engine,
            &[
                abs(AbsoluteAxisType::ABS_MT_SLOT, 0),
                abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, -1),
            ],
            t + Duration::from_millis(70),
            false,
        );
        assert!(d3.gestures.is_empty());
        assert!(d3.forward_events.is_empty());

        let d4 = send_frame(
            &mut engine,
            &[
                abs(AbsoluteAxisType::ABS_MT_SLOT, 1),
                abs(AbsoluteAxisType::ABS_MT_POSITION_X, 3500),
            ],
            t + Duration::from_millis(90),
            false,
        );
        assert!(d4.gestures.is_empty());

        let _ = send_frame(
            &mut engine,
            &[abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, -1)],
            t + Duration::from_millis(110),
            false,
        );

        let d5 = send_frame(
            &mut engine,
            &[
                abs(AbsoluteAxisType::ABS_MT_SLOT, 0),
                abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, 3),
                abs(AbsoluteAxisType::ABS_MT_POSITION_X, 1920),
                abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 1200),
            ],
            t + Duration::from_millis(150),
            false,
        );
        assert!(!d5.forward_events.is_empty());
        assert_eq!(d5.resync_slot, Some(0));
    }

    #[test]
    fn unbound_tap_zone_flushes_through_as_normal_click() {
        let mut cfg = GestureConfig::default();
        // Only Start and End bound on Top (Center is unbound!)
        cfg.top.tap_zones = [true, false, true];
        let mut engine = GestureEngine::new(bounds(), cfg);
        let t = Instant::now();

        let _ = send_frame(
            &mut engine,
            &[
                abs(AbsoluteAxisType::ABS_MT_SLOT, 0),
                abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, 1),
                abs(AbsoluteAxisType::ABS_MT_POSITION_X, 1920), // Center
                abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 64),   // Top edge
            ],
            t,
            false,
        );
        let d = send_frame(
            &mut engine,
            &[abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, -1)],
            t + Duration::from_millis(50),
            false,
        );
        assert!(d.gestures.is_empty());
        assert!(!d.forward_events.is_empty());
    }

    #[test]
    fn micro_jitter_does_not_wipe_slider_progress() {
        let mut cfg = GestureConfig::default();
        cfg.bottom.acceleration = false;
        let mut engine = GestureEngine::new(bounds(), cfg);
        let t = Instant::now();

        let _ = send_frame(
            &mut engine,
            &[
                abs(AbsoluteAxisType::ABS_MT_SLOT, 0),
                abs(AbsoluteAxisType::ABS_MT_TRACKING_ID, 1),
                abs(AbsoluteAxisType::ABS_MT_POSITION_X, 1000),
                abs(AbsoluteAxisType::ABS_MT_POSITION_Y, 2320),
            ],
            t,
            false,
        );
        let _ = send_frame(
            &mut engine,
            &[abs(AbsoluteAxisType::ABS_MT_POSITION_X, 1080)],
            t + Duration::from_millis(30),
            false,
        );
        let _ = send_frame(
            &mut engine,
            &[abs(AbsoluteAxisType::ABS_MT_POSITION_X, 1144)],
            t + Duration::from_millis(80),
            false,
        );
        let _ = send_frame(
            &mut engine,
            &[abs(AbsoluteAxisType::ABS_MT_POSITION_X, 1141)],
            t + Duration::from_millis(110),
            false,
        );
        let d = send_frame(
            &mut engine,
            &[abs(AbsoluteAxisType::ABS_MT_POSITION_X, 1183)],
            t + Duration::from_millis(160),
            false,
        );
        assert_eq!(d.gestures.len(), 1);
    }
}
