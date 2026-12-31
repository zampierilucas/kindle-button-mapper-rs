//! A gamepad as a mouse, for the screens a button mapping cannot reach.
//!
//! Holding the toggle key switches between the device's mappings and pointer
//! mode. There the left stick moves, the D-pad nudges, the right stick scrolls
//! and one key clicks, all through the virtual pointer. Every other key keeps
//! its mapping.

use crate::config::PointerConfig;
use crate::cursor::Cursor;
use crate::vkeyboard;
use crate::wm::WindowManager;
use evdev::Key;
use log::{info, warn};
use std::time::{Duration, Instant};

const REL_X: u16 = 0;
const REL_Y: u16 = 1;
const REL_WHEEL: u16 = 8;
const BTN_LEFT: u16 = 0x110;

const TOGGLE_HOLD: Duration = Duration::from_millis(650);
const TICK: Duration = Duration::from_millis(40);
/// Stay on top this long after an input, for the window a click opens. Later
/// ones, the screensaver among them, cover the arrow until the stick moves.
const LINGER: Duration = Duration::from_secs(2);
const IDLE_POLL_MS: u16 = 250;
/// How often to look whether KOReader has come up in pointer mode.
const WM_CHECK: Duration = Duration::from_millis(250);

/// Percent of stick travel.
const DEADZONE: f64 = 20.0;
const SCROLL_ENGAGE: i32 = 65;
const SCROLL_RELEASE: i32 = 35;
/// Just outside the deadzone, in the same units as the configured speed.
const MIN_SPEED: f64 = 35.0;
const DPAD_STEP: i32 = 24;

#[derive(Debug, PartialEq, Eq)]
pub enum Claim {
    /// The mapper should see it.
    Mapper,
    Pointer,
    /// The toggle key came up before the hold was over, so it was an ordinary
    /// press of that key after all.
    Tap,
}

pub struct PadPointer {
    cfg: PointerConfig,
    cursor: Option<Cursor>,
    active: bool,
    /// Axes still tilted when pointer mode ended. That must not turn a page, so
    /// the mapper gets each one back once it is centred.
    settling: [bool; 4],
    toggle_down: Option<Instant>,
    clicking: bool,
    sticks: [i32; 4],
    scrolled: bool,
    remainder: (f64, f64),
    last_tick: Instant,
    last_follow: Instant,
    last_input: Instant,
    wm: WindowManager,
    last_wm_check: Instant,
}

impl PadPointer {
    pub fn new(cfg: PointerConfig) -> Self {
        // X takes a moment to pick a new device up, so not at the first toggle.
        vkeyboard::pointer_ready();
        let now = Instant::now();
        Self {
            cfg,
            cursor: None,
            active: false,
            settling: [false; 4],
            toggle_down: None,
            clicking: false,
            sticks: [0; 4],
            scrolled: false,
            remainder: (0.0, 0.0),
            last_tick: now,
            last_follow: now,
            last_input: now,
            wm: WindowManager::default(),
            last_wm_check: now,
        }
    }

    pub fn config(&self) -> &PointerConfig {
        &self.cfg
    }

    pub fn poll_ms(&self) -> u16 {
        let lingering = self.active && (self.tilted() || self.last_input.elapsed() < LINGER);
        if lingering || self.toggle_down.is_some() {
            TICK.as_millis() as u16
        } else {
            IDLE_POLL_MS
        }
    }

    pub fn handle_key(&mut self, key: Key, value: i32) -> Claim {
        self.last_input = Instant::now();
        if key == self.cfg.toggle {
            match value {
                1 => self.toggle_down = Some(Instant::now()),
                0 if self.toggle_down.take().is_some() => return Claim::Tap,
                _ => {}
            }
            return Claim::Pointer;
        }
        if key != self.cfg.click || !(self.active || self.clicking) {
            return Claim::Mapper;
        }
        match value {
            // The last check may be a poll ago, and one click is enough.
            1 if self.leave_if_wm_stopped() => return Claim::Mapper,
            1 => {
                self.clicking = true;
                self.click(1);
            }
            0 if self.clicking => {
                self.clicking = false;
                self.click(0);
            }
            // Went down before pointer mode did, so the mapper is waiting for it.
            0 => return Claim::Mapper,
            _ => {}
        }
        Claim::Pointer
    }

    /// Whether pointer mode has the sticks. The mapper should then be told
    /// they are centred, so it re-arms.
    pub fn handle_stick(&mut self, axis: u16, pct: i32) -> bool {
        let index = match axis {
            0 | 1 => usize::from(axis),
            3 | 4 => usize::from(axis) - 1,
            _ => return false,
        };
        self.sticks[index] = pct;
        if !self.active {
            let claimed = self.settling[index];
            self.settling[index] = claimed && deflected(pct);
            return claimed;
        }
        self.last_input = Instant::now();
        if index == 3 {
            if self.scrolled {
                self.scrolled = pct.abs() > SCROLL_RELEASE;
            } else if pct.abs() >= SCROLL_ENGAGE {
                if self.leave_if_wm_stopped() {
                    return true;
                }
                self.scrolled = true;
                // Stick down is positive, wheel down is negative.
                vkeyboard::pointer_motion(REL_WHEEL, -pct.signum());
                vkeyboard::pointer_sync();
            }
        }
        true
    }

    /// Whether pointer mode has the D-pad, as for the sticks.
    pub fn handle_dpad(&mut self, axis: u16, value: i32) -> bool {
        if !self.active {
            return false;
        }
        self.last_input = Instant::now();
        let step = value.signum() * DPAD_STEP;
        if axis == 16 {
            self.move_by(step, 0);
        } else {
            self.move_by(0, step);
        }
        true
    }

    /// Everything that happens by time passing: the toggle hold, movement
    /// while a stick is held still, and the arrow keeping up.
    pub fn tick(&mut self) {
        let now = Instant::now();
        if self.toggle_down.is_some_and(|t| now - t >= TOGGLE_HOLD) {
            self.toggle_down = None;
            if self.active {
                self.leave();
            } else {
                self.enter();
            }
        }
        if !self.active {
            return;
        }
        if now - self.last_wm_check >= WM_CHECK {
            self.last_wm_check = now;
            if self.leave_if_wm_stopped() {
                return;
            }
        }

        let elapsed = now - self.last_tick;
        if elapsed >= TICK {
            self.last_tick = now;
            let (vx, vy) = velocity(self.sticks[0], self.sticks[1], self.cfg.speed);
            if (vx, vy) == (0.0, 0.0) {
                self.remainder = (0.0, 0.0);
            } else {
                // The poll slows down between inputs, do not jump to catch up.
                let secs = elapsed.min(2 * TICK).as_secs_f64();
                let (x, y) = (self.remainder.0 + vx * secs, self.remainder.1 + vy * secs);
                self.remainder = (x.fract(), y.fract());
                self.move_by(x as i32, y as i32);
                self.last_input = now;
            }
        }

        if now - self.last_follow >= TICK && now - self.last_input < LINGER {
            self.last_follow = now;
            if let Some(Err(e)) = self.cursor.as_mut().map(Cursor::follow) {
                warn!("Pointer lost its cursor: {}", e);
                // Before leave(), which would try to hide it on the dead socket.
                self.cursor = None;
                self.leave();
            }
        }
    }

    /// KOReader stops the window manager, and a click then freezes the pointer.
    /// The arrow also has to be gone before KOReader exits, or it comes back
    /// without its black part.
    fn leave_if_wm_stopped(&mut self) -> bool {
        let stopped = self.wm.stopped();
        if stopped {
            info!("The window manager is stopped, KOReader is probably open");
            self.leave();
        }
        stopped
    }

    fn enter(&mut self) {
        if self.wm.stopped() {
            info!("The window manager is stopped, pointer mode stays off");
            return;
        }
        if !vkeyboard::pointer_ready() {
            warn!("No uinput pointer, pointer mode stays off");
            return;
        }
        let shown = match self.cursor.take() {
            Some(cursor) => Ok(cursor),
            None => Cursor::new(),
        }
        .and_then(|mut cursor| cursor.show().map(|()| cursor));
        match shown {
            Ok(cursor) => self.cursor = Some(cursor),
            Err(e) => {
                warn!("Cannot draw a cursor, pointer mode stays off: {}", e);
                return;
            }
        }
        self.active = true;
        self.settling = [false; 4];
        self.scrolled = self.sticks[3].abs() > SCROLL_RELEASE;
        self.last_input = Instant::now();
        info!("Pointer mode on");
    }

    /// Back to the mappings, with nothing left pressed.
    pub fn leave(&mut self) {
        self.toggle_down = None;
        if !self.active {
            return;
        }
        if self.clicking {
            self.clicking = false;
            vkeyboard::pointer_button(BTN_LEFT, 0);
            vkeyboard::pointer_sync();
        }
        if let Some(Err(e)) = self.cursor.as_mut().map(Cursor::hide) {
            warn!("Cannot hide the cursor: {}", e);
            self.cursor = None;
        }
        self.active = false;
        self.settling = self.sticks.map(deflected);
        info!("Pointer mode off");
    }

    fn click(&mut self, value: i32) {
        vkeyboard::pointer_button(BTN_LEFT, value);
        vkeyboard::pointer_sync();
    }

    fn move_by(&mut self, dx: i32, dy: i32) {
        for (axis, delta) in [(REL_X, dx), (REL_Y, dy)] {
            if delta != 0 {
                vkeyboard::pointer_motion(axis, delta);
            }
        }
        vkeyboard::pointer_sync();
    }

    fn tilted(&self) -> bool {
        velocity(self.sticks[0], self.sticks[1], self.cfg.speed) != (0.0, 0.0)
    }
}

impl Drop for PadPointer {
    fn drop(&mut self) {
        self.leave();
    }
}

fn deflected(pct: i32) -> bool {
    f64::from(pct.abs()) > DEADZONE
}

/// Units per second for a stick position in percent. Squared, so small tilts
/// are precise and full tilt still crosses the screen.
fn velocity(x: i32, y: i32, max: f64) -> (f64, f64) {
    let (x, y) = (f64::from(x), f64::from(y));
    let tilt = x.hypot(y);
    if tilt <= DEADZONE {
        return (0.0, 0.0);
    }
    let t = (tilt.min(100.0) - DEADZONE) / (100.0 - DEADZONE);
    let speed = MIN_SPEED + (max - MIN_SPEED) * t * t;
    (x / tilt * speed, y / tilt * speed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pad() -> PadPointer {
        let now = Instant::now();
        PadPointer {
            cfg: PointerConfig { toggle: Key::BTN_START, click: Key::BTN_SOUTH, speed: 900.0 },
            cursor: None,
            active: false,
            settling: [false; 4],
            toggle_down: None,
            clicking: false,
            sticks: [0; 4],
            scrolled: false,
            remainder: (0.0, 0.0),
            last_tick: now,
            last_follow: now,
            last_input: now,
            wm: WindowManager::default(),
            last_wm_check: now,
        }
    }

    #[test]
    fn velocity_is_zero_at_rest_and_capped_on_the_diagonal() {
        assert_eq!(velocity(0, 0, 900.0), (0.0, 0.0));
        assert_eq!(velocity(15, -10, 900.0), (0.0, 0.0));
        let (x, y) = velocity(-100, 0, 900.0);
        assert!((x + 900.0).abs() < 0.01 && y == 0.0);
        let (x, y) = velocity(100, 100, 900.0);
        assert!((x.hypot(y) - 900.0).abs() < 0.01);
    }

    #[test]
    fn outside_pointer_mode_everything_is_the_mappers() {
        let mut p = pad();
        assert_eq!(p.handle_key(Key::BTN_SOUTH, 1), Claim::Mapper);
        assert_eq!(p.handle_key(Key::BTN_SOUTH, 0), Claim::Mapper);
        assert!(!p.handle_stick(0, 100));
        assert!(!p.handle_dpad(16, 1));
    }

    #[test]
    fn a_short_press_of_the_toggle_is_an_ordinary_press() {
        let mut p = pad();
        assert_eq!(p.handle_key(Key::BTN_START, 1), Claim::Pointer);
        assert_eq!(p.handle_key(Key::BTN_START, 0), Claim::Tap);
        // The hold ran out, tick() took it.
        p.handle_key(Key::BTN_START, 1);
        p.toggle_down = None;
        assert_eq!(p.handle_key(Key::BTN_START, 0), Claim::Pointer);
    }

    #[test]
    fn a_key_held_across_the_switch_is_released_where_it_was_pressed() {
        let mut p = pad();
        p.active = true;
        assert_eq!(p.handle_key(Key::BTN_SOUTH, 0), Claim::Mapper);
        assert_eq!(p.handle_key(Key::BTN_EAST, 1), Claim::Mapper);
    }

    #[test]
    fn a_stick_tilted_on_the_way_out_stays_ours_until_centred() {
        let mut p = pad();
        p.active = true;
        assert!(p.handle_stick(0, 100));
        p.leave();
        assert!(p.handle_stick(0, 80));
        assert!(p.handle_stick(0, 0));
        assert!(!p.handle_stick(0, 100));
    }

    #[test]
    fn an_axis_that_never_centres_does_not_hold_the_others_back() {
        let mut p = pad();
        p.active = true;
        p.handle_stick(3, 25);
        p.handle_stick(0, 100);
        p.leave();
        assert!(!p.handle_stick(1, 100));
        assert!(p.handle_stick(0, 0));
        assert!(!p.handle_stick(0, 100));
        assert!(p.handle_stick(3, 25));
    }
}
