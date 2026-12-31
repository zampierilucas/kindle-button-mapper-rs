use crate::action;
use crate::config::{DeviceConfig, DpadDirection, Trigger};
use crate::kolayout::KoLayout;
use crate::vkeyboard;
use evdev::Key;
use log::{debug, info};
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub struct Mapper {
    mappings: HashMap<Key, String>,
    long_press_mappings: HashMap<Key, String>,
    dpad_mappings: HashMap<DpadDirection, String>,
    dpad_longpress_mappings: HashMap<DpadDirection, String>,
    trigger_mappings: HashMap<Trigger, String>,
    trigger_longpress_mappings: HashMap<Trigger, String>,
    stick_left_mappings: HashMap<DpadDirection, String>,
    stick_right_mappings: HashMap<DpadDirection, String>,
    stick_deadzone: i32,
    stick_pushed: HashMap<u16, bool>,
    gesture_mappings: HashMap<String, String>,
    gesture_min_percent: i32,
    gesture_tolerance: f32,
    gesture_templates: Vec<(String, Vec<crate::gesture::Point>)>,
    stroke: crate::gesture::Stroke,
    debounce_ms: u64,
    long_press_ms: u64,
    repeat_ms: u64,
    log_buttons: bool,
    passthrough: bool,
    kolayout: Option<KoLayout>,
    last_press: HashMap<Key, Instant>,
    press_start: HashMap<Key, Instant>,
    long_press_fired: HashMap<Key, bool>,
    fired_on_press: HashMap<Key, bool>,
    last_repeat: HashMap<Key, Instant>,
    last_dpad: HashMap<DpadDirection, Instant>,
    last_trigger: HashMap<Trigger, Instant>,
    trigger_state: HashMap<Trigger, bool>, // Track if trigger is currently pressed
    // D-pad hold tracking (handles press-release-press auto-repeat pattern)
    dpad_sequence_start: HashMap<DpadDirection, Instant>,  // First press in sequence
    dpad_last_event: HashMap<DpadDirection, Instant>,      // Last event time
    dpad_longpress_fired: HashMap<DpadDirection, bool>,
    // Trigger hold tracking (handles press-release-press auto-repeat pattern)
    trigger_sequence_start: HashMap<Trigger, Instant>,  // First press in sequence
    trigger_last_event: HashMap<Trigger, Instant>,      // Last event time
    trigger_longpress_fired: HashMap<Trigger, bool>,
    held_keys: HashMap<Key, u16>,
    held_dpad: HashMap<DpadDirection, u16>,
}

fn is_mouse_button(key: Key) -> bool {
    (Key::BTN_LEFT.code()..=Key::BTN_TASK.code()).contains(&key.code())
}

impl Mapper {
    pub fn new(cfg: &DeviceConfig, s: &crate::WorkerSettings) -> Self {
        Self {
            mappings: cfg.mappings.clone(),
            long_press_mappings: cfg.long_press_mappings.clone(),
            dpad_mappings: cfg.dpad_mappings.clone(),
            dpad_longpress_mappings: cfg.dpad_longpress_mappings.clone(),
            trigger_mappings: cfg.trigger_mappings.clone(),
            trigger_longpress_mappings: cfg.trigger_longpress_mappings.clone(),
            stick_left_mappings: cfg.stick_left_mappings.clone(),
            stick_right_mappings: cfg.stick_right_mappings.clone(),
            stick_deadzone: s.stick_deadzone,
            stick_pushed: HashMap::new(),
            gesture_mappings: cfg.gesture_mappings.clone(),
            gesture_min_percent: s.gesture_min_percent,
            gesture_tolerance: s.gesture_tolerance,
            gesture_templates: s.gesture_templates.clone(),
            stroke: crate::gesture::Stroke::default(),
            debounce_ms: s.debounce_ms,
            long_press_ms: s.long_press_ms,
            repeat_ms: s.repeat_ms,
            log_buttons: s.log_buttons,
            passthrough: cfg.passthrough || cfg.mouse,
            kolayout: cfg.keyboard_layout.as_deref().and_then(KoLayout::load),
            last_press: HashMap::new(),
            press_start: HashMap::new(),
            long_press_fired: HashMap::new(),
            fired_on_press: HashMap::new(),
            last_repeat: HashMap::new(),
            last_dpad: HashMap::new(),
            last_trigger: HashMap::new(),
            trigger_state: HashMap::new(),
            dpad_sequence_start: HashMap::new(),
            dpad_last_event: HashMap::new(),
            dpad_longpress_fired: HashMap::new(),
            trigger_sequence_start: HashMap::new(),
            trigger_last_event: HashMap::new(),
            trigger_longpress_fired: HashMap::new(),
            held_keys: HashMap::new(),
            held_dpad: HashMap::new(),
        }
    }

    fn key_down(&self, script: Option<&String>) -> Option<u16> {
        let code = script.and_then(|s| action::single_key(s))?;
        vkeyboard::forward(code, 1).then_some(code)
    }

    pub fn release_held(&mut self) {
        for code in self.held_keys.drain().map(|(_, c)| c).chain(self.held_dpad.drain().map(|(_, c)| c)) {
            vkeyboard::forward(code, 0);
        }
        self.press_start.clear();
        self.long_press_fired.clear();
        self.fired_on_press.clear();
        self.last_repeat.clear();
    }

    /// Whether this key belongs to the mapper. Anything else is the device's
    /// own, and in passthrough mode it has to keep working.
    fn claims(&self, key: Key) -> bool {
        self.mappings.contains_key(&key) || self.long_press_mappings.contains_key(&key)
    }

    /// Relay a key the mapper grabbed but does not want. Debounce and the
    /// press bookkeeping are for firing actions, a relayed keystroke is
    /// passed on exactly as it arrived.
    fn relay(&mut self, key: Key, value: i32) -> bool {
        if !self.passthrough || self.claims(key) {
            return false;
        }
        // KOReader maps this node through a hardcoded US table, so anything the
        // layout renames goes to it as text instead of as a keycode. Declines
        // whenever KOReader is down, leaving X to the XKB override.
        if let Some(layout) = self.kolayout.as_mut() {
            if layout.consume(key.code(), value) {
                return true;
            }
        }
        let relayed = if is_mouse_button(key) {
            vkeyboard::pointer_button(key.code(), value)
        } else {
            vkeyboard::forward(key.code(), value)
        };
        if !relayed {
            debug!("Passthrough dropped {:?}, no virtual device to relay into", key);
        }
        true
    }

    pub fn handle_press(&mut self, key: Key) {
        if self.relay(key, 1) {
            return;
        }
        // Debounce check
        if let Some(last) = self.last_press.get(&key) {
            if last.elapsed() < Duration::from_millis(self.debounce_ms) {
                debug!("Debounced key {:?}", key);
                return;
            }
        }

        self.last_press.insert(key, Instant::now());
        self.press_start.insert(key, Instant::now());
        self.long_press_fired.insert(key, false);

        if !self.long_press_mappings.contains_key(&key) {
            if let Some(code) = self.key_down(self.mappings.get(&key)) {
                if self.log_buttons {
                    info!("Button: {:?} (code: {}) -> key {} held", key, key.code(), code);
                }
                self.held_keys.insert(key, code);
                self.last_repeat.remove(&key);
                return;
            }
        }

        // Fire on the way down. A key with a long press mapping has to wait for
        // the release to tell the two apart.
        if self.long_press_mappings.contains_key(&key) {
            return;
        }
        if let Some(script) = self.mappings.get(&key) {
            if self.log_buttons {
                info!("Button: {:?} (code: {}) -> {}", key, key.code(), script);
            }
            execute_script(script);
            self.fired_on_press.insert(key, true);
            self.last_repeat.insert(key, Instant::now());
        } else if self.log_buttons {
            // Log unmapped buttons for debugging
            info!("Button: {:?} (code: {}) [unmapped]", key, key.code());
        }
    }

    pub fn handle_held(&mut self, key: Key) {
        if self.relay(key, 2) {
            return;
        }
        if let Some(&code) = self.held_keys.get(&key) {
            let due = self.repeat_ms > 0
                && self.press_start.get(&key).is_some_and(|s| s.elapsed() >= Duration::from_millis(self.long_press_ms))
                && self.last_repeat.get(&key).is_none_or(|t| t.elapsed() >= Duration::from_millis(self.repeat_ms));
            if due {
                vkeyboard::forward(code, 2);
                self.last_repeat.insert(key, Instant::now());
            }
            return;
        }
        // Check if we've started long press mode
        let long_press_active = self.long_press_fired.get(&key).copied().unwrap_or(false);

        if let Some(start) = self.press_start.get(&key) {
            let elapsed = start.elapsed();

            // Check for long press threshold
            if elapsed >= Duration::from_millis(self.long_press_ms) {
                // First time entering long press mode - check for long press mapping
                if !long_press_active {
                    if let Some(script) = self.long_press_mappings.get(&key) {
                        if self.log_buttons {
                            info!("Long press: {:?} (code: {}) -> {}", key, key.code(), script);
                        }
                        execute_script(script);
                        self.long_press_fired.insert(key, true);
                        self.last_repeat.insert(key, Instant::now());
                        return;
                    }
                }

                // A long-press binding fires once per hold. Falling through
                // would repeat the short action underneath it.
                if self.long_press_mappings.contains_key(&key) {
                    return;
                }

                // Repeat mode: repeat the normal action at repeat_ms interval
                if self.repeat_ms > 0 {
                    let should_repeat = self
                        .last_repeat
                        .get(&key)
                        .map(|last| last.elapsed() >= Duration::from_millis(self.repeat_ms))
                        .unwrap_or(true);

                    if should_repeat {
                        if let Some(script) = self.mappings.get(&key) {
                            debug!("Repeat: {:?} (code: {}) -> {}", key, key.code(), script);
                            action::repeat(script);
                            self.last_repeat.insert(key, Instant::now());
                            // Mark as fired so release doesn't trigger again
                            self.long_press_fired.insert(key, true);
                        }
                    }
                }
            }
        }
    }

    pub fn tick(&mut self) {
        let pending: Vec<Key> = self
            .press_start
            .keys()
            .filter(|k| self.long_press_mappings.contains_key(k))
            .copied()
            .collect();
        for key in pending {
            self.handle_held(key);
        }
    }

    pub fn handle_release(&mut self, key: Key) {
        if self.relay(key, 0) {
            return;
        }
        if let Some(code) = self.held_keys.remove(&key) {
            vkeyboard::forward(code, 0);
            self.press_start.remove(&key);
            self.long_press_fired.remove(&key);
            self.last_repeat.remove(&key);
            return;
        }
        // A debounced press never registers in press_start, so its release
        // must not fire the action either.
        let had_press = self.press_start.remove(&key).is_some();
        let long_press_fired = self.long_press_fired.remove(&key).unwrap_or(false);
        let fired_on_press = self.fired_on_press.remove(&key).unwrap_or(false);
        self.last_repeat.remove(&key);

        if fired_on_press {
            debug!("Skipping release for {:?} (already fired on press)", key);
            return;
        }

        if !had_press {
            debug!("Skipping release for {:?} (press was debounced)", key);
            return;
        }

        // If long press was already fired, don't execute normal action
        if long_press_fired {
            debug!("Skipping normal action for {:?} (long press/repeat fired)", key);
            return;
        }

        // Execute normal mapping
        if let Some(script) = self.mappings.get(&key) {
            if self.log_buttons {
                info!("Button: {:?} (code: {}) -> {}", key, key.code(), script);
            }
            execute_script(script);
        } else if self.log_buttons {
            // Log unmapped buttons for debugging
            info!("Button: {:?} (code: {}) [unmapped]", key, key.code());
        }
    }

    /// Handle D-pad axis event
    /// Hat0X: -1 = left, +1 = right, 0 = center
    /// Hat0Y: -1 = up, +1 = down, 0 = center
    ///
    /// Handles controllers that send press-release-press cycles for auto-repeat
    /// rather than holding the axis value. We detect a "sequence" by checking
    /// if events arrive within 300ms of each other.
    pub fn handle_dpad(&mut self, axis: u16, value: i32) {
        let direction = match (axis, value) {
            (16, -1) => Some(DpadDirection::Left),   // Hat0X = -1
            (16, 1) => Some(DpadDirection::Right),   // Hat0X = +1
            (17, -1) => Some(DpadDirection::Up),     // Hat0Y = -1
            (17, 1) => Some(DpadDirection::Down),    // Hat0Y = +1
            _ => None, // Center (0) = release
        };

        let axis_dirs = match axis {
            16 => [DpadDirection::Left, DpadDirection::Right],
            17 => [DpadDirection::Up, DpadDirection::Down],
            _ => return,
        };
        for d in axis_dirs {
            if Some(d) != direction {
                if let Some(code) = self.held_dpad.remove(&d) {
                    vkeyboard::forward(code, 0);
                }
            }
        }
        if let Some(dir) = direction {
            if self.held_dpad.contains_key(&dir) {
                return;
            }
            if !self.dpad_longpress_mappings.contains_key(&dir) {
                if let Some(code) = self.key_down(self.dpad_mappings.get(&dir)) {
                    if self.log_buttons {
                        info!("D-pad: {:?} -> key {} held", dir, code);
                    }
                    self.held_dpad.insert(dir, code);
                    return;
                }
            }
        }

        // Handle release (value = 0) - just update last_event time, don't clear sequence
        if value == 0 {
            let dirs: Vec<DpadDirection> = match axis {
                16 => vec![DpadDirection::Left, DpadDirection::Right],
                17 => vec![DpadDirection::Up, DpadDirection::Down],
                _ => vec![],
            };
            for dir in dirs {
                self.dpad_last_event.insert(dir, Instant::now());
            }
            return;
        }

        if let Some(dir) = direction {
            let now = Instant::now();

            // Check if this is a new sequence or continuation of existing one
            // A sequence continues if last event was within 300ms
            let is_new_sequence = self.dpad_last_event.get(&dir)
                .map(|last| last.elapsed() > Duration::from_millis(300))
                .unwrap_or(true);

            self.dpad_last_event.insert(dir, now);

            if is_new_sequence {
                // Debounce check for new sequence
                if let Some(last) = self.last_dpad.get(&dir) {
                    if last.elapsed() < Duration::from_millis(self.debounce_ms) {
                        debug!("Debounced dpad {:?}", dir);
                        return;
                    }
                }
                self.last_dpad.insert(dir, now);
                self.dpad_sequence_start.insert(dir, now);
                self.dpad_longpress_fired.insert(dir, false);

                // Execute normal mapping on first press of sequence
                if let Some(script) = self.dpad_mappings.get(&dir) {
                    if self.log_buttons {
                        info!("D-pad: {:?} -> {}", dir, script);
                    }
                    execute_script(script);
                } else if self.log_buttons {
                    info!("D-pad: {:?} [unmapped]", dir);
                }
            } else {
                // Continuation of sequence - check for long press
                self.handle_dpad_held(dir);
            }
        }
    }

    fn handle_dpad_held(&mut self, dir: DpadDirection) {
        let long_press_fired = self.dpad_longpress_fired.get(&dir).copied().unwrap_or(false);

        if let Some(start) = self.dpad_sequence_start.get(&dir) {
            let elapsed = start.elapsed();

            // Check for long press threshold
            if elapsed >= Duration::from_millis(self.long_press_ms) {
                // A long-press binding fires once per hold; only a plain
                // mapping keeps repeating while held.
                if let Some(script) = self.dpad_longpress_mappings.get(&dir) {
                    if !long_press_fired {
                        if self.log_buttons {
                            info!("D-pad long press: {:?} -> {}", dir, script);
                        }
                        self.dpad_longpress_fired.insert(dir, true);
                        execute_script(script);
                    }
                } else if let Some(script) = self.dpad_mappings.get(&dir) {
                    debug!("D-pad repeat: {:?} -> {}", dir, script);
                    action::repeat(script);
                }
            }
        }
    }

    /// Handle trigger axis event
    /// Gas (code 9): RT - value 0 (released) to 1023 (fully pressed)
    /// Brake (code 10): LT - value 0 (released) to 1023 (fully pressed)
    ///
    /// Handles controllers that send press-release-press cycles for auto-repeat.
    pub fn handle_touch(&mut self, down: bool) {
        if down {
            self.stroke.press();
            return;
        }
        let path = match self.stroke.release() {
            Some(p) => p,
            None => return,
        };
        if crate::gesture::travel(&path) < self.gesture_min_percent as f32 {
            return;
        }
        let name = match crate::gesture::nearest(&path, &self.gesture_templates) {
            Some((n, d)) if d <= self.gesture_tolerance => n.to_string(),
            Some((n, d)) => {
                info!("Gesture: no match (nearest '{}' at {:.2}, tolerance {:.2})", n, d, self.gesture_tolerance);
                return;
            }
            None => {
                info!("Gesture: no match (no gestures recorded)");
                return;
            }
        };
        let script = self.gesture_mappings.get(&name).cloned();
        info!("Gesture '{}' -> {}", name, script.as_deref().unwrap_or("[unmapped]"));
        if let Some(script) = script {
            execute_script(&script);
        }
    }

    pub fn handle_touch_move(&mut self, horizontal: bool, pct: i32) {
        self.stroke.axis(horizontal, pct);
    }

    /// End of an input report. Contact position is sampled here.
    pub fn handle_sync(&mut self) {
        self.stroke.sync();
    }

    pub fn handle_stick(&mut self, axis: u16, pct: i32) {
        let (mappings, stick, horizontal) = match axis {
            0 | 1 => (&self.stick_left_mappings, "left", axis == 0),
            3 | 4 => (&self.stick_right_mappings, "right", axis == 3),
            _ => return,
        };
        if pct.abs() < self.stick_deadzone {
            self.stick_pushed.insert(axis, false);
            return;
        }
        let dir = match (horizontal, pct > 0) {
            (true, false) => DpadDirection::Left,
            (true, true) => DpadDirection::Right,
            (false, false) => DpadDirection::Up,
            (false, true) => DpadDirection::Down,
        };
        let script = mappings.get(&dir).cloned();
        if self.stick_pushed.insert(axis, true) == Some(true) {
            return;
        }
        if self.log_buttons {
            info!("Stick {}: {:?} -> {}", stick, dir, script.as_deref().unwrap_or("[unmapped]"));
        }
        if let Some(script) = script {
            execute_script(&script);
        }
    }

    pub fn handle_trigger(&mut self, axis: u16, value: i32) {
        let trigger = match axis {
            9 => Trigger::RT,   // Gas = Right Trigger
            10 => Trigger::LT,  // Brake = Left Trigger
            _ => return,
        };

        // Treat as pressed if value > 512 (halfway), released otherwise
        let pressed = value > 512;
        let was_pressed = self.trigger_state.get(&trigger).copied().unwrap_or(false);
        let now = Instant::now();

        // Handle release - just update last_event time
        if !pressed && was_pressed {
            self.trigger_last_event.insert(trigger, now);
            self.trigger_state.insert(trigger, false);
            return;
        }

        // Handle press (new or repeat)
        if pressed && !was_pressed {
            // Check if this is a new sequence or continuation
            let is_new_sequence = self.trigger_last_event.get(&trigger)
                .map(|last| last.elapsed() > Duration::from_millis(300))
                .unwrap_or(true);

            self.trigger_last_event.insert(trigger, now);
            self.trigger_state.insert(trigger, true);

            if is_new_sequence {
                // Debounce check for new sequence
                if let Some(last) = self.last_trigger.get(&trigger) {
                    if last.elapsed() < Duration::from_millis(self.debounce_ms) {
                        debug!("Debounced trigger {:?}", trigger);
                        return;
                    }
                }
                self.last_trigger.insert(trigger, now);
                self.trigger_sequence_start.insert(trigger, now);
                self.trigger_longpress_fired.insert(trigger, false);

                // Execute mapping on first press of sequence
                if let Some(script) = self.trigger_mappings.get(&trigger) {
                    if self.log_buttons {
                        info!("Trigger: {:?} -> {}", trigger, script);
                    }
                    execute_script(script);
                } else if self.log_buttons {
                    info!("Trigger: {:?} [unmapped]", trigger);
                }
            } else {
                // Continuation of sequence - check for long press
                self.handle_trigger_held(trigger);
            }
        }
        // Handle held (already pressed, still pressed - continuous axis value)
        else if pressed && was_pressed {
            self.trigger_last_event.insert(trigger, now);
            self.handle_trigger_held(trigger);
        }
    }

    fn handle_trigger_held(&mut self, trigger: Trigger) {
        let long_press_fired = self.trigger_longpress_fired.get(&trigger).copied().unwrap_or(false);

        if let Some(start) = self.trigger_sequence_start.get(&trigger) {
            let elapsed = start.elapsed();

            // Check for long press threshold
            if elapsed >= Duration::from_millis(self.long_press_ms) {
                // A long-press binding fires once per hold; only a plain
                // mapping keeps repeating while held.
                if let Some(script) = self.trigger_longpress_mappings.get(&trigger) {
                    if !long_press_fired {
                        if self.log_buttons {
                            info!("Trigger long press: {:?} -> {}", trigger, script);
                        }
                        self.trigger_longpress_fired.insert(trigger, true);
                        execute_script(script);
                    }
                } else if let Some(script) = self.trigger_mappings.get(&trigger) {
                    debug!("Trigger repeat: {:?} -> {}", trigger, script);
                    action::repeat(script);
                }
            }
        }
    }
}

impl Drop for Mapper {
    fn drop(&mut self) {
        self.release_held();
    }
}

fn execute_script(script: &str) {
    action::run(script);
}

#[cfg(test)]
mod tests {
    fn test_settings() -> crate::WorkerSettings {
        let mut s = crate::WorkerSettings::from_config(&crate::config::Config::default());
        s.debounce_ms = 0;
        s
    }

    use super::*;
    use crate::config::DeviceConfig;

    fn mapper(passthrough: bool, mapped: &[u16]) -> Mapper {
        let mut cfg = DeviceConfig::for_test("dev");
        cfg.passthrough = passthrough;
        for code in mapped {
            cfg.mappings.insert(Key::new(*code), "/bin/true".into());
        }
        Mapper::new(&cfg, &test_settings())
    }

    #[test]
    fn passthrough_relays_only_what_is_not_mapped() {
        let mut m = mapper(true, &[30]);
        // Mapped, so the mapper runs the action rather than relaying the key.
        assert!(!m.relay(Key::new(30), 1));
        // Not mapped, so it has to keep typing.
        assert!(m.relay(Key::new(31), 1));
    }

    #[test]
    fn without_passthrough_nothing_is_relayed() {
        let mut m = mapper(false, &[30]);
        assert!(!m.relay(Key::new(30), 1));
        assert!(!m.relay(Key::new(31), 1));
    }

    #[test]
    fn a_stick_fires_once_per_push_and_re_arms_at_centre() {
        let mut m = Mapper::new(&DeviceConfig::for_test("dev"), &test_settings());

        m.handle_stick(0, 10); // inside the deadzone, nothing to do
        assert_eq!(m.stick_pushed.get(&0).copied(), Some(false));

        m.handle_stick(0, 80); // pushed over
        assert_eq!(m.stick_pushed.get(&0).copied(), Some(true));

        m.handle_stick(0, 95); // held over, must not fire again
        assert_eq!(m.stick_pushed.get(&0).copied(), Some(true));

        m.handle_stick(0, 0); // back to centre, armed again
        assert_eq!(m.stick_pushed.get(&0).copied(), Some(false));

        m.handle_stick(1, -70);
        assert_eq!(m.stick_pushed.get(&1).copied(), Some(true));
        assert_eq!(m.stick_pushed.get(&0).copied(), Some(false));
    }

    #[test]
    fn a_fired_long_press_does_not_repeat_the_short_action() {
        let mut cfg = DeviceConfig::for_test("dev");
        cfg.mappings.insert(Key::new(30), "/bin/true".into());
        cfg.long_press_mappings.insert(Key::new(30), "/bin/true".into());
        let mut s = test_settings();
        s.long_press_ms = 0;
        s.repeat_ms = 1;
        let mut m = Mapper::new(&cfg, &s);

        m.handle_press(Key::new(30));
        m.handle_held(Key::new(30)); // long press fires here, once
        assert_eq!(m.long_press_fired.get(&Key::new(30)).copied(), Some(true));
        let fired_at = m.last_repeat.get(&Key::new(30)).copied();

        std::thread::sleep(Duration::from_millis(5));
        m.handle_held(Key::new(30)); // still held: nothing more may fire
        assert_eq!(m.last_repeat.get(&Key::new(30)).copied(), fired_at);
    }

    #[test]
    fn a_long_press_fires_without_key_repeat() {
        let mut cfg = DeviceConfig::for_test("dev");
        cfg.mappings.insert(Key::new(115), "/bin/true".into());
        cfg.long_press_mappings.insert(Key::new(115), "/bin/true".into());
        let mut s = test_settings();
        s.long_press_ms = 0;
        let mut m = Mapper::new(&cfg, &s);

        m.handle_press(Key::new(115));
        m.tick();
        assert_eq!(m.long_press_fired.get(&Key::new(115)).copied(), Some(true));
    }

    #[test]
    fn a_press_whose_release_never_arrives_does_not_long_press_later() {
        let mut cfg = DeviceConfig::for_test("dev");
        cfg.long_press_mappings.insert(Key::new(115), "/bin/true".into());
        let mut s = test_settings();
        s.long_press_ms = 0;
        let mut m = Mapper::new(&cfg, &s);

        m.handle_press(Key::new(115));
        m.release_held();
        m.tick();
        assert!(m.long_press_fired.is_empty());
    }

    #[test]
    fn a_long_press_mapping_also_claims_the_key() {
        let mut cfg = DeviceConfig::for_test("dev");
        cfg.passthrough = true;
        cfg.long_press_mappings.insert(Key::new(30), "/bin/true".into());
        let mut m = Mapper::new(&cfg, &test_settings());
        assert!(!m.relay(Key::new(30), 1));
    }
}
