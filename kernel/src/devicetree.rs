//! A reader for flattened device trees, the description of the machine that
//! the boot loader passes: nodes with properties, and nodes in them
//! (Devicetree Specification 0.4, chapter 5). It reads the tree in place,
//! without a heap.
//!
//! QEMU and the Raspberry Pi's firmware edit the tree they start from, which
//! leaves NOP tokens anywhere between others. A damaged tree reads as if it
//! ended where the damage starts.

const MAGIC: u32 = 0xd00d_feed;
const HEADER_LEN: usize = 40;
/// The structure's layout has been the same since this version.
const VERSION: u32 = 17;

const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROP: u32 = 3;
const NOP: u32 = 4;

/// A device tree in memory.
#[derive(Clone, Copy)]
pub struct Tree<'a> {
    blob: &'a [u8],
    structure: &'a [u8],
    strings: &'a [u8],
}

enum Token<'a> {
    BeginNode { name: &'a str },
    EndNode,
    Prop(Property<'a>),
}

/// How many cells (big-endian `u32`s) a node's children have in their
/// addresses and sizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cells {
    pub address: usize,
    pub size: usize,
}

#[derive(Clone, Copy)]
pub struct Property<'a> {
    pub name: &'a str,
    pub value: &'a [u8],
}

impl<'a> Property<'a> {
    /// The value as a string, without the NUL at its end.
    pub fn as_str(self) -> Option<&'a str> {
        core::str::from_utf8(self.value.strip_suffix(b"\0")?).ok()
    }

    /// The value as a number of one cell or two.
    pub fn as_number(self) -> Option<usize> {
        number(self.value, 0, self.value.len() / 4)
    }
}

impl<'a> Tree<'a> {
    /// The size in bytes of the tree whose first bytes are `header`, or
    /// `None` if that is not how a tree starts.
    pub fn size(header: &[u8; 8]) -> Option<usize> {
        (cell(header, 0)? == MAGIC).then_some(cell(header, 1)? as usize)
    }

    /// The tree in `blob`, or `None` if there is none that this reads.
    pub fn new(blob: &'a [u8]) -> Option<Tree<'a>> {
        let blob = blob.get(..Tree::size(blob.first_chunk()?)?)?;
        let field = |i| Some(cell(blob, i)? as usize);
        let part = |at: usize, len: usize| blob.get(at..at.checked_add(len)?);
        if blob.len() < HEADER_LEN || cell(blob, 6)? > VERSION || cell(blob, 5)? < VERSION {
            return None;
        }
        Some(Tree {
            blob,
            structure: part(field(2)?, field(9)?)?,
            strings: part(field(3)?, field(8)?)?,
        })
    }

    /// How many bytes the whole tree takes.
    pub fn total_size(self) -> usize {
        self.blob.len()
    }

    /// The memory the tree says to leave alone: addresses and lengths.
    pub fn reservations(self) -> impl Iterator<Item = (usize, usize)> + 'a {
        let entries = cell(self.blob, 4).and_then(|at| self.blob.get(at as usize..));
        let entries = entries.unwrap_or_default();
        (0..)
            .step_by(4)
            .map_while(move |at| number(entries, at, 2).zip(number(entries, at + 2, 2)))
            .take_while(|entry| *entry != (0, 0))
    }

    /// Every node, each before its children. The first is the root.
    pub fn nodes(self) -> impl Iterator<Item = Node<'a>> + 'a {
        let tree = self;
        let mut at = 0;
        core::iter::from_fn(move || {
            loop {
                let (token, next) = tree.token(at)?;
                at = next;
                if let Token::BeginNode { name } = token {
                    return Some(Node { tree, name, body: at });
                }
            }
        })
    }

    pub fn root(self) -> Option<Node<'a>> {
        self.nodes().next()
    }

    /// The node at `path` (`/soc/serial@7e201000`; the part of a name after
    /// the `@` may be left out), or the one `/aliases` has that name for.
    pub fn find(self, path: &str) -> Option<Node<'a>> {
        let path = match path.strip_prefix('/') {
            Some(path) => path,
            None => self
                .find("/aliases")?
                .property(path)?
                .as_str()?
                .strip_prefix('/')?,
        };
        path.split('/')
            .filter(|part| !part.is_empty())
            .try_fold(self.root()?, |node, part| {
                node.children()
                    .find(|child| child.name == part || child.name.split('@').next() == Some(part))
            })
    }

    /// The first node that is one of `compatible`.
    pub fn find_compatible(self, compatible: &[&str]) -> Option<Node<'a>> {
        self.nodes()
            .find(|node| compatible.iter().any(|name| node.is(name)))
    }

    /// The node that others refer to as `phandle`.
    pub fn find_phandle(self, phandle: u32) -> Option<Node<'a>> {
        self.nodes().find(|node| {
            node.property("phandle")
                .is_some_and(|p| cell(p.value, 0) == Some(phandle))
        })
    }

    /// The token at or after offset `at` of the structure, and where the
    /// next one is. `None` at the end.
    fn token(self, mut at: usize) -> Option<(Token<'a>, usize)> {
        loop {
            let token = cell(self.structure.get(at..)?, 0)?;
            at += 4;
            let rest = self.structure.get(at..)?;
            return match token {
                NOP => continue,
                BEGIN_NODE => {
                    let name = c_str(rest)?;
                    let next = (at + name.len() + 1).next_multiple_of(4);
                    Some((Token::BeginNode { name }, next))
                }
                END_NODE => Some((Token::EndNode, at)),
                PROP => {
                    let len = cell(rest, 0)? as usize;
                    let name = c_str(self.strings.get(cell(rest, 1)? as usize..)?)?;
                    let value = rest.get(8..8usize.checked_add(len)?)?;
                    let next = (at + 8 + len).next_multiple_of(4);
                    Some((Token::Prop(Property { name, value }), next))
                }
                _ => None,
            };
        }
    }
}

/// A node of a [`Tree`].
#[derive(Clone, Copy)]
pub struct Node<'a> {
    tree: Tree<'a>,
    pub name: &'a str,
    /// Where its properties start in the structure, with its children after.
    body: usize,
}

impl PartialEq for Node<'_> {
    /// Whether both are the same node of the same tree.
    fn eq(&self, other: &Self) -> bool {
        core::ptr::eq(self.tree.blob, other.tree.blob) && self.body == other.body
    }
}

impl<'a> Node<'a> {
    pub fn properties(self) -> impl Iterator<Item = Property<'a>> + 'a {
        let (tree, mut at) = (self.tree, self.body);
        core::iter::from_fn(move || match tree.token(at)? {
            (Token::Prop(property), next) => {
                at = next;
                Some(property)
            }
            _ => None,
        })
    }

    pub fn property(self, name: &str) -> Option<Property<'a>> {
        self.properties().find(|p| p.name == name)
    }

    pub fn children(self) -> impl Iterator<Item = Node<'a>> + 'a {
        let (tree, mut at) = (self.tree, self.body);
        let mut depth = 0;
        core::iter::from_fn(move || {
            loop {
                let (token, next) = tree.token(at)?;
                match token {
                    Token::BeginNode { name } => {
                        at = next;
                        depth += 1;
                        if depth == 1 {
                            return Some(Node { tree, name, body: at });
                        }
                    }
                    // The end of this node itself: stay there.
                    Token::EndNode if depth == 0 => return None,
                    Token::EndNode => {
                        at = next;
                        depth -= 1;
                    }
                    Token::Prop(_) => at = next,
                }
            }
        })
    }

    /// Whether `compatible` is one of the names of what this is.
    pub fn is(self, compatible: &str) -> bool {
        self.property("compatible")
            .and_then(|p| p.as_str())
            .is_some_and(|names| names.split('\0').any(|name| name == compatible))
    }

    /// Whether this is there to be used.
    pub fn enabled(self) -> bool {
        self.property("status")
            .is_none_or(|status| matches!(status.as_str(), Some("okay" | "ok")))
    }

    /// How its children write their addresses and sizes.
    pub fn cells(self) -> Cells {
        let count = |name| Some(cell(self.property(name)?.value, 0)? as usize);
        Cells {
            address: count("#address-cells").unwrap_or(2),
            size: count("#size-cells").unwrap_or(1),
        }
    }
}

/// Cell `i` (a big-endian `u32`) of `cells`.
pub fn cell(cells: &[u8], i: usize) -> Option<u32> {
    let at = i.checked_mul(4)?;
    Some(u32::from_be_bytes(*cells.get(at..)?.first_chunk()?))
}

/// The number in the `count` cells from cell `at`: 0, 1 or 2 cells. (PCI's
/// addresses have 3, and are not numbers.)
pub fn number(cells: &[u8], at: usize, count: usize) -> Option<usize> {
    match count {
        0 => Some(0),
        1 => Some(cell(cells, at)? as usize),
        2 => Some((cell(cells, at)? as usize) << 32 | cell(cells, at + 1)? as usize),
        _ => None,
    }
}

/// The NUL-terminated string at the start of `bytes`.
fn c_str(bytes: &[u8]) -> Option<&str> {
    let len = bytes.iter().position(|&b| b == 0)?;
    core::str::from_utf8(&bytes[..len]).ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::vec::Vec;

    /// Writes a tree, with a NOP after every token, as edits can leave.
    #[derive(Default)]
    pub(crate) struct Writer {
        structure: Vec<u8>,
        strings: Vec<u8>,
        pub reservations: Vec<(u64, u64)>,
    }

    impl Writer {
        pub fn node(&mut self, name: &str, body: impl FnOnce(&mut Writer)) -> &mut Writer {
            self.word(BEGIN_NODE);
            self.bytes(&[name.as_bytes(), b"\0"].concat());
            self.word(NOP);
            body(self);
            self.word(END_NODE);
            self.word(NOP);
            self
        }

        pub fn prop(&mut self, name: &str, value: &[u8]) -> &mut Writer {
            self.word(PROP);
            self.word(value.len() as u32);
            self.word(self.strings.len() as u32);
            self.strings.extend_from_slice(name.as_bytes());
            self.strings.push(0);
            self.bytes(value);
            self.word(NOP);
            self
        }

        pub fn text(&mut self, name: &str, value: &str) -> &mut Writer {
            self.prop(name, &[value.as_bytes(), b"\0"].concat())
        }

        pub fn cells(&mut self, name: &str, cells: &[u32]) -> &mut Writer {
            let bytes: Vec<u8> = cells.iter().flat_map(|c| c.to_be_bytes()).collect();
            self.prop(name, &bytes)
        }

        fn word(&mut self, word: u32) {
            self.structure.extend_from_slice(&word.to_be_bytes());
        }

        fn bytes(&mut self, bytes: &[u8]) {
            self.structure.extend_from_slice(bytes);
            self.structure.resize(self.structure.len().next_multiple_of(4), 0);
        }

        pub fn finish(mut self) -> Vec<u8> {
            self.word(9);
            let mut reservations = Vec::new();
            for (start, len) in self.reservations.iter().chain(&[(0, 0)]) {
                reservations.extend_from_slice(&start.to_be_bytes());
                reservations.extend_from_slice(&len.to_be_bytes());
            }
            let structure_at = HEADER_LEN + reservations.len();
            let strings_at = structure_at + self.structure.len();
            let header = [
                MAGIC,
                (strings_at + self.strings.len()) as u32,
                structure_at as u32,
                strings_at as u32,
                HEADER_LEN as u32,
                VERSION,
                16,
                0,
                self.strings.len() as u32,
                self.structure.len() as u32,
            ];
            let mut blob: Vec<u8> = header.iter().flat_map(|w| w.to_be_bytes()).collect();
            blob.extend(reservations);
            blob.extend(self.structure);
            blob.extend(self.strings);
            blob
        }
    }

    fn sample() -> Vec<u8> {
        let mut tree = Writer {
            reservations: std::vec![(0, 0x1000), (1 << 32, 8)],
            ..Writer::default()
        };
        tree.node("", |t| {
            t.cells("#address-cells", &[1]);
            t.node("aliases", |t| {
                t.text("first", "/bus/a@1").text("dangling", "/bus/c");
            });
            t.node("bus", |t| {
                t.cells("phandle", &[7]);
                t.node("a@1", |t| {
                    t.text("compatible", "x,one\0x,any").cells("wide", &[1, 2]);
                    t.node("inside", |t| {
                        t.text("status", "ok");
                    });
                });
                t.node("a@2", |t| {
                    t.text("compatible", "x,two\0x,any").text("status", "disabled");
                });
            });
            t.node("last", |_| {});
        });
        tree.finish()
    }

    fn names<'a>(nodes: impl Iterator<Item = Node<'a>>) -> Vec<&'a str> {
        nodes.map(|n| n.name).collect()
    }

    #[test]
    fn walks_nodes() {
        let blob = sample();
        let tree = Tree::new(&blob).unwrap();
        assert_eq!(tree.total_size(), blob.len());
        assert_eq!(
            names(tree.nodes()),
            ["", "aliases", "bus", "a@1", "inside", "a@2", "last"]
        );
        let root = tree.root().unwrap();
        assert_eq!(names(root.children()), ["aliases", "bus", "last"]);
        assert_eq!(root.cells(), Cells { address: 1, size: 1 });
        let bus = tree.find("/bus").unwrap();
        assert_eq!(names(bus.children()), ["a@1", "a@2"]);
        assert_eq!(bus.cells(), Cells { address: 2, size: 1 });
        let last = tree.find("/last").unwrap();
        assert_eq!((last.children().count(), last.properties().count()), (0, 0));
        assert_eq!(
            tree.reservations().collect::<Vec<_>>(),
            [(0, 0x1000), (1 << 32, 8)]
        );
    }

    #[test]
    fn finds_nodes() {
        let blob = sample();
        let tree = Tree::new(&blob).unwrap();
        let name = |node: Option<Node>| node.map(|n| std::string::String::from(n.name));
        assert_eq!(name(tree.find("/")).as_deref(), Some(""));
        assert_eq!(name(tree.find("/bus/a@2")).as_deref(), Some("a@2"));
        assert_eq!(name(tree.find("/bus/a")).as_deref(), Some("a@1"));
        assert_eq!(name(tree.find("first")).as_deref(), Some("a@1"));
        for missing in ["/bus/c", "/a@1", "dangling", "second"] {
            assert!(tree.find(missing).is_none(), "{missing}");
        }
        assert_eq!(name(tree.find_compatible(&["x,any"])).as_deref(), Some("a@1"));
        assert_eq!(
            name(tree.find_compatible(&["x,no", "x,two"])).as_deref(),
            Some("a@2")
        );
        assert!(tree.find_compatible(&["x"]).is_none());
        assert_eq!(name(tree.find_phandle(7)).as_deref(), Some("bus"));
        assert!(tree.find("first") == tree.find("/bus/a@1"));
        assert!(tree.find("first") != tree.find("/bus/a@2"));
    }

    #[test]
    fn reads_properties() {
        let blob = sample();
        let tree = Tree::new(&blob).unwrap();
        let node = tree.find("first").unwrap();
        assert_eq!(node.property("wide").unwrap().as_number(), Some(1 << 32 | 2));
        assert_eq!(node.property("compatible").unwrap().as_number(), None);
        assert_eq!(node.property("wide").unwrap().as_str(), None);
        // A child's property is not the node's.
        assert!(node.property("status").is_none());
        assert!(node.enabled());
        assert!(tree.find("/bus/a/inside").unwrap().enabled());
        assert!(!tree.find("/bus/a@2").unwrap().enabled());
    }

    #[test]
    fn damaged_trees_do_not_panic() {
        let blob = sample();
        assert!(Tree::new(&blob[..blob.len() - 1]).is_none());
        assert!(Tree::new(&[]).is_none());
        let walk = |blob: &[u8]| {
            let Some(tree) = Tree::new(blob) else { return };
            for node in tree.nodes() {
                node.children().count();
                node.properties().count();
            }
            tree.reservations().count();
            tree.find("first");
        };
        // Miri would take minutes for every byte.
        let step = if cfg!(miri) { 37 } else { 1 };
        for at in (0..blob.len()).step_by(step) {
            for value in [0, 1, 4, 0xff] {
                let mut damaged = blob.clone();
                damaged[at] = value;
                walk(&damaged);
            }
        }
    }
}
