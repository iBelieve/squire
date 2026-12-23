//! Which functions can suspend: the checker's effect inference.
//!
//! Squire has no `async fn`, but in an `interface` block, whose functions
//! have no code to tell from (`crate::export`). A function suspends (waits while other tasks
//! run) if it calls something that suspends: a built-in like `yield_now`,
//! an async import of its world, or another function that suspends,
//! including one it was passed. The checker works this out as it checks,
//! with a graph:
//!
//! - Every function type's effect ([`Eff`]) is a node. Unifying two
//!   function types merges their nodes into one class, as values flow
//!   where values of the other type flow: a list holding two closures
//!   suspends when called if either does.
//! - Calling a function adds an edge from the callee's node to the
//!   caller's own: if the callee suspends, so does the caller. Edges point
//!   one way, so a caller that suspends does not make its callees suspend.
//! - A top-level function's parameters of function type are labelled
//!   effect parameters, and its own effect is whatever reaches it: always
//!   (some path from a suspending call), or if one of those parameters
//!   suspends (`deps`), or never. Each call instantiates that afresh, so a
//!   function that calls what it is passed is as polymorphic in whether it
//!   suspends as it is in its types.
//!
//! Functions of the input being checked call each other before all their
//! bodies are checked, so their calls wait in `pending` until the end of
//! the input, when [`Effects::solve`] works the graph out to a fixed
//! point.

use crate::lexer::Pos;
use crate::types::{Eff, Ty};
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

/// Why a node suspends: the call that makes it, for messages.
#[derive(Debug, Clone, PartialEq)]
pub struct Why {
    pub pos: Pos,
    /// What it calls: `yield_now`, `fetch`.
    pub what: Rc<str>,
}

#[derive(Debug, Clone)]
struct Node {
    parent: u32,
    /// It suspends by itself (a suspending built-in, or an annotation).
    suspends: Option<Why>,
    /// The effect parameters in its class: a top-level function's and
    /// which parameter.
    labels: BTreeSet<(Rc<str>, u32)>,
    /// It must not suspend, and why not.
    never: Option<Rc<str>>,
}

/// A call of a function of this input, whose effect is not known until
/// its body is checked: its effect parameters' nodes at the call, and the
/// node of its effect there.
#[derive(Clone)]
struct Pending {
    callee: Rc<str>,
    params: Vec<u32>,
    /// The callee's nodes that the call has copies of, and the copies:
    /// its own effect, and those of functions it gives back.
    outs: Vec<(u32, u32)>,
    pos: Pos,
}

/// A function of the input being checked: its effect parameters' nodes
/// (labelled), and its own effect's node.
#[derive(Clone)]
pub struct Provisional {
    pub params: Vec<u32>,
    pub own: u32,
}

/// What a top-level function's effect turned out to be.
#[derive(Debug, Clone, PartialEq)]
pub struct Solved {
    /// It suspends whatever it is passed: why.
    pub always: Option<Why>,
    /// The effect parameters that make it suspend.
    pub deps: Vec<u32>,
}

/// For each class root: why it suspends, if it does, and the labels
/// reaching it.
type Reached = Vec<(Option<Why>, BTreeSet<(Rc<str>, u32)>)>;

#[derive(Clone, Default)]
pub struct Effects {
    nodes: Vec<Node>,
    edges: Vec<(u32, u32, Why)>,
    edge_set: std::collections::HashSet<(u32, u32)>,
    pending: Vec<Pending>,
    pub provisional: HashMap<Rc<str>, Provisional>,
    /// Once [`solve`](Self::solve) ran: whether each class root suspends
    /// (and why), and the labels reaching it.
    solved: Option<Reached>,
}

impl Effects {
    /// Forget everything: a new input starts.
    pub fn clear(&mut self) {
        *self = Effects::default();
    }

    pub fn fresh(&mut self) -> u32 {
        let n = self.nodes.len() as u32;
        self.nodes.push(Node {
            parent: n,
            suspends: None,
            labels: BTreeSet::new(),
            never: None,
        });
        n
    }

    /// A node for effect parameter `index` of the top-level function `f`.
    pub fn labelled(&mut self, f: &Rc<str>, index: u32) -> u32 {
        let n = self.fresh();
        self.nodes[n as usize].labels.insert((f.clone(), index));
        n
    }

    /// Make sure node `n` exists: a checker that has not started an input
    /// has none yet.
    fn ensure(&mut self, n: u32) {
        while self.nodes.len() <= n as usize {
            self.fresh();
        }
    }

    pub fn find(&self, mut n: u32) -> u32 {
        if n as usize >= self.nodes.len() {
            return n;
        }
        while self.nodes[n as usize].parent != n {
            n = self.nodes[n as usize].parent;
        }
        n
    }

    /// The node `n` suspends by itself. (A node that must not finds out
    /// in [`solve`](Self::solve).)
    pub fn flag(&mut self, n: u32, why: Why) -> Result<(), String> {
        self.ensure(n);
        let root = self.find(n) as usize;
        if self.nodes[root].suspends.is_none() {
            self.nodes[root].suspends = Some(why);
        }
        Ok(())
    }

    /// The node `n` must never suspend, because `why`.
    pub fn pin_never(&mut self, n: u32, why: Rc<str>) -> Result<(), String> {
        self.ensure(n);
        let root = self.find(n) as usize;
        if self.nodes[root].never.is_none() {
            self.nodes[root].never = Some(why);
        }
        Ok(())
    }

    /// Whether `n` must never suspend: why, if so.
    pub fn pinned_never(&self, n: u32) -> Option<Rc<str>> {
        self.nodes
            .get(self.find(n) as usize)
            .and_then(|node| node.never.clone())
    }

    /// Merge the classes of `a` and `b`.
    pub fn union(&mut self, a: u32, b: u32) -> Result<(), String> {
        self.ensure(a.max(b));
        let (a, b) = (self.find(a), self.find(b));
        if a == b {
            return Ok(());
        }
        let node_b = self.nodes[b as usize].clone();
        self.nodes[b as usize].parent = a;
        let node_a = &mut self.nodes[a as usize];
        node_a.labels.extend(node_b.labels);
        if node_a.suspends.is_none() {
            node_a.suspends = node_b.suspends;
        }
        if node_a.never.is_none() {
            node_a.never = node_b.never;
        }
        Ok(())
    }

    /// Calling something of effect `from` makes `to` suspend if it does.
    pub fn edge(&mut self, from: u32, to: u32, why: Why) {
        self.ensure(from.max(to));
        if self.edge_set.insert((from, to)) {
            self.edges.push((from, to, why));
        }
    }

    /// A call of `callee`, a function of this input, at which its effect
    /// parameters are the nodes `params`, and nodes of its type are copied
    /// as `outs` (each of the callee's, and the call's copy): its own
    /// effect's, and those of the functions it gives back.
    pub fn pend(&mut self, callee: Rc<str>, params: Vec<u32>, outs: Vec<(u32, u32)>, pos: Pos) {
        self.pending.push(Pending {
            callee,
            params,
            outs,
            pos,
        });
    }

    /// Work out which classes suspend, to a fixed point: a call of a
    /// function of this input suspends if that function does (with the
    /// arguments it gets). Errors if a node that must never suspend does,
    /// with where the call that makes it is.
    pub fn solve(&mut self) -> Result<(), (String, Pos)> {
        loop {
            let reach = self.reach();
            let mut changed = false;
            let pending = std::mem::take(&mut self.pending);
            for p in &pending {
                let Some(prov) = self.provisional.get(&p.callee).cloned() else {
                    continue;
                };
                let why = Why {
                    pos: p.pos,
                    what: p.callee.clone(),
                };
                // The call's parameters: one that the function makes
                // suspend (passing it one that does) suspends at the call
                // too, and two of one class (one passed to the other) are
                // one class at the call too.
                for (i, &orig) in prov.params.iter().enumerate() {
                    let Some(&copy) = p.params.get(i) else { continue };
                    let root = self.find(copy) as usize;
                    // One it needs never to suspend: so at the call.
                    let never = self.nodes[self.find(orig) as usize].never.clone();
                    if let Some(never) = never
                        && self.nodes[root].never.is_none()
                    {
                        self.nodes[root].never = Some(never);
                    }
                    if reach[self.find(orig) as usize].0.is_some()
                        && reach[root].0.is_none()
                        && self.nodes[root].suspends.is_none()
                    {
                        self.nodes[root].suspends = Some(why.clone());
                        changed = true;
                    }
                    for (j, &other) in prov.params.iter().enumerate().skip(i + 1) {
                        if self.find(orig) == self.find(other)
                            && let Some(&copy2) = p.params.get(j)
                            && self.find(copy) != self.find(copy2)
                        {
                            self.union(copy, copy2).map_err(|e| (e, p.pos))?;
                            changed = true;
                        }
                    }
                }
                for &(orig, copy) in &p.outs {
                    let (always, labels) = &reach[self.find(orig) as usize];
                    let root = self.find(copy) as usize;
                    if always.is_some() && reach[root].0.is_none() && self.nodes[root].suspends.is_none() {
                        self.nodes[root].suspends = Some(why.clone());
                        changed = true;
                    }
                    for (f, i) in labels {
                        if *f == p.callee
                            && let Some(&param) = p.params.get(*i as usize)
                            && !self.edge_set.contains(&(param, copy))
                        {
                            self.edge(param, copy, why.clone());
                            changed = true;
                        }
                    }
                }
            }
            self.pending = pending;
            if !changed {
                self.solved = Some(reach);
                break;
            }
        }
        // Nodes that must never suspend.
        let reach = self.solved.as_ref().expect("solved");
        for (i, node) in self.nodes.iter().enumerate() {
            if node.parent != i as u32 {
                continue;
            }
            if let (Some(never), Some(why)) = (&node.never, &reach[i].0) {
                return Err((
                    format!(
                        "{never}, but it calls {} (line {}), which can suspend",
                        why.what, why.pos.line
                    ),
                    why.pos,
                ));
            }
        }
        Ok(())
    }

    /// For each class root: whether it suspends (and why: the call that
    /// makes it, the nearest first), and the labels reaching it, through
    /// its class and calls.
    fn reach(&self) -> Reached {
        let n = self.nodes.len();
        let mut out: Reached = (0..n)
            .map(|i| {
                let node = &self.nodes[i];
                (node.suspends.clone(), node.labels.clone())
            })
            .collect();
        let edges: Vec<(usize, usize, &Why)> = self
            .edges
            .iter()
            .map(|(a, b, why)| (self.find(*a) as usize, self.find(*b) as usize, why))
            .collect();
        loop {
            let mut changed = false;
            for &(a, b, why) in &edges {
                if a == b {
                    continue;
                }
                if out[a].0.is_some() && out[b].0.is_none() {
                    out[b].0 = Some(why.clone());
                    changed = true;
                }
                if !out[a].1.is_subset(&out[b].1) {
                    let labels = out[a].1.clone();
                    out[b].1.extend(labels);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        out
    }

    /// What a top-level function's effect turned out to be, once solved.
    pub fn solved_fn(&self, f: &str) -> Option<Solved> {
        let prov = self.provisional.get(f)?;
        let reach = self.solved.as_ref()?;
        let (always, labels) = &reach[self.find(prov.own) as usize];
        Some(Solved {
            always: always.clone(),
            deps: labels
                .iter()
                .filter(|(g, _)| **g == *f)
                .map(|(_, i)| *i)
                .collect(),
        })
    }

    /// The effect a node turned out to have, once solved: in terms of the
    /// effect parameters of the one function whose they are, or
    /// [`Eff::Suspends`] if they are of several (or `labels` is false: in a
    /// global's type, which no function's parameters can reach). Before
    /// solving, the node itself.
    pub fn zonk(&self, n: u32, labels: bool) -> Eff {
        let Some((suspends, found)) = self.solved.as_ref().and_then(|r| r.get(self.find(n) as usize)) else {
            return Eff::Node(self.find(n));
        };
        if suspends.is_some() {
            return Eff::Suspends;
        }
        let mut owners = found.iter().map(|(f, _)| f);
        match owners.next() {
            None => Eff::never(),
            Some(first) if labels && owners.all(|f| f == first) => {
                Eff::Params(found.iter().map(|(_, i)| *i).collect::<Vec<_>>().into())
            }
            Some(_) => Eff::Suspends,
        }
    }

    /// [`Effects::zonk`] for a node of `owner`'s type: in terms of its
    /// effect parameters, or [`Eff::Suspends`] if another function's
    /// reach it too.
    pub fn zonk_for(&self, n: u32, owner: &str) -> Eff {
        match self.zonk(n, true) {
            Eff::Params(ps) if !ps.is_empty() => {
                let (_, found) = &self.solved.as_ref().expect("solved")[self.find(n) as usize];
                match found.iter().all(|(f, _)| **f == *owner) {
                    true => Eff::Params(ps),
                    false => Eff::Suspends,
                }
            }
            eff => eff,
        }
    }

    /// Once solved: whether `n` can suspend in some call of the function
    /// whose code it is in (it suspends, or an effect parameter reaches it).
    pub fn may_suspend(&self, n: u32) -> bool {
        !self.zonk(n, false).is_never()
    }

    /// Whether `n` is known to suspend now, before solving: flagged, or
    /// reached from a flagged node.
    pub fn why(&self, n: u32) -> Option<Why> {
        let root = self.find(n) as usize;
        if let Some(reach) = &self.solved {
            return reach.get(root).and_then(|r| r.0.clone());
        }
        self.nodes.get(root).and_then(|n| n.suspends.clone())
    }
}

/// `ty` with every effect node replaced as [`Effects::zonk`] says.
pub fn zonk_effects(effects: &Effects, ty: &Ty, labels: bool) -> Ty {
    match ty {
        Ty::List(item) => Ty::list(zonk_effects(effects, item, labels)),
        Ty::Iter(item, eff) => Ty::iter_eff(
            zonk_effects(effects, item, labels),
            match eff {
                Eff::Node(n) => effects.zonk(*n, labels),
                eff => eff.clone(),
            },
        ),
        Ty::Cursor(item) => Ty::Cursor(Rc::new(zonk_effects(effects, item, labels))),
        Ty::Tuple(parts) => Ty::Tuple(parts.iter().map(|p| zonk_effects(effects, p, labels)).collect()),
        Ty::Fn(params, ret, eff) => Ty::func_eff(
            params.iter().map(|p| zonk_effects(effects, p, labels)).collect(),
            zonk_effects(effects, ret, labels),
            match eff {
                Eff::Node(n) => effects.zonk(*n, labels),
                eff => eff.clone(),
            },
        ),
        Ty::Named(name, args) => Ty::Named(
            name.clone(),
            args.iter().map(|a| zonk_effects(effects, a, labels)).collect(),
        ),
        ty => ty.clone(),
    }
}
