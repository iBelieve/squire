//! Lists held in locals: `var w = [u32(0)].repeat(64)`, read and set only
//! at numbers the compiler knows (`w[t - 2]`, in the code a `comptime for`
//! gives each round), is 64 locals, not a list.
//!
//! An item of a list costs far more to reach than a local (its bounds, its
//! sharing, the heap's checks), and the standard's way to write a hash, a
//! cipher or a checksum keeps a few words in a small list. A list held in
//! locals is never made: what reads or sets an item is a local's get or
//! set. The program does the same: every index is known to be in it, so
//! no index check could fail, and no other code sees the list.
//!
//! A list goes in locals if it is a `var` of a top-level function made by
//! `repeat` with a known size or by a list literal, and the function names it only to read or
//! set an item at a known index, never in a function inside it, and
//! defines no other name like it. The function cannot suspend, and the
//! items are numbers or Bools: [`super::func`] checks those as it compiles
//! the `var`, and makes a list as ever if not.

use super::resolve::key;
use crate::ast::{BinOp, Block, Expr, FnDef, Mutable, Node, StmtKind, Target, walk};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// The most items of a list held in locals.
pub const MOST: u64 = 256;

/// The `var` statements in `fns` whose lists go in locals, by their site
/// ([`key`] of their statement), and the size of each.
pub fn split<'a>(fns: impl IntoIterator<Item = &'a FnDef>) -> HashMap<usize, u32> {
    let mut all = HashMap::new();
    for def in fns {
        all.extend(in_function(&def.body));
    }
    all
}

/// What a name of the function does with a list.
#[derive(Default)]
struct Uses {
    /// Its `var` sites, and the size of what each makes, if known.
    sites: Vec<(usize, Option<u64>)>,
    /// How many times the code names it (outside functions in it).
    named: usize,
    /// How many of those read or set an item: the index of each, if known.
    items: Vec<Option<i64>>,
    /// Whether the code sets it, or a function in the code names it.
    other: bool,
}

fn in_function(body: &Block) -> HashMap<usize, u32> {
    let mut uses: HashMap<Rc<str>, Uses> = HashMap::new();
    walk(body, false, &mut |node, _| match node {
        Node::Stmt(kind @ StmtKind::Let(name, _, value, Mutable(true))) => {
            uses.entry(name.clone())
                .or_default()
                .sites
                .push((key(kind), size(&value.node)));
        }
        Node::Stmt(StmtKind::Assign(Target::Var(name), ..)) => {
            uses.entry(name.clone()).or_default().other = true
        }
        Node::Stmt(StmtKind::Assign(Target::Index(list, index), ..)) => {
            if let Expr::Var(name) = &list.node {
                uses.entry(name.clone())
                    .or_default()
                    .items
                    .push(known(&index.node));
            }
        }
        Node::Expr(e) => match e {
            Expr::Var(name) => uses.entry(name.clone()).or_default().named += 1,
            Expr::Index(list, index) => {
                if let Expr::Var(name) = &list.node {
                    uses.entry(name.clone())
                        .or_default()
                        .items
                        .push(known(&index.node));
                }
            }
            _ => {}
        },
        _ => {}
    });
    // A name that a function inside names is seen more times with them, and
    // one may set it.
    let mut inside: HashMap<Rc<str>, usize> = HashMap::new();
    let mut set = HashSet::new();
    walk(body, true, &mut |node, _| match node {
        Node::Expr(Expr::Var(name)) => *inside.entry(name.clone()).or_default() += 1,
        Node::Stmt(StmtKind::Assign(Target::Var(name), ..)) => {
            set.insert(name.clone());
        }
        _ => {}
    });
    let mut split = HashMap::new();
    let mut seen = HashSet::new();
    for (name, uses) in uses {
        let [(site, Some(size))] = uses.sites[..] else {
            continue;
        };
        let fits = |index: &Option<i64>| index.is_some_and(|i| i >= 0 && (i as u64) < size);
        if !uses.other
            && !set.contains(&name)
            && uses.named == uses.items.len()
            && inside.get(&name) == Some(&uses.named)
            && uses.items.iter().all(fits)
            && seen.insert(site)
        {
            split.insert(site, size as u32);
        }
    }
    split
}

/// How many items the code makes a list of, if it is `[item].repeat(n)`
/// with a known `n`, or a list literal.
fn size(e: &Expr) -> Option<u64> {
    if let Expr::List(items, _) = e {
        let n = items.len() as u64;
        return (n > 0 && n <= MOST).then_some(n);
    }
    let Expr::Method(base, name, args, _) = e else {
        return None;
    };
    let Expr::List(items, _) = &base.node else {
        return None;
    };
    if &**name != "repeat" || items.len() != 1 || args.given.len() != 1 {
        return None;
    }
    let n = known(&args.given[0].node)?;
    (n > 0 && n as u64 <= MOST).then_some(n as u64)
}

/// The Int that `e` always is, if it is a number, `int(n)` of one, or a
/// sum, difference or product of those: an index in a `comptime for`'s
/// code is `int(16) - 2`.
pub fn known(e: &Expr) -> Option<i64> {
    match e {
        Expr::Int(n, _) => i64::try_from(*n).ok(),
        Expr::Call(callee, args, _)
            if args.given.len() == 1 && matches!(&callee.node, Expr::Var(f) if &**f == "int") =>
        {
            known(&args.given[0].node)
        }
        Expr::Binary(op, a, b) => {
            let (a, b) = (known(&a.node)?, known(&b.node)?);
            match op {
                BinOp::Add => a.checked_add(b),
                BinOp::Sub => a.checked_sub(b),
                BinOp::Mul => a.checked_mul(b),
                _ => None,
            }
        }
        _ => None,
    }
}
