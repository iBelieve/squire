//! What code is using stays as it was, whatever other code does meanwhile:
//! a call it makes, or another task while it waits.
//!
//! - A resource lent to a call, a match or a loop, from a global, a field or
//!   an item, may be replaced or taken out there. Its drop then waits until
//!   nothing uses it ([`Interp::lend`]).
//! - A list a loop walks cannot change, by the loop's own task: that fails.
//!   When another task changes it as the loop waits, the loop goes on with
//!   the items as they were ([`Interp::walk`]).

use super::{Eval, Flow, Interp};
use crate::value::{List, Value};
use std::cell::RefCell;
use std::rc::Rc;

/// What a list that cannot change says when something tries.
const WALKED: &str = "the list cannot change while a loop walks it";

/// The resources, and lists of them, that something uses now: it counts
/// each while it lasts.
#[derive(Default)]
pub struct Lent(Vec<Value>);

/// What a call uses, or an Iter's code, until it is done.
#[derive(Default)]
pub struct Made {
    /// The resources made just for it, to drop then.
    pub(super) temps: Vec<Value>,
    /// Those lent from where they stay.
    pub(super) lent: Lent,
}

/// The count of how often `value`, a resource or a list of them, is lent.
fn count(value: &Value) -> &std::cell::Cell<u32> {
    match value {
        Value::Object(object) => &object.lent,
        Value::List(list) => &list.lent,
        _ => unreachable!("only resources and lists of them are lent"),
    }
}

/// Whether something uses `value`, a resource or a list of them.
pub(super) fn is_used(value: &Value) -> bool {
    match value {
        Value::Object(object) => object.lent.get() > 0,
        Value::List(list) => list.lent.get() > 0 || list.walkers.get() > 0,
        _ => false,
    }
}

impl Lent {
    /// Add the resources `value` is or has in it. Not those in a resource's
    /// fields or a list's items: what uses one of those lends it itself.
    fn add(&mut self, value: &Value) {
        let mut stack = vec![value.clone()];
        while let Some(value) = stack.pop() {
            match &value {
                Value::Object(_) | Value::List(_) if value.holds_resource() => {
                    let count = count(&value);
                    count.set(count.get() + 1);
                    self.0.push(value);
                }
                Value::Case(_, Some(held)) if held.holds_resource() => stack.push(held.value().clone()),
                Value::Record(record) if record.owns => {
                    stack.extend(record.fields.iter().map(|(_, value)| value.clone()));
                }
                Value::Tuple(tuple) if tuple.owns => stack.extend(tuple.parts.iter().cloned()),
                _ => {}
            }
        }
    }

    /// Lend what `other` does too.
    pub(super) fn join(&mut self, mut other: Lent) {
        self.0.append(&mut other.0);
    }
}

impl Drop for Lent {
    fn drop(&mut self) {
        for value in &self.0 {
            let count = count(value);
            count.set(count.get() - 1);
        }
    }
}

/// A loop walking a list.
pub(super) struct Walk {
    list: Rc<List>,
    /// The call of a module's export it is in, and its task there.
    call: u64,
    task: usize,
    /// The items as they were, once another task changed the list, and the
    /// resources among them.
    was: RefCell<Option<(Rc<Vec<Value>>, Lent)>>,
}

/// Keeps a [`Walk`] noted until its loop ends, however that ends.
pub(super) struct Walking<'a> {
    interp: &'a Interp,
    walk: Rc<Walk>,
}

impl Walking<'_> {
    /// Item `i` of the list.
    pub(super) fn item(&self, i: usize) -> Value {
        match &*self.walk.was.borrow() {
            Some((items, _)) => items[i].clone(),
            None => self.walk.list.borrow()[i].clone(),
        }
    }
}

impl Drop for Walking<'_> {
    fn drop(&mut self) {
        let mut walks = self.interp.walks.borrow_mut();
        let at = walks.iter().rposition(|walk| Rc::ptr_eq(walk, &self.walk));
        walks.remove(at.expect("a walk is noted until it ends"));
        drop(walks);
        let walkers = &self.walk.list.walkers;
        walkers.set(walkers.get() - 1);
        self.walk.was.take();
    }
}

impl Interp {
    /// Note that something uses `value` until [`Interp::give_back`]: the
    /// resources in it do not drop meanwhile.
    pub(super) fn lend(&self, value: &Value) -> Lent {
        let mut lent = Lent::default();
        lent.add(value);
        lent
    }

    /// What used `lent` is done, with `result`: drop what waited for that.
    pub(super) fn give_back(&self, lent: Lent, result: Eval) -> Eval {
        drop(lent);
        // Nothing drops once the program failed.
        if matches!(result, Err(Flow::Error(_))) {
            return result;
        }
        self.drop_unused().and(result)
    }

    /// Drop what waited until nothing used it, and that is so now.
    pub(super) fn drop_unused(&self) -> Result<(), Flow> {
        if self.unowned.borrow().is_empty() {
            return Ok(());
        }
        let mut first = Ok(());
        // One still in use waits again.
        for value in self.unowned.take() {
            let dropped = self.drop_value(value);
            if first.is_ok() {
                first = dropped;
            }
        }
        first
    }

    /// Whether `value`, whose owner is done with it, is a resource (or a
    /// list of them) still in use: then it drops once it is not.
    pub(super) fn drops_later(&self, value: &Value) -> bool {
        let used = is_used(value);
        if used {
            self.unowned.borrow_mut().push(value.clone());
        }
        used
    }

    /// Note that a loop walks `list`.
    pub(super) fn walk(&self, list: Rc<List>) -> Walking<'_> {
        list.walkers.set(list.walkers.get() + 1);
        let tasks = self.tasks.borrow();
        let walk = Rc::new(Walk {
            list,
            call: tasks.call,
            task: tasks.current,
            was: RefCell::default(),
        });
        self.walks.borrow_mut().push(walk.clone());
        Walking { interp: self, walk }
    }

    /// Before `list` changes: fail if a loop of the running task walks it
    /// (or one of a task that waits for this one), and leave the loops of
    /// others the items as they are.
    pub fn changeable(&self, list: &List) -> Result<(), String> {
        match self.leave_walks(list) {
            0 => Ok(()),
            _ => Err(WALKED.into()),
        }
    }

    /// Leave the loops of other tasks that walk `list` its items as they
    /// are, and give how many of this one's walk it.
    pub(super) fn leave_walks(&self, list: &List) -> u32 {
        if list.walkers.get() == 0 {
            return 0;
        }
        let tasks = self.tasks.borrow();
        let mut ours = 0;
        for walk in self.walks.borrow().iter() {
            if !std::ptr::eq(&*walk.list, list) {
                continue;
            }
            if walk.call == tasks.call && tasks.within(tasks.current, walk.task) {
                ours += 1;
                continue;
            }
            let mut was = walk.was.borrow_mut();
            if was.is_some() {
                continue;
            }
            let items = list.borrow().clone();
            let mut lent = Lent::default();
            if list.owns {
                items.iter().for_each(|item| lent.add(item));
            }
            *was = Some((items, lent));
        }
        ours
    }
}
