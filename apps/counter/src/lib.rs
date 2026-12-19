//! Counter: a window with a count, two buttons and a text field (the
//! graphics milestone's demo of UI trees).
//!
//! An app in `squire:ui/app` (`wit/ui.wit`): it never draws. It tells the
//! compositor what its window holds, and shows it again when the person
//! clicks a button or types their name.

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
    // `run` is async in WIT; counter waits only in the compositor's
    // `next-events`, which is not, so `run` is a plain function.
    sync: ["export:run"],
});

use squire::console::console::print;
use squire::ui::windows::{self, Event, Kind, Node};

/// Node ids.
const ADD: u32 = 3;
const RESET: u32 = 4;
const NAME: u32 = 6;

/// The window's tree.
fn tree(count: u32, name: &str) -> Vec<Node> {
    let node = |id, parent: Option<u32>, kind| Node { id, parent, kind };
    let greeting = if name.is_empty() {
        "Type your name above.".to_string()
    } else {
        format!("Hello, {name}!")
    };
    vec![
        node(0, None, Kind::Column),
        node(1, Some(0), Kind::Row),
        node(ADD, Some(1), Kind::Button("Add one".into())),
        node(RESET, Some(1), Kind::Button("Reset".into())),
        node(2, Some(0), Kind::Text(format!("Clicked {count} times"))),
        node(NAME, Some(0), Kind::TextField(name.into())),
        node(7, Some(0), Kind::Text(greeting)),
    ]
}

struct App;

impl Guest for App {
    fn run(_args: Vec<String>) -> Result<(), String> {
        let window = windows::open("Counter")?;
        let (mut count, mut name) = (0, String::new());
        window.show(&tree(count, &name))?;
        print("ready");
        loop {
            let events = window.next_events(1_000_000_000)?;
            if events.is_empty() {
                continue;
            }
            for event in events {
                match event {
                    Event::Clicked(ADD) => {
                        count += 1;
                        print(&format!("clicked {count} times"));
                    }
                    Event::Clicked(RESET) => {
                        count = 0;
                        print("reset");
                    }
                    Event::Changed(changed) if changed.id == NAME => name = changed.text,
                    _ => {}
                }
            }
            window.show(&tree(count, &name))?;
            if !name.is_empty() {
                print(&format!("hello, {name}"));
            }
        }
    }
}

export!(App);
