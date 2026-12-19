//! Trees of nodes, checked and laid out in a window.
//!
//! A column stacks its children top to bottom, a row puts them left to
//! right, centred on its height; both leave a gap between them. Text takes
//! the room it needs on one line, buttons that and a margin, text fields a
//! fixed width, canvases their size. The window fits its tree, under a
//! title bar.

use crate::draw::Fonts;
use crate::exports::squire::ui::windows::{self, Node};
use crate::screen::Rect;

/// The title bar's height, in pixels.
pub const TITLE_HEIGHT: i32 = 30;
/// The window's edge.
pub const BORDER: i32 = 1;
/// Room between the window's edge and its tree.
pub const PADDING: i32 = 12;
/// Room between a column's or a row's children.
pub const GAP: i32 = 8;
/// A text field's width.
pub const FIELD_WIDTH: i32 = 220;
/// Room around a button's label and a text field's text: across, down.
pub const BUTTON_MARGIN: (i32, i32) = (14, 6);
pub const FIELD_MARGIN: (i32, i32) = (8, 6);
/// The narrowest window, to show some of its title.
pub const MIN_WIDTH: i32 = 240;

/// The longest text in a node, in bytes.
pub const MAX_TEXT: usize = 1024;
/// The most nodes in a tree.
pub const MAX_NODES: usize = 512;
/// The widest and tallest a tree may be, in pixels.
pub const MAX_SIZE: i32 = 4096;
/// The most texts a field remembers sending its app.
pub const MAX_SENT: usize = 64;

/// What a node is, as the compositor keeps it.
#[derive(Debug)]
pub enum Kind {
    Column,
    Row,
    Text(String),
    Button(String),
    TextField {
        /// What it shows, as the person typed it.
        text: String,
        /// What the app last gave it.
        given: String,
        /// The texts sent to the app in `changed` events since, oldest
        /// first. An app that shows one of them, or `given`, again is
        /// echoing what it was told, and what was typed since stays.
        sent: Vec<String>,
    },
    Canvas {
        /// What the app painted, if it has.
        pixels: Option<Vec<u8>>,
    },
}

/// A node, laid out.
#[derive(Debug)]
pub struct LaidOut {
    pub id: u32,
    pub kind: Kind,
    pub children: Vec<usize>,
    /// Where it is in the window.
    pub rect: Rect,
}

impl LaidOut {
    pub fn is_canvas(&self) -> bool {
        matches!(self.kind, Kind::Canvas { .. })
    }

    /// Whether both are the same kind of node.
    pub fn same_kind(&self, other: &LaidOut) -> bool {
        std::mem::discriminant(&self.kind) == std::mem::discriminant(&other.kind)
    }
}

/// A window's tree, laid out.
#[derive(Debug)]
pub struct Tree {
    pub nodes: Vec<LaidOut>,
    /// The whole window's size.
    pub width: i32,
    pub height: i32,
    /// Where the tree is in the window.
    pub content: Rect,
}

impl Tree {
    /// Check `nodes` and lay them out. What the person typed into a text
    /// field of `old`, and what the app painted on a canvas of it, stay
    /// in a node with the same id and kind (and size, for a canvas).
    pub fn new(nodes: Vec<Node>, old: Option<&Tree>, fonts: &mut Fonts) -> Result<Tree, String> {
        if nodes.is_empty() || nodes.len() > MAX_NODES {
            return Err(format!("a tree has 1 to {MAX_NODES} nodes, not {}", nodes.len()));
        }
        let mut ids = std::collections::HashSet::new();
        let mut laid: Vec<LaidOut> = Vec::with_capacity(nodes.len());
        let mut sizes: Vec<(i32, i32)> = Vec::with_capacity(nodes.len());
        for (place, node) in nodes.into_iter().enumerate() {
            if !ids.insert(node.id) {
                return Err(format!("two nodes have the id {}", node.id));
            }
            match (place, node.parent) {
                (0, None) => {}
                (0, Some(_)) => return Err("the first node is the root: it has no parent".into()),
                (_, None) => {
                    return Err(format!(
                        "node {} has no parent, and only the root has none",
                        node.id
                    ));
                }
                (_, Some(parent)) => {
                    let parent = parent as usize;
                    if parent >= place {
                        return Err(format!("node {} comes before its parent", node.id));
                    }
                    if !matches!(laid[parent].kind, Kind::Column | Kind::Row) {
                        return Err(format!("node {}'s parent is not a column or a row", node.id));
                    }
                    laid[parent].children.push(place);
                }
            }
            let text_ok = |text: &str| {
                if text.len() > MAX_TEXT {
                    Err(format!("node {} has more than {MAX_TEXT} bytes of text", node.id))
                } else {
                    Ok(())
                }
            };
            let line = |text: &str, fonts: &mut Fonts| fonts.measure(text, false);
            let (kind, size) = match node.kind {
                windows::Kind::Column => (Kind::Column, (0, 0)),
                windows::Kind::Row => (Kind::Row, (0, 0)),
                windows::Kind::Text(text) => {
                    text_ok(&text)?;
                    let size = line(&text, fonts);
                    (Kind::Text(text), size)
                }
                windows::Kind::Button(label) => {
                    text_ok(&label)?;
                    let (w, h) = line(&label, fonts);
                    (
                        Kind::Button(label),
                        (w + 2 * BUTTON_MARGIN.0, h + 2 * BUTTON_MARGIN.1),
                    )
                }
                windows::Kind::TextField(given) => {
                    text_ok(&given)?;
                    let (_, h) = line("", fonts);
                    let was = old.and_then(|old| {
                        old.nodes.iter().find_map(|n| match &n.kind {
                            Kind::TextField { text, given, sent } if n.id == node.id => {
                                Some((text, given, sent))
                            }
                            _ => None,
                        })
                    });
                    let (text, sent) = match was {
                        Some((text, was_given, sent)) if *was_given == given => (text.clone(), sent.clone()),
                        Some((text, _, sent)) => match sent.iter().position(|t| *t == given) {
                            // An echo: keep what was typed, and only what
                            // was sent after the text echoed.
                            Some(at) => (text.clone(), sent[at + 1..].to_vec()),
                            None => (given.clone(), Vec::new()),
                        },
                        None => (given.clone(), Vec::new()),
                    };
                    (
                        Kind::TextField { text, given, sent },
                        (FIELD_WIDTH, h + 2 * FIELD_MARGIN.1),
                    )
                }
                windows::Kind::Canvas(size) => {
                    let (w, h) = (size.width, size.height);
                    if w == 0 || h == 0 || w > MAX_SIZE as u32 || h > MAX_SIZE as u32 {
                        return Err(format!(
                            "canvas {} is {w}x{h}: a canvas is 1 to {MAX_SIZE} pixels each way",
                            node.id
                        ));
                    }
                    let (w, h) = (w as i32, h as i32);
                    let kept = old.and_then(|old| {
                        old.nodes.iter().find_map(|n| match &n.kind {
                            Kind::Canvas { pixels } if n.id == node.id && (n.rect.w, n.rect.h) == (w, h) => {
                                pixels.clone()
                            }
                            _ => None,
                        })
                    });
                    (Kind::Canvas { pixels: kept }, (w, h))
                }
            };
            sizes.push(size);
            laid.push(LaidOut {
                id: node.id,
                kind,
                children: Vec::new(),
                rect: Rect {
                    x: 0,
                    y: 0,
                    w: size.0,
                    h: size.1,
                },
            });
        }
        // Containers' sizes, children first: every child comes after its
        // parent, so going backwards meets children first.
        for place in (0..laid.len()).rev() {
            let children = &laid[place].children;
            let gaps = GAP * (children.len() as i32 - 1).max(0);
            let size = match laid[place].kind {
                Kind::Column => (
                    children.iter().map(|&c| sizes[c].0).max().unwrap_or(0),
                    children.iter().map(|&c| sizes[c].1).sum::<i32>() + gaps,
                ),
                Kind::Row => (
                    children.iter().map(|&c| sizes[c].0).sum::<i32>() + gaps,
                    children.iter().map(|&c| sizes[c].1).max().unwrap_or(0),
                ),
                _ => continue,
            };
            if size.0 > MAX_SIZE || size.1 > MAX_SIZE {
                return Err(format!("the tree is bigger than {MAX_SIZE} pixels each way"));
            }
            sizes[place] = size;
        }
        let content = Rect {
            x: BORDER + PADDING,
            y: TITLE_HEIGHT + PADDING,
            w: sizes[0].0,
            h: sizes[0].1,
        };
        // Positions, parents first.
        laid[0].rect = content;
        for place in 0..laid.len() {
            let Rect { x, y, h, .. } = laid[place].rect;
            let mut at = 0;
            for c in laid[place].children.clone() {
                let (cw, ch) = sizes[c];
                laid[c].rect = match laid[place].kind {
                    Kind::Column => Rect {
                        x,
                        y: y + at,
                        w: cw,
                        h: ch,
                    },
                    _ => Rect {
                        x: x + at,
                        y: y + (h - ch) / 2,
                        w: cw,
                        h: ch,
                    },
                };
                at += if matches!(laid[place].kind, Kind::Column) {
                    ch
                } else {
                    cw
                } + GAP;
            }
        }
        Ok(Tree {
            width: (content.w + 2 * (BORDER + PADDING)).max(MIN_WIDTH),
            height: TITLE_HEIGHT + content.h + 2 * PADDING + BORDER,
            nodes: laid,
            content,
        })
    }

    /// The node at `(x, y)` in the window that is not a column or a row,
    /// if any.
    pub fn node_at(&self, x: i32, y: i32) -> Option<usize> {
        self.nodes
            .iter()
            .position(|n| !matches!(n.kind, Kind::Column | Kind::Row) && n.rect.contains(x, y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exports::squire::ui::windows::Dimensions;

    fn node(id: u32, parent: Option<u32>, kind: windows::Kind) -> Node {
        Node { id, parent, kind }
    }

    fn counter(name: &str) -> Vec<Node> {
        vec![
            node(0, None, windows::Kind::Column),
            node(1, Some(0), windows::Kind::Row),
            node(3, Some(1), windows::Kind::Button("Add one".into())),
            node(4, Some(1), windows::Kind::Button("Reset".into())),
            node(2, Some(0), windows::Kind::Text("Clicked 0 times".into())),
            node(6, Some(0), windows::Kind::TextField(name.into())),
            node(
                7,
                Some(0),
                windows::Kind::Canvas(Dimensions {
                    width: 40,
                    height: 30,
                }),
            ),
        ]
    }

    #[test]
    fn columns_stack_and_rows_line_up() {
        let mut fonts = Fonts::new();
        let tree = Tree::new(counter(""), None, &mut fonts).unwrap();
        let r = |i: usize| tree.nodes[i].rect;
        // The root fills the content, at its corner.
        assert_eq!(r(0), tree.content);
        assert_eq!((r(0).x, r(0).y), (BORDER + PADDING, TITLE_HEIGHT + PADDING));
        // The row's buttons side by side, a gap apart.
        assert_eq!((r(2).x, r(2).y), (r(0).x, r(0).y));
        assert_eq!(r(3).x, r(2).x + r(2).w + GAP);
        // The column's children one under another.
        assert_eq!(r(4).y, r(1).y + r(1).h + GAP);
        assert_eq!(r(5).y, r(4).y + r(4).h + GAP);
        assert_eq!(r(5).w, FIELD_WIDTH);
        assert_eq!((r(6).w, r(6).h), (40, 30));
        assert_eq!(r(6).y + r(6).h, r(0).y + r(0).h);
        // Text takes room, and the window fits it all.
        assert!(r(4).w > 50 && r(4).h > 10, "{:?}", r(4));
        assert_eq!(tree.height, r(0).y + r(0).h + PADDING + BORDER);
        assert_eq!(tree.node_at(r(3).x + 1, r(3).y + 1), Some(3));
        assert_eq!(tree.node_at(r(1).x + r(1).w + 5, r(1).y), None);
    }

    #[test]
    fn trees_must_be_trees() {
        let mut fonts = Fonts::new();
        let mut bad = |nodes: Vec<Node>, why: &str| {
            let err = Tree::new(nodes, None, &mut fonts).unwrap_err();
            assert!(err.contains(why), "{err}");
        };
        bad(vec![], "1 to 512 nodes");
        bad(vec![node(0, Some(0), windows::Kind::Column)], "the root");
        bad(
            vec![
                node(0, None, windows::Kind::Column),
                node(1, None, windows::Kind::Row),
            ],
            "has no parent",
        );
        bad(
            vec![
                node(0, None, windows::Kind::Column),
                node(1, Some(1), windows::Kind::Row),
            ],
            "before its parent",
        );
        bad(
            vec![
                node(0, None, windows::Kind::Column),
                node(0, Some(0), windows::Kind::Row),
            ],
            "two nodes have the id 0",
        );
        bad(
            vec![
                node(0, None, windows::Kind::Text("a".into())),
                node(1, Some(0), windows::Kind::Row),
            ],
            "not a column or a row",
        );
        bad(
            vec![node(
                0,
                None,
                windows::Kind::Canvas(Dimensions { width: 0, height: 5 }),
            )],
            "a canvas is 1 to 4096",
        );
        bad(
            vec![node(0, None, windows::Kind::Text("x".repeat(MAX_TEXT + 1)))],
            "more than 1024 bytes",
        );
    }

    #[test]
    fn typing_and_painting_outlast_a_new_tree() {
        let mut fonts = Fonts::new();
        let mut tree = Tree::new(counter("app"), None, &mut fonts).unwrap();
        let Kind::TextField { text, .. } = &mut tree.nodes[5].kind else {
            panic!("not a field");
        };
        text.push_str(" and person");
        tree.nodes[6].kind = Kind::Canvas {
            pixels: Some(vec![7; 40 * 30 * 4]),
        };
        // The same text from the app keeps what the person typed; other
        // text replaces it.
        let same = Tree::new(counter("app"), Some(&tree), &mut fonts).unwrap();
        assert!(matches!(&same.nodes[5].kind, Kind::TextField { text, .. } if text == "app and person"));
        assert!(matches!(&same.nodes[6].kind, Kind::Canvas { pixels: Some(p) } if p[0] == 7));
        let other = Tree::new(counter("new"), Some(&tree), &mut fonts).unwrap();
        assert!(matches!(&other.nodes[5].kind, Kind::TextField { text, .. } if text == "new"));
        // An app echoing text it was sent keeps what was typed after it.
        let Kind::TextField { text, sent, .. } = &mut tree.nodes[5].kind else {
            panic!("not a field");
        };
        *text = "sq".into();
        *sent = vec!["s".into(), "sq".into()];
        let echo = Tree::new(counter("s"), Some(&tree), &mut fonts).unwrap();
        assert!(
            matches!(&echo.nodes[5].kind, Kind::TextField { text, sent, .. } if text == "sq" && *sent == ["sq"])
        );
    }

    #[test]
    fn windows_are_drawn() {
        let mut fonts = Fonts::new();
        let mut tree = Tree::new(counter(""), None, &mut fonts).unwrap();
        let mut canvas = Vec::new();
        for _ in 0..40 * 30 {
            canvas.extend([0xd0, 0x30, 0x30, 0]);
        }
        tree.nodes[6].kind = Kind::Canvas { pixels: Some(canvas) };
        let pixels = fonts.window("Counter", &tree, true, None, None);
        assert_eq!(pixels.len(), (tree.width * tree.height * 4) as usize);
        let at = |x: i32, y: i32| {
            let i = ((y * tree.width + x) * 4) as usize;
            [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
        };
        // The edge, the focused title bar, the window, the canvas.
        assert_eq!(at(0, 0), [0x5f, 0x68, 0x73, 255]);
        assert_eq!(at(3, 3), [0x3a, 0x5f, 0x8f, 255]);
        assert_eq!(at(3, tree.height - 3), [0xfb, 0xfa, 0xf7, 255]);
        let c = tree.nodes[6].rect;
        assert_eq!(at(c.x + 5, c.y + 5), [0xd0, 0x30, 0x30, 255]);
        // The title and the text have dark pixels.
        let r = tree.nodes[4].rect;
        let dark = (r.y..r.y + r.h)
            .flat_map(|y| (r.x..r.x + r.w).map(move |x| (x, y)))
            .filter(|&(x, y)| at(x, y)[0] < 0x80)
            .count();
        assert!(dark > 50, "{dark} dark pixels in the text");
    }
}
