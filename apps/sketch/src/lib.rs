//! Sketch: draw with the pointer (the graphics milestone's demo of a
//! canvas).
//!
//! An app in `squire:ui/app` (`wit/ui.wit`): its window holds a canvas,
//! which it paints itself, and a row of buttons under it. Dragging over
//! the canvas with the left button down draws a line in ink; the buttons
//! pick black, red or blue ink, or clear the page.

wit_bindgen::generate!({
    path: [
        "../../wit/console.wit",
        "../../wit/virtio.wit",
        "../../wit/input.wit",
        "../../wit/gfx.wit",
        "../../wit/ui.wit",
    ],
    world: "squire:ui/app",
    generate_all,
    // `run` is async in WIT; sketch waits only in the compositor's
    // `next-events`, which is not, so `run` is a plain function.
    sync: ["export:run"],
});

use squire::console::console::print;
use squire::ui::windows::{self, Dimensions, Event, Kind, Node};

/// The page's size.
const WIDTH: i32 = 480;
const HEIGHT: i32 = 320;

/// Node ids: the canvas, then the buttons.
const CANVAS: u32 = 1;
const CLEAR: u32 = 5;
const INKS: [(u32, &str, &str, [u8; 3]); 3] = [
    (2, "Black", "black", [0x20, 0x20, 0x20]),
    (3, "Red", "red", [0xd0, 0x30, 0x30]),
    (4, "Blue", "blue", [0x30, 0x50, 0xd0]),
];

const PAPER: [u8; 3] = [0xf5, 0xf0, 0xe6];

/// The brush: a square this many pixels across.
const BRUSH: i32 = 6;

/// The window's tree.
fn tree() -> Vec<Node> {
    let mut nodes = vec![
        Node {
            id: 0,
            parent: None,
            kind: Kind::Column,
        },
        Node {
            id: CANVAS,
            parent: Some(0),
            kind: Kind::Canvas(Dimensions {
                width: WIDTH as u32,
                height: HEIGHT as u32,
            }),
        },
        Node {
            id: 6,
            parent: Some(0),
            kind: Kind::Row,
        },
    ];
    for (id, label, ..) in INKS {
        nodes.push(Node {
            id,
            parent: Some(2),
            kind: Kind::Button(label.into()),
        });
    }
    nodes.push(Node {
        id: CLEAR,
        parent: Some(2),
        kind: Kind::Button("Clear".into()),
    });
    nodes
}

/// The page.
struct Sketch {
    /// 4 bytes a pixel, as the canvas takes them.
    page: Vec<u8>,
    ink: [u8; 3],
    /// Where the stroke in progress is, and how many points it has.
    stroke: Option<((i32, i32), usize)>,
    /// Whether the page changed since it was last painted.
    changed: bool,
}

impl Sketch {
    fn new() -> Sketch {
        let mut sketch = Sketch {
            page: vec![0; (WIDTH * HEIGHT * 4) as usize],
            ink: INKS[0].3,
            stroke: None,
            changed: false,
        };
        sketch.clear();
        sketch
    }

    /// Ink a brush's square at `(x, y)`.
    fn stamp(&mut self, (x, y): (i32, i32)) {
        for py in (y - BRUSH / 2).max(0)..(y + BRUSH / 2).min(HEIGHT) {
            for px in (x - BRUSH / 2).max(0)..(x + BRUSH / 2).min(WIDTH) {
                let at = ((py * WIDTH + px) * 4) as usize;
                self.page[at..at + 3].copy_from_slice(&self.ink);
            }
        }
        self.changed = true;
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
        self.changed = true;
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Pointer(p) if p.id == CANVAS => {
                let at = (p.x, p.y);
                match (self.stroke, p.buttons & 1 != 0) {
                    (None, true) => {
                        self.stroke = Some((at, 1));
                        self.stamp(at);
                    }
                    (Some((last, points)), true) => {
                        if last != at {
                            self.line(last, at);
                            self.stroke = Some((at, points + 1));
                        }
                    }
                    (Some((last, points)), false) => {
                        let points = if last != at {
                            self.line(last, at);
                            points + 1
                        } else {
                            points
                        };
                        self.stroke = None;
                        print(&format!("stroke of {points} points, to ({}, {})", at.0, at.1));
                    }
                    (None, false) => {}
                }
            }
            Event::Clicked(CLEAR) => {
                self.clear();
                print("cleared the page");
            }
            Event::Clicked(id) => {
                if let Some(&(_, _, name, ink)) = INKS.iter().find(|ink| ink.0 == id) {
                    self.ink = ink;
                    print(&format!("ink {name}"));
                }
            }
            _ => {}
        }
    }
}

struct App;

impl Guest for App {
    fn run(_args: Vec<String>) -> Result<(), String> {
        let window = windows::open("Sketch")?;
        window.show(&tree())?;
        let mut sketch = Sketch::new();
        window.paint(CANVAS, &sketch.page)?;
        print(&format!("ready: a {WIDTH}x{HEIGHT} page"));
        loop {
            for event in window.next_events(1_000_000_000)? {
                sketch.handle(event);
            }
            if sketch.changed {
                sketch.changed = false;
                window.paint(CANVAS, &sketch.page)?;
            }
        }
    }
}

export!(App);
