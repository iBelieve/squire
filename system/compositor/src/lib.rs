//! The compositor: every app's windows on one screen (the graphics
//! milestone).
//!
//! It serves `squire:ui/windows` (`wit/ui.wit`). Apps describe what a
//! window holds as a tree of nodes: columns and rows of text, buttons,
//! text fields and canvases. The compositor lays the tree out
//! ([`layout`]), draws it with vello_cpu and parley ([`draw`]), and puts
//! the windows together on the screen, with a pointer over them
//! ([`screen`]), which it shows through `squire:gfx/display`. It reads the
//! keyboard and the pointer itself, so an app learns only what the person
//! did in its own windows: buttons clicked, text typed into its fields,
//! the pointer over its canvases. Text fields are edited here, not in the
//! app.
//!
//! It has no loop of its own: everything happens in calls from apps. The
//! kernel runs one call at a time, so while an app waits in
//! `next-events`, the compositor reads the devices for every window, and
//! returns after a short slice so that the next app's call can run.

mod draw;
mod keys;
mod layout;
mod screen;

wit_bindgen::generate!({
    path: [
        "../../wit/console.wit",
        "../../wit/virtio.wit",
        "../../wit/input.wit",
        "../../wit/gfx.wit",
        "../../wit/ui.wit",
    ],
    world: "squire:ui/compositor",
    generate_all,
});

use std::cell::RefCell;
use std::collections::VecDeque;

use exports::squire::ui::windows::{self, Event, Guest, GuestWindow, Node};
use screen::{Rect, Screen};
use squire::console::console::print;
use squire::gfx::display;
use squire::input::{keyboard, pointer};

/// The longest an app's `next-events` waits: other apps' calls wait
/// behind it.
const SLICE_NS: u64 = 50_000_000;

/// The most windows on the screen at once.
const MAX_WINDOWS: usize = 16;

/// The most events a window keeps for its app; past that, the oldest go.
const MAX_EVENTS: usize = 256;

/// The longest title, in bytes.
const MAX_TITLE: usize = 200;

/// Event types and codes (Linux's input-event-codes.h).
const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;

/// A window on the screen.
pub struct Win {
    /// The compositor's name for it, which its resource carries.
    id: u32,
    title: String,
    /// Where its top left corner is on the screen.
    x: i32,
    y: i32,
    /// The tree it shows, laid out.
    tree: layout::Tree,
    /// What the person did, for its app.
    events: VecDeque<Event>,
    /// The text field the keyboard types into, by place in the tree.
    focus: Option<usize>,
    /// The button or canvas the left button went down on, by place.
    pressed: Option<usize>,
    /// The window, drawn: `tree.width` by `tree.height`, 4 bytes a pixel.
    pixels: Vec<u8>,
}

impl Win {
    fn rect(&self) -> Rect {
        Rect {
            x: self.x,
            y: self.y,
            w: self.tree.width,
            h: self.tree.height,
        }
    }

    /// Queue an event for the app. A pointer event replaces the one before
    /// it if the two before it were the same canvas with the same buttons:
    /// the app needs only where the pointer got to, but the first event
    /// with those buttons says where they went down or up.
    fn send(&mut self, event: Event) {
        let same = |e: &Event| match (e, &event) {
            (Event::Pointer(a), Event::Pointer(b)) => a.id == b.id && a.buttons == b.buttons,
            _ => false,
        };
        let n = self.events.len();
        if n >= 2 && same(&self.events[n - 1]) && same(&self.events[n - 2]) {
            self.events[n - 1] = event;
            return;
        }
        if self.events.len() == MAX_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }

    /// Draw it again, and have the screen show it.
    fn redraw(&mut self, fonts: &mut draw::Fonts, screen: &mut Screen, focused: bool) {
        // Only the window with the keyboard shows which field it types into.
        let focus = self.focus.filter(|_| focused);
        self.pixels = fonts.window(&self.title, &self.tree, focused, focus, self.pressed);
        screen.damage(self.rect());
    }
}

/// Everything the compositor keeps.
struct State {
    screen: Screen,
    fonts: draw::Fonts,
    /// From the bottom to the top: the last has the keyboard.
    windows: Vec<Win>,
    next_id: u32,
    /// The tablet's axis ranges (none for a mouse).
    ranges: [Option<(i32, i32)>; 2],
    /// The pointer as the devices last said, before the group's end.
    at: (i32, i32),
    buttons: u32,
    /// What the pointer's buttons were at the last group's end.
    shown_buttons: u32,
    /// A window being dragged by its title bar: which, and where the
    /// pointer is from its corner.
    dragging: Option<(u32, i32, i32)>,
    keys: keys::Keys,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Run `f` on the state, setting it up the first time.
fn with_state<T>(f: impl FnOnce(&mut State) -> Result<T, String>) -> Result<T, String> {
    STATE.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(State::new()?);
        }
        let state = slot.as_mut().expect("set up above");
        let result = f(state);
        state.screen.flush(&state.windows)?;
        result
    })
}

impl State {
    fn new() -> Result<State, String> {
        let size = display::size().map_err(|e| format!("the display: {e}"))?;
        let ranges = [
            pointer::axis_range(0).map_err(|e| format!("the pointer: {e}"))?,
            pointer::axis_range(1).map_err(|e| format!("the pointer: {e}"))?,
        ];
        // Start the devices now: they drop what comes before their drivers
        // give them buffers.
        keyboard::read(0).map_err(|e| format!("the keyboard: {e}"))?;
        let (width, height) = (size.width as i32, size.height as i32);
        let at = (width / 2, height / 2);
        let screen = Screen::new(width, height, at);
        print(&format!("showing windows on a {width}x{height} screen"));
        Ok(State {
            screen,
            fonts: draw::Fonts::new(),
            windows: Vec::new(),
            next_id: 1,
            ranges,
            at,
            buttons: 0,
            shown_buttons: 0,
            dragging: None,
            keys: keys::Keys::default(),
        })
    }

    fn index(&self, id: u32) -> Result<usize, String> {
        self.windows
            .iter()
            .position(|w| w.id == id)
            .ok_or_else(|| "the window is closed".to_string())
    }

    /// Where a new window goes: the first quarter of the screen no window
    /// has its corner in, from the top left, or else a step down and
    /// right from the top window.
    fn place(&self) -> (i32, i32) {
        let (w, h) = (self.screen.width, self.screen.height);
        let corners = [
            (24, 24),
            (w / 2 + 24, 24),
            (24, h / 2 + 24),
            (w / 2 + 24, h / 2 + 24),
        ];
        corners
            .into_iter()
            .find(|&(x, y)| !self.windows.iter().any(|win| (win.x, win.y) == (x, y)))
            .unwrap_or_else(|| {
                let top = self.windows.last().map_or((24, 24), |w| (w.x, w.y));
                ((top.0 + 32) % (w / 2), (top.1 + 32) % (h / 2))
            })
    }

    /// Redraw the window at `index`.
    fn redraw(&mut self, index: usize) {
        let focused = index + 1 == self.windows.len();
        let win = &mut self.windows[index];
        win.redraw(&mut self.fonts, &mut self.screen, focused);
    }

    /// Put the window at `index` on top, with the keyboard.
    fn raise(&mut self, index: usize) -> usize {
        let top = self.windows.len() - 1;
        if index != top {
            let win = self.windows.remove(index);
            self.windows.push(win);
            self.redraw(top - 1);
            self.redraw(top);
        }
        top
    }

    /// Read the pointer for up to `timeout_ns`, then the keyboard, and
    /// act on what came.
    fn pump(&mut self, timeout_ns: u64) -> Result<(), String> {
        for e in pointer::read(timeout_ns).map_err(|e| format!("the pointer: {e}"))? {
            self.pointer_event(e.kind, e.code, e.value);
        }
        for e in keyboard::read(0).map_err(|e| format!("the keyboard: {e}"))? {
            if e.kind == EV_KEY {
                self.key(e.code, e.value);
            }
        }
        Ok(())
    }

    /// Where the pointer is on the screen, from an absolute axis value.
    fn scale(&self, axis: usize, value: i32) -> i32 {
        let size = if axis == 0 {
            self.screen.width
        } else {
            self.screen.height
        };
        match self.ranges[axis] {
            Some((min, max)) if max > min => {
                ((i64::from(value - min) * i64::from(size - 1)) / i64::from(max - min)) as i32
            }
            _ => value,
        }
        .clamp(0, size - 1)
    }

    fn pointer_event(&mut self, kind: u16, code: u16, value: i32) {
        let (width, height) = (self.screen.width, self.screen.height);
        match (kind, code) {
            (EV_ABS, 0) => self.at.0 = self.scale(0, value),
            (EV_ABS, 1) => self.at.1 = self.scale(1, value),
            (EV_REL, 0) => self.at.0 = (self.at.0 + value).clamp(0, width - 1),
            (EV_REL, 1) => self.at.1 = (self.at.1 + value).clamp(0, height - 1),
            (EV_KEY, BTN_LEFT | BTN_RIGHT | BTN_MIDDLE) => {
                let bit = match code {
                    BTN_LEFT => 1,
                    BTN_RIGHT => 2,
                    _ => 4,
                };
                if value == 0 {
                    self.buttons &= !bit;
                } else {
                    self.buttons |= bit;
                }
            }
            (EV_SYN, 0) => self.group_end(),
            _ => {}
        }
    }

    /// The end of a group of pointer events: move, then press or let go.
    fn group_end(&mut self) {
        let moved = self.at != self.screen.pointer();
        if moved {
            self.screen.move_pointer(self.at);
            self.moved();
        }
        let (was, now) = (self.shown_buttons, self.buttons);
        self.shown_buttons = now;
        if was & 1 == 0 && now & 1 != 0 {
            self.left_down();
        } else if was & 1 != 0 && now & 1 == 0 {
            self.left_up();
        } else if was != now {
            self.canvas_pointer();
        }
    }

    /// The topmost window under the pointer, by index.
    fn window_at(&self) -> Option<usize> {
        let (x, y) = self.at;
        self.windows.iter().rposition(|w| w.rect().contains(x, y))
    }

    fn moved(&mut self) {
        if let Some((id, dx, dy)) = self.dragging {
            let Ok(index) = self.index(id) else {
                self.dragging = None;
                return;
            };
            let win = &mut self.windows[index];
            let old = win.rect();
            win.x = self.at.0 - dx;
            win.y = self.at.1 - dy;
            self.screen.damage(old);
            self.screen.damage(win.rect());
            return;
        }
        self.canvas_pointer();
    }

    /// Tell a canvas about the pointer: the one a button is held on, or
    /// else the one under the pointer.
    fn canvas_pointer(&mut self) {
        let target = self
            .windows
            .iter()
            .rposition(|w| w.pressed.is_some_and(|p| w.tree.nodes[p].is_canvas()))
            .map(|index| (index, self.windows[index].pressed.expect("pressed above")))
            .or_else(|| {
                let index = self.window_at()?;
                let win = &self.windows[index];
                let node = win.tree.node_at(self.at.0 - win.x, self.at.1 - win.y)?;
                win.tree.nodes[node].is_canvas().then_some((index, node))
            });
        let Some((index, node)) = target else {
            return;
        };
        let (at, buttons) = (self.at, self.buttons);
        let win = &mut self.windows[index];
        let rect = win.tree.nodes[node].rect;
        win.send(Event::Pointer(windows::Pointer {
            id: win.tree.nodes[node].id,
            x: at.0 - win.x - rect.x,
            y: at.1 - win.y - rect.y,
            buttons,
        }));
    }

    fn left_down(&mut self) {
        let Some(index) = self.window_at() else {
            return;
        };
        let index = self.raise(index);
        let win = &mut self.windows[index];
        let (x, y) = (self.at.0 - win.x, self.at.1 - win.y);
        if y < layout::TITLE_HEIGHT {
            self.dragging = Some((win.id, x, y));
            return;
        }
        let Some(node) = win.tree.node_at(x, y) else {
            return;
        };
        match win.tree.nodes[node].kind {
            layout::Kind::Button(_) => {
                win.pressed = Some(node);
                self.redraw(index);
            }
            layout::Kind::TextField { .. } if win.focus != Some(node) => {
                win.focus = Some(node);
                self.redraw(index);
            }
            layout::Kind::Canvas { .. } => {
                win.pressed = Some(node);
                self.canvas_pointer();
            }
            _ => {}
        }
    }

    fn left_up(&mut self) {
        self.dragging = None;
        let Some(index) = self.windows.iter().rposition(|w| w.pressed.is_some()) else {
            return;
        };
        let at = self.at;
        let win = &mut self.windows[index];
        let node = win.pressed.expect("pressed above");
        if win.tree.nodes[node].is_canvas() {
            self.canvas_pointer();
            self.windows[index].pressed = None;
            return;
        }
        win.pressed = None;
        let over =
            win.rect().contains(at.0, at.1) && win.tree.node_at(at.0 - win.x, at.1 - win.y) == Some(node);
        if over {
            let id = win.tree.nodes[node].id;
            win.send(Event::Clicked(id));
        }
        self.redraw(index);
    }

    /// A key went down (1), repeated (2) or up (0).
    fn key(&mut self, code: u16, value: i32) {
        let Some(action) = self.keys.key(code, value) else {
            return;
        };
        let Some(index) = self.windows.len().checked_sub(1) else {
            return;
        };
        let win = &mut self.windows[index];
        match action {
            keys::Action::Tab => {
                let fields: Vec<usize> = (0..win.tree.nodes.len())
                    .filter(|&i| matches!(win.tree.nodes[i].kind, layout::Kind::TextField { .. }))
                    .collect();
                if fields.is_empty() {
                    return;
                }
                let next = match win.focus.and_then(|f| fields.iter().position(|&i| i == f)) {
                    Some(at) => fields[(at + 1) % fields.len()],
                    None => fields[0],
                };
                win.focus = Some(next);
            }
            keys::Action::Backspace | keys::Action::Char(_) => {
                let Some(field) = win.focus else {
                    return;
                };
                let id = win.tree.nodes[field].id;
                let layout::Kind::TextField { text, sent, .. } = &mut win.tree.nodes[field].kind else {
                    return;
                };
                match action {
                    keys::Action::Char(c) if text.len() + c.len_utf8() <= layout::MAX_TEXT => text.push(c),
                    keys::Action::Backspace if text.pop().is_some() => {}
                    _ => return,
                }
                if sent.len() == layout::MAX_SENT {
                    sent.remove(0);
                }
                sent.push(text.clone());
                let changed = windows::Changed {
                    id,
                    text: text.clone(),
                };
                win.send(Event::Changed(changed));
            }
        }
        self.redraw(index);
    }
}

/// A window's resource: its id in the compositor's list.
pub struct Window {
    id: u32,
}

impl GuestWindow for Window {
    fn show(&self, nodes: Vec<Node>) -> Result<(), String> {
        with_state(|state| {
            let index = state.index(self.id)?;
            let win = &mut state.windows[index];
            let old = win.rect();
            let tree = layout::Tree::new(nodes, Some(&win.tree), &mut state.fonts)?;
            // Keep the focus and the press on the same node if the new
            // tree still has one like it there.
            let same = |place: Option<usize>| {
                place.filter(|&p| {
                    tree.nodes
                        .get(p)
                        .is_some_and(|n| n.id == win.tree.nodes[p].id && n.same_kind(&win.tree.nodes[p]))
                })
            };
            win.focus = same(win.focus);
            win.pressed = same(win.pressed);
            win.tree = tree;
            state.screen.damage(old);
            state.redraw(index);
            Ok(())
        })
    }

    fn paint(&self, id: u32, pixels: Vec<u8>) -> Result<(), String> {
        with_state(|state| {
            let index = state.index(self.id)?;
            let win = &mut state.windows[index];
            let node = win
                .tree
                .nodes
                .iter()
                .position(|n| n.id == id && n.is_canvas())
                .ok_or_else(|| format!("node {id} is not a canvas in the window"))?;
            let rect = win.tree.nodes[node].rect;
            if pixels.len() != (rect.w * rect.h * 4) as usize {
                return Err(format!(
                    "canvas {id} is {}x{}, which takes {} bytes, not {}",
                    rect.w,
                    rect.h,
                    rect.w * rect.h * 4,
                    pixels.len()
                ));
            }
            win.tree.nodes[node].kind = layout::Kind::Canvas { pixels: Some(pixels) };
            let screen_rect = Rect {
                x: win.x + rect.x,
                y: win.y + rect.y,
                ..rect
            };
            draw::blit_canvas(&mut win.pixels, win.tree.width, &win.tree.nodes[node]);
            state.screen.damage(screen_rect);
            Ok(())
        })
    }

    fn next_events(&self, timeout_ns: u64) -> Result<Vec<Event>, String> {
        with_state(|state| {
            let index = state.index(self.id)?;
            let wait = if state.windows[index].events.is_empty() {
                timeout_ns.min(SLICE_NS)
            } else {
                0
            };
            state.pump(wait)?;
            // Pumping may have moved it.
            let index = state.index(self.id)?;
            Ok(state.windows[index].events.drain(..).collect())
        })
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = with_state(|state| {
            let index = state.index(self.id)?;
            let win = state.windows.remove(index);
            state.screen.damage(win.rect());
            if state.dragging.is_some_and(|(id, ..)| id == win.id) {
                state.dragging = None;
            }
            print(&format!("closed \"{}\"", win.title));
            // The window below has the keyboard now.
            if let Some(top) = state.windows.len().checked_sub(1) {
                state.redraw(top);
            }
            Ok(())
        });
    }
}

struct Compositor;

impl Guest for Compositor {
    type Window = Window;

    fn open(title: String) -> Result<windows::Window, String> {
        if title.len() > MAX_TITLE {
            return Err(format!("a title is at most {MAX_TITLE} bytes"));
        }
        with_state(|state| {
            if state.windows.len() == MAX_WINDOWS {
                return Err(format!("there are {MAX_WINDOWS} windows already"));
            }
            let id = state.next_id;
            state.next_id += 1;
            let (x, y) = state.place();
            let tree = layout::Tree::new(
                vec![Node {
                    id: 0,
                    parent: None,
                    kind: windows::Kind::Column,
                }],
                None,
                &mut state.fonts,
            )?;
            let (cx, cy) = (x + tree.content.x, y + tree.content.y);
            state.windows.push(Win {
                id,
                title,
                x,
                y,
                tree,
                events: VecDeque::new(),
                focus: None,
                pressed: None,
                pixels: Vec::new(),
            });
            let top = state.windows.len() - 1;
            if top > 0 {
                state.redraw(top - 1);
            }
            state.redraw(top);
            print(&format!(
                "opened \"{}\", its content at ({cx}, {cy})",
                state.windows[top].title
            ));
            Ok(windows::Window::new(Window { id }))
        })
    }
}

export!(Compositor);
