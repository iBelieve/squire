//! Sketch: draw with the pointer (the graphics milestone's demo).
//!
//! A console app in `squire:gfx/graphical-app` (`wit/gfx.wit`): besides
//! the console it has a screen (`squire:gfx/display`, from the GPU's
//! driver) and two input devices (`squire:input/keyboard` and
//! `squire:input/pointer`, from input drivers). It keeps its own copy of
//! the screen, paper coloured; dragging with the left button down draws a
//! line in ink, keys 1, 2 and 3 pick black, red or blue ink, and C clears
//! the page. Only the rectangles that changed go to the display.
//!
//! It stands in for the compositor until there is one: it draws on the
//! whole screen, and reads the devices directly.

wit_bindgen::generate!({
    path: [
        "../../wit/console.wit",
        "../../wit/virtio.wit",
        "../../wit/input.wit",
        "../../wit/gfx.wit",
    ],
    world: "squire:gfx/graphical-app",
    generate_all,
    // `run` is async in WIT; sketch waits only through functions that are
    // not async (the input drivers), so `run` is a plain function.
    sync: ["export:run"],
});

use squire::console::console::print;
use squire::gfx::display;
use squire::input::{keyboard, pointer};

/// How long to wait for the pointer before looking at the keyboard.
const POLL_NS: u64 = 20_000_000;

/// Event types and codes (Linux's input-event-codes.h).
const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const BTN_LEFT: u16 = 0x110;
const KEY_1: u16 = 2;
const KEY_2: u16 = 3;
const KEY_3: u16 = 4;
const KEY_C: u16 = 46;

const PAPER: [u8; 3] = [0xf5, 0xf0, 0xe6];
const INKS: [(&str, [u8; 3]); 3] = [
    ("black", [0x20, 0x20, 0x20]),
    ("red", [0xd0, 0x30, 0x30]),
    ("blue", [0x30, 0x50, 0xd0]),
];

/// The brush: a square this many pixels across.
const BRUSH: i32 = 6;

/// The pointer: a cross this many pixels across.
const CURSOR: i32 = 11;

/// A rectangle of the screen: x, y, width, height.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    /// The smallest rectangle covering both.
    fn union(self, other: Rect) -> Rect {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = (self.x + self.w).max(other.x + other.w);
        let bottom = (self.y + self.h).max(other.y + other.h);
        Rect {
            x,
            y,
            w: right - x,
            h: bottom - y,
        }
    }

    /// The part of it on a `width` by `height` screen, if any.
    fn clip(self, width: i32, height: i32) -> Option<Rect> {
        let x = self.x.max(0);
        let y = self.y.max(0);
        let right = (self.x + self.w).min(width);
        let bottom = (self.y + self.h).min(height);
        (right > x && bottom > y).then_some(Rect {
            x,
            y,
            w: right - x,
            h: bottom - y,
        })
    }
}

/// The page and the pointer.
struct Sketch {
    width: i32,
    height: i32,
    /// The page, 4 bytes a pixel, as the display takes them.
    page: Vec<u8>,
    ink: [u8; 3],
    /// Where the pointer is, and where it was when last drawn.
    at: (i32, i32),
    shown_at: (i32, i32),
    /// Absolute axes' ranges (a tablet), or none (a mouse).
    ranges: [Option<(i32, i32)>; 2],
    /// Where the stroke in progress is, and how many points it has.
    stroke: Option<((i32, i32), usize)>,
    /// What changed on the page since it was last shown.
    dirty: Option<Rect>,
}

impl Sketch {
    fn new(width: i32, height: i32, ranges: [Option<(i32, i32)>; 2]) -> Sketch {
        let mut page = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..width * height {
            page.extend(PAPER);
            page.push(0);
        }
        let at = (width / 2, height / 2);
        Sketch {
            width,
            height,
            page,
            ink: INKS[0].1,
            at,
            shown_at: at,
            ranges,
            stroke: None,
            dirty: None,
        }
    }

    /// Show `rect` of the page, with the pointer over it where they meet.
    fn show(&self, rect: Rect) -> Result<(), String> {
        let Some(r) = rect.clip(self.width, self.height) else {
            return Ok(());
        };
        let mut pixels = Vec::with_capacity((r.w * r.h * 4) as usize);
        for y in r.y..r.y + r.h {
            let start = ((y * self.width + r.x) * 4) as usize;
            pixels.extend_from_slice(&self.page[start..start + (r.w * 4) as usize]);
        }
        // The pointer: a dark cross with a light edge.
        let (cx, cy) = self.at;
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                let (dx, dy) = (x - cx, y - cy);
                let half = CURSOR / 2;
                if dx.abs() > half || dy.abs() > half {
                    continue;
                }
                let colour = if dx == 0 || dy == 0 {
                    Some([0x10, 0x10, 0x10])
                } else if dx.abs() == 1 || dy.abs() == 1 {
                    Some([0xff, 0xff, 0xff])
                } else {
                    None
                };
                if let Some(colour) = colour {
                    let at = (((y - r.y) * r.w + (x - r.x)) * 4) as usize;
                    pixels[at..at + 3].copy_from_slice(&colour);
                }
            }
        }
        display::draw(r.x as u32, r.y as u32, r.w as u32, r.h as u32, &pixels)
    }

    /// Where the pointer is on the page, from an absolute axis value.
    fn scale(&self, axis: usize, value: i32) -> i32 {
        let size = if axis == 0 { self.width } else { self.height };
        match self.ranges[axis] {
            Some((min, max)) if max > min => {
                ((i64::from(value - min) * i64::from(size - 1)) / i64::from(max - min)) as i32
            }
            _ => value,
        }
        .clamp(0, size - 1)
    }

    /// Ink a brush's square at `(x, y)` on the page.
    fn stamp(&mut self, (x, y): (i32, i32)) {
        let rect = Rect {
            x: x - BRUSH / 2,
            y: y - BRUSH / 2,
            w: BRUSH,
            h: BRUSH,
        };
        let Some(r) = rect.clip(self.width, self.height) else {
            return;
        };
        for py in r.y..r.y + r.h {
            for px in r.x..r.x + r.w {
                let at = ((py * self.width + px) * 4) as usize;
                self.page[at..at + 3].copy_from_slice(&self.ink);
            }
        }
        self.dirty = Some(self.dirty.map_or(r, |d| d.union(r)));
    }

    /// Ink a line from `from` to `to` (Bresenham's).
    fn line(&mut self, from: (i32, i32), to: (i32, i32)) {
        let (mut x, mut y) = from;
        let (dx, dy) = ((to.0 - x).abs(), -(to.1 - y).abs());
        let (sx, sy) = ((to.0 - x).signum(), (to.1 - y).signum());
        let mut err = dx + dy;
        loop {
            self.stamp((x, y));
            if (x, y) == to {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
    }

    /// Paper over the whole page.
    fn clear(&mut self) {
        for pixel in self.page.as_chunks_mut::<4>().0 {
            pixel[..3].copy_from_slice(&PAPER);
        }
        self.dirty = Some(Rect {
            x: 0,
            y: 0,
            w: self.width,
            h: self.height,
        });
    }

    /// The rectangle the pointer covers at `at`.
    fn cursor(at: (i32, i32)) -> Rect {
        Rect {
            x: at.0 - CURSOR / 2,
            y: at.1 - CURSOR / 2,
            w: CURSOR,
            h: CURSOR,
        }
    }

    /// Show what changed: the page's changes, where the pointer was, and
    /// where it is.
    fn refresh(&mut self) -> Result<(), String> {
        let mut rects: Vec<Rect> = self.dirty.take().into_iter().collect();
        if self.at != self.shown_at {
            rects.push(Sketch::cursor(self.shown_at));
        }
        rects.push(Sketch::cursor(self.at));
        for rect in rects {
            self.show(rect)?;
        }
        self.shown_at = self.at;
        Ok(())
    }

    /// Handle one event; a group's end shows what it changed.
    fn handle(&mut self, kind: u16, code: u16, value: i32) -> Result<(), String> {
        match (kind, code) {
            (EV_ABS, 0 | 1) => {
                let axis = usize::from(code);
                let scaled = self.scale(axis, value);
                if axis == 0 {
                    self.at.0 = scaled
                } else {
                    self.at.1 = scaled
                }
            }
            (EV_REL, 0) => self.at.0 = (self.at.0 + value).clamp(0, self.width - 1),
            (EV_REL, 1) => self.at.1 = (self.at.1 + value).clamp(0, self.height - 1),
            (EV_KEY, BTN_LEFT) if value == 1 => {
                self.stroke = Some((self.at, 1));
                self.stamp(self.at);
            }
            (EV_KEY, BTN_LEFT) if value == 0 => {
                if let Some((_, points)) = self.stroke.take() {
                    print(&format!(
                        "stroke of {points} points, to ({}, {})",
                        self.at.0, self.at.1
                    ));
                }
            }
            (EV_KEY, KEY_1 | KEY_2 | KEY_3) if value == 1 => {
                let (name, ink) = INKS[usize::from(code - KEY_1)];
                self.ink = ink;
                print(&format!("ink {name}"));
            }
            (EV_KEY, KEY_C) if value == 1 => {
                self.clear();
                print("cleared the page");
            }
            (EV_SYN, 0) => {
                if let Some((last, points)) = self.stroke
                    && last != self.at
                {
                    self.line(last, self.at);
                    self.stroke = Some((self.at, points + 1));
                }
                self.refresh()?;
            }
            _ => {}
        }
        Ok(())
    }
}

struct App;

impl Guest for App {
    fn run(_args: Vec<String>) -> Result<(), String> {
        let size = display::size()?;
        let (width, height) = (size.width as i32, size.height as i32);
        let ranges = [pointer::axis_range(0)?, pointer::axis_range(1)?];
        // Start the keyboard too before saying it is ready: a device drops
        // what comes before its driver gives it buffers.
        keyboard::read(0)?;
        let mut sketch = Sketch::new(width, height, ranges);
        // The whole page, in bands of 64 rows.
        for y in (0..height).step_by(64) {
            sketch.show(Rect {
                x: 0,
                y,
                w: width,
                h: 64.min(height - y),
            })?;
        }
        let pointer_kind = match ranges[0] {
            Some((min, max)) => format!("a tablet, {min} to {max}"),
            None => "a mouse".into(),
        };
        print(&format!("ready: {width}x{height}, with {pointer_kind}"));
        loop {
            for e in pointer::read(POLL_NS)? {
                sketch.handle(e.kind, e.code, e.value)?;
            }
            for e in keyboard::read(0)? {
                sketch.handle(e.kind, e.code, e.value)?;
            }
        }
    }
}

export!(App);
