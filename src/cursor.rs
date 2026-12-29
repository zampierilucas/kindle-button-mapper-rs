//! The arrow a gamepad pointer is drawn with.
//!
//! X moves a pointer on the Kindle but never shows one. Two nested windows do:
//! a white one shaped like the arrow's rim, and a black one inside it shaped
//! like the arrow. Both are plain window backgrounds, so the server repaints
//! them by itself and nothing here has to answer Expose. Pure black and white
//! keeps the panel out of its slow grey refresh.

use crate::xkey::{read_u16, X};
use std::io;

const WIDTH: i32 = 52;
const HEIGHT: i32 = 74;
const RIM: f64 = 4.0;
/// Outline of the black part. The first point is the tip, where a click lands.
const ARROW: [(f64, f64); 7] = [
    (5.0, 5.0),
    (5.0, 57.0),
    (17.0, 46.0),
    (25.5, 66.0),
    (34.5, 62.0),
    (26.0, 42.5),
    (42.5, 42.5),
];

const CREATE_WINDOW: u8 = 1;
const MAP_WINDOW: u8 = 8;
const UNMAP_WINDOW: u8 = 10;
const CONFIGURE_WINDOW: u8 = 12;
const QUERY_POINTER: u8 = 38;
const QUERY_EXTENSION: u8 = 98;
const SHAPE_RECTANGLES: u8 = 1;
const SHAPE_BOUNDING: u8 = 0;
const SHAPE_INPUT: u8 = 2;
const CW_BACK_PIXEL: u32 = 0x2;
const CW_OVERRIDE_REDIRECT: u32 = 0x200;
const CONFIG_X_Y_STACK: u16 = 0x43;
const ABOVE: u32 = 0;

/// Dropping it closes the connection, which takes the windows along.
pub struct Cursor {
    x: X,
    window: u32,
}

impl Cursor {
    pub fn new() -> io::Result<Self> {
        let mut x = X::connect()?;
        let shape = shape_opcode(&mut x)?;
        let window = x.id(0);
        let body = x.id(1);
        let (root, white, black) = (x.root, x.white, x.black);
        create_window(&mut x, window, root, white)?;
        create_window(&mut x, body, window, black)?;
        for (id, rim) in [(window, RIM), (body, 0.0)] {
            shape_window(&mut x, shape, id, SHAPE_BOUNDING, &arrow_rows(rim))?;
            // No input shape: clicks go through to whatever is underneath.
            shape_window(&mut x, shape, id, SHAPE_INPUT, &[])?;
        }
        x.request(&window_request(MAP_WINDOW, body))?;
        let mut cursor = Self { x, window };
        // Also the round trip that surfaces an error from anything above.
        cursor.follow()?;
        Ok(cursor)
    }

    pub fn show(&mut self) -> io::Result<()> {
        self.follow()?;
        self.x.request(&window_request(MAP_WINDOW, self.window))
    }

    pub fn hide(&mut self) -> io::Result<()> {
        self.x.request(&window_request(UNMAP_WINDOW, self.window))
    }

    /// Put the arrow where X has the pointer, which its acceleration makes
    /// impossible to track by summing motion, and above any window opened
    /// since the last call.
    pub fn follow(&mut self) -> io::Result<()> {
        self.x.request(&window_request(QUERY_POINTER, self.x.root))?;
        let (head, _) = self.x.reply()?;
        let mut req = vec![CONFIGURE_WINDOW, 0, 6, 0];
        req.extend(self.window.to_le_bytes());
        req.extend(CONFIG_X_Y_STACK.to_le_bytes());
        req.extend([0; 2]);
        for (at, tip) in [(16, ARROW[0].0), (18, ARROW[0].1)] {
            let position = i32::from(read_u16(&head, at)? as i16) - tip as i32;
            req.extend(position.to_le_bytes());
        }
        req.extend(ABOVE.to_le_bytes());
        self.x.request(&req)
    }
}

fn window_request(opcode: u8, window: u32) -> [u8; 8] {
    let mut req = [opcode, 0, 2, 0, 0, 0, 0, 0];
    req[4..].copy_from_slice(&window.to_le_bytes());
    req
}

fn create_window(x: &mut X, id: u32, parent: u32, background: u32) -> io::Result<()> {
    // Depth, class and visual are left at zero, copy from parent.
    let mut req = vec![CREATE_WINDOW, 0, 10, 0];
    req.extend(id.to_le_bytes());
    req.extend(parent.to_le_bytes());
    for v in [0, 0, WIDTH as u16, HEIGHT as u16, 0, 0] {
        req.extend(v.to_le_bytes());
    }
    for v in [0, CW_BACK_PIXEL | CW_OVERRIDE_REDIRECT, background, 1] {
        req.extend(v.to_le_bytes());
    }
    x.request(&req)
}

fn shape_opcode(x: &mut X) -> io::Result<u8> {
    let mut req = vec![QUERY_EXTENSION, 0, 4, 0, 5, 0, 0, 0];
    req.extend(b"SHAPE\0\0\0");
    x.request(&req)?;
    let (head, _) = x.reply()?;
    match head[8] {
        0 => Err(io::Error::other("X has no SHAPE extension")),
        _ => Ok(head[9]),
    }
}

fn shape_window(x: &mut X, shape: u8, window: u32, kind: u8, rows: &[[u16; 4]]) -> io::Result<()> {
    let mut req = vec![shape, SHAPE_RECTANGLES];
    req.extend((4 + 2 * rows.len() as u16).to_le_bytes());
    req.extend([0, kind, 0, 0]);
    req.extend(window.to_le_bytes());
    req.extend([0; 4]);
    for v in rows.iter().flatten() {
        req.extend(v.to_le_bytes());
    }
    x.request(&req)
}

/// The arrow grown by `rim` pixels, as x, y, width, height of one-pixel rows.
fn arrow_rows(rim: f64) -> Vec<[u16; 4]> {
    let mut rows = Vec::new();
    for y in 0..HEIGHT {
        let mut start = None;
        for x in 0..=WIDTH {
            let inside = x < WIDTH && covers(f64::from(x) + 0.5, f64::from(y) + 0.5, rim);
            match (inside, start) {
                (true, None) => start = Some(x),
                (false, Some(from)) => {
                    rows.push([from as u16, y as u16, (x - from) as u16, 1]);
                    start = None;
                }
                _ => {}
            }
        }
    }
    rows
}

fn covers(x: f64, y: f64, rim: f64) -> bool {
    let mut inside = false;
    let mut nearest = f64::MAX;
    for (i, &(x1, y1)) in ARROW.iter().enumerate() {
        let (x2, y2) = ARROW[(i + 1) % ARROW.len()];
        if (y1 > y) != (y2 > y) && x < (x2 - x1) * (y - y1) / (y2 - y1) + x1 {
            inside = !inside;
        }
        let (dx, dy) = (x2 - x1, y2 - y1);
        let t = (((x - x1) * dx + (y - y1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        nearest = nearest.min((x - x1 - t * dx).hypot(y - y1 - t * dy));
    }
    inside || nearest < rim
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arrow_and_its_rim_fit_the_window() {
        let rim = arrow_rows(RIM);
        assert!(rim.iter().all(|&[x, y, w, _]| x > 0
            && y > 0
            && i32::from(x + w) < WIDTH
            && i32::from(y) < HEIGHT - 1));

        let body = arrow_rows(0.0);
        let tip = body[0];
        assert_eq!((tip[0], tip[2]), (ARROW[0].0 as u16, 1));
        assert!(body.iter().all(|b| rim
            .iter()
            .any(|r| r[1] == b[1] && r[0] < b[0] && r[0] + r[2] > b[0] + b[2])));
    }
}
