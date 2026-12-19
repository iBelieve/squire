//! The screen: the windows put together, the pointer over them, and only
//! what changed sent to the display.

use crate::Win;
use crate::squire::gfx::display;

/// A rectangle, in pixels.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }

    /// Where both are, if anywhere.
    pub fn intersect(self, other: Rect) -> Option<Rect> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = (self.x + self.w).min(other.x + other.w);
        let bottom = (self.y + self.h).min(other.y + other.h);
        (right > x && bottom > y).then_some(Rect {
            x,
            y,
            w: right - x,
            h: bottom - y,
        })
    }

    /// The smallest rectangle covering both.
    pub fn union(self, other: Rect) -> Rect {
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
}

/// Behind the windows.
const DESKTOP: [u8; 3] = [0x2b, 0x3a, 0x4a];

/// The pointer: an arrow, `#` its outline, `.` inside.
const ARROW: [&str; 17] = [
    "#",
    "##",
    "#.#",
    "#..#",
    "#...#",
    "#....#",
    "#.....#",
    "#......#",
    "#.......#",
    "#........#",
    "#.....#####",
    "#..#..#",
    "#.# #..#",
    "##  #..#",
    "#    #..#",
    "     #..#",
    "      ##",
];
const ARROW_WIDTH: i32 = 11;
const ARROW_HEIGHT: i32 = ARROW.len() as i32;

/// The most rectangles to send one by one; past that, one around them all.
const MAX_DAMAGE: usize = 16;

/// The most bytes to send the display at once: a call between components
/// copies its lists value by value, and Wasmtime stops one that copies
/// too much. A rectangle bigger than this goes in bands of rows.
const MAX_DRAW: i32 = 256 * 1024;

pub struct Screen {
    pub width: i32,
    pub height: i32,
    /// Where the pointer is drawn.
    pointer: (i32, i32),
    /// What changed since the display last showed it.
    damage: Vec<Rect>,
}

impl Screen {
    pub fn new(width: i32, height: i32, pointer: (i32, i32)) -> Screen {
        let mut screen = Screen {
            width,
            height,
            pointer,
            damage: Vec::new(),
        };
        screen.damage(Rect {
            x: 0,
            y: 0,
            w: width,
            h: height,
        });
        screen
    }

    pub fn pointer(&self) -> (i32, i32) {
        self.pointer
    }

    fn arrow(at: (i32, i32)) -> Rect {
        Rect {
            x: at.0,
            y: at.1,
            w: ARROW_WIDTH,
            h: ARROW_HEIGHT,
        }
    }

    pub fn move_pointer(&mut self, to: (i32, i32)) {
        self.damage(Screen::arrow(self.pointer));
        self.pointer = to;
        self.damage(Screen::arrow(to));
    }

    /// Show `rect` again at the next flush.
    pub fn damage(&mut self, rect: Rect) {
        let screen = Rect {
            x: 0,
            y: 0,
            w: self.width,
            h: self.height,
        };
        let Some(mut rect) = rect.intersect(screen) else {
            return;
        };
        // Merge it with every rectangle it overlaps.
        while let Some(at) = self.damage.iter().position(|d| d.intersect(rect).is_some()) {
            rect = rect.union(self.damage.swap_remove(at));
        }
        self.damage.push(rect);
        if self.damage.len() > MAX_DAMAGE {
            let all = self.damage.iter().fold(rect, |a, &d| a.union(d));
            self.damage = vec![all];
        }
    }

    /// Send what changed to the display.
    pub fn flush(&mut self, windows: &[Win]) -> Result<(), String> {
        for rect in std::mem::take(&mut self.damage) {
            let rows = (MAX_DRAW / (rect.w * 4)).max(1);
            for y in (rect.y..rect.y + rect.h).step_by(rows as usize) {
                let band = Rect {
                    y,
                    h: rows.min(rect.y + rect.h - y),
                    ..rect
                };
                let pixels = self.compose(band, windows);
                display::draw(
                    band.x as u32,
                    band.y as u32,
                    band.w as u32,
                    band.h as u32,
                    &pixels,
                )
                .map_err(|e| format!("the display: {e}"))?;
            }
        }
        Ok(())
    }

    /// `rect` of the screen, as the display takes it.
    fn compose(&self, rect: Rect, windows: &[Win]) -> Vec<u8> {
        let stride = (rect.w * 4) as usize;
        let mut pixels = Vec::with_capacity(stride * rect.h as usize);
        for _ in 0..rect.w * rect.h {
            pixels.extend(DESKTOP);
            pixels.push(255);
        }
        for win in windows {
            let at = win.rect();
            if win.pixels.len() != (at.w * at.h * 4) as usize {
                continue;
            }
            let Some(part) = at.intersect(rect) else {
                continue;
            };
            let len = (part.w * 4) as usize;
            for y in part.y..part.y + part.h {
                let from = (((y - at.y) * at.w + (part.x - at.x)) * 4) as usize;
                let to = ((y - rect.y) as usize) * stride + ((part.x - rect.x) * 4) as usize;
                pixels[to..to + len].copy_from_slice(&win.pixels[from..from + len]);
            }
        }
        // The pointer, over everything.
        let (px, py) = self.pointer;
        for (row, line) in ARROW.iter().enumerate() {
            for (column, c) in line.bytes().enumerate() {
                let (x, y) = (px + column as i32, py + row as i32);
                let colour = match c {
                    b'#' => [0x10, 0x10, 0x10],
                    b'.' => [0xff, 0xff, 0xff],
                    _ => continue,
                };
                if rect.contains(x, y) {
                    let at = ((y - rect.y) as usize) * stride + ((x - rect.x) * 4) as usize;
                    pixels[at..at + 3].copy_from_slice(&colour);
                }
            }
        }
        pixels
    }
}
