//! Labels on data, per instance: the planning doc's component-level taint
//! (the taint and grants milestone).
//!
//! Every instance has a [`Taint`]: the labels of the data it has seen,
//! such as `user:contacts`. Labels only grow, for as long as the instance
//! lives (restarts included, since a fresh instance may be handed what the
//! old one learned). Kernel links move them with the data:
//!
//! - A call carries the caller's data to the callee. An ordinary callee
//!   must already hold every label the caller holds, or the call is
//!   refused: a tainted instance has no untainted peers, so its data stays
//!   among instances that hold it already.
//! - A return carries the callee's data back: the caller takes on the
//!   callee's labels, whether the call worked or not (an error message is
//!   data too).
//!
//! A **trusted** instance (`trusted` in init's graph: the store, egress,
//! the shell) is trusted with labeled data: it keeps labels per object
//! instead of per instance, so it never takes any on. While it serves a
//! call, its [`Taint::caller`] is whoever called it, so that it can label
//! what the caller writes and taint the caller with what it reads (the
//! kernel's `squire:taint/caller` interface).
//!
//! Instances that are not linked through the kernel (the kernel itself,
//! init) are not callers: a trusted instance serving them sees no caller.

use alloc::collections::BTreeSet;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;

/// The most labels one instance holds. Past it, it holds every label
/// there is (see [`Labels::All`]): labels can never be dropped, and a set
/// that grew without bound would grow the kernel's heap.
pub const MAX_LABELS: usize = 32;

/// The longest a label can be.
pub const MAX_LABEL: usize = 64;

/// What [`Taint::labels`] shows for an instance that holds every label.
pub const ALL: &str = "*";

/// Whether `label` is a label: 1 to [`MAX_LABEL`] lowercase letters,
/// digits and `: . _ -`, starting with a letter. (So no spaces: the shell
/// and init's graph split on them.)
pub fn valid_label(label: &str) -> bool {
    label.len() <= MAX_LABEL
        && label.starts_with(|c: char| c.is_ascii_lowercase())
        && label
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, ':' | '.' | '_' | '-'))
}

/// A set of labels.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Labels {
    /// No labels.
    #[default]
    Empty,
    /// These ones.
    Set(BTreeSet<String>),
    /// Every label there is: an instance that took on more than
    /// [`MAX_LABELS`]. Nothing releases it.
    All,
}

impl Labels {
    /// The set of `labels`, or an error naming one that is not a label.
    pub fn of<I: IntoIterator<Item = S>, S: AsRef<str>>(labels: I) -> Result<Labels, String> {
        let mut set = Labels::Empty;
        for label in labels {
            let label = label.as_ref();
            if !valid_label(label) {
                return Err(alloc::format!("{label:?} is not a label"));
            }
            set.add(label);
        }
        Ok(set)
    }

    /// Add `label`, a valid label.
    fn add(&mut self, label: &str) {
        match self {
            Labels::All => {}
            Labels::Empty => {
                let mut set = BTreeSet::new();
                set.insert(label.to_string());
                *self = Labels::Set(set);
            }
            Labels::Set(set) => {
                if set.len() >= MAX_LABELS && !set.contains(label) {
                    *self = Labels::All;
                } else {
                    set.insert(label.to_string());
                }
            }
        }
    }

    /// Add every label in `other`.
    pub fn add_all(&mut self, other: &Labels) {
        match other {
            Labels::Empty => {}
            Labels::All => *self = Labels::All,
            Labels::Set(set) => set.iter().for_each(|label| self.add(label)),
        }
    }

    /// Whether it has no labels.
    pub fn is_empty(&self) -> bool {
        matches!(self, Labels::Empty)
    }

    /// The labels in it that `other` lacks: what would leak if data with
    /// these labels went where `other`'s may go.
    pub fn missing_in(&self, other: &Labels) -> Vec<String> {
        match (self, other) {
            (Labels::Empty, _) | (_, Labels::All) => Vec::new(),
            (Labels::All, _) => alloc::vec![ALL.into()],
            (Labels::Set(set), Labels::Empty) => set.iter().cloned().collect(),
            (Labels::Set(set), Labels::Set(theirs)) => set.difference(theirs).cloned().collect(),
        }
    }

    /// Its labels, in order ([`ALL`] alone for every label).
    pub fn to_vec(&self) -> Vec<String> {
        match self {
            Labels::Empty => Vec::new(),
            Labels::Set(set) => set.iter().cloned().collect(),
            Labels::All => alloc::vec![ALL.into()],
        }
    }
}

impl fmt::Display for Labels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Labels::Empty => f.write_str("no labels"),
            Labels::All => f.write_str("every label"),
            Labels::Set(set) => {
                for (i, label) in set.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    f.write_str(label)?;
                }
                Ok(())
            }
        }
    }
}

/// One instance's labels, shared by its store data, its [`crate::Callee`],
/// and the kernel links of its callers.
pub struct Taint {
    name: String,
    trusted: bool,
    labels: spin::Mutex<Labels>,
    /// While a trusted instance serves a call through a kernel link: who
    /// called it.
    caller: spin::Mutex<Option<Arc<Taint>>>,
}

impl Taint {
    /// The labels of the instance `name`, which holds none yet; `trusted`
    /// if it is trusted with labeled data.
    pub fn new(name: &str, trusted: bool) -> Arc<Taint> {
        Arc::new(Taint {
            name: name.into(),
            trusted,
            labels: spin::Mutex::new(Labels::Empty),
            caller: spin::Mutex::new(None),
        })
    }

    /// The instance's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether it is trusted with labeled data: then it holds no labels.
    pub fn trusted(&self) -> bool {
        self.trusted
    }

    /// The labels it holds now.
    pub fn labels(&self) -> Labels {
        self.labels.lock().clone()
    }

    /// Taint it with `labels`. A trusted instance takes on none.
    pub fn add(&self, labels: &Labels) {
        if !self.trusted {
            self.labels.lock().add_all(labels);
        }
    }

    /// Who is calling it through a kernel link now, if it is trusted and
    /// serving such a call.
    pub fn caller(&self) -> Option<Arc<Taint>> {
        self.caller.lock().clone()
    }

    /// Why `self` may not call `callee`, if it may not: it holds labels
    /// that an ordinary callee lacks.
    pub fn refusal(&self, callee: &Taint) -> Option<String> {
        if callee.trusted {
            return None;
        }
        let missing = self.labels.lock().missing_in(&callee.labels.lock());
        if missing.is_empty() {
            return None;
        }
        Some(alloc::format!(
            "{} holds data labeled {}, which {} may not see",
            self.name,
            missing.join(", "),
            callee.name
        ))
    }

    /// `caller` calls `callee` now: set the callee's caller, if it is
    /// trusted, until the returned guard goes (when the call is over, or
    /// is dropped halfway).
    pub(crate) fn serving(callee: &Arc<Taint>, caller: &Arc<Taint>) -> Serving {
        if callee.trusted {
            *callee.caller.lock() = Some(caller.clone());
        }
        Serving {
            callee: callee.clone(),
            caller: caller.clone(),
        }
    }
}

/// A call from one instance to another through a kernel link, in
/// progress (see [`Taint::serving`]). When it goes, the call's data has
/// come back: the caller takes on the callee's labels, and a trusted
/// callee forgets its caller.
pub(crate) struct Serving {
    callee: Arc<Taint>,
    caller: Arc<Taint>,
}

impl Drop for Serving {
    fn drop(&mut self) {
        if self.callee.trusted {
            *self.callee.caller.lock() = None;
        } else {
            let labels = self.callee.labels();
            self.caller.add(&labels);
        }
    }
}

impl fmt::Debug for Taint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Taint")
            .field("name", &self.name)
            .field("trusted", &self.trusted)
            .field("labels", &self.labels())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(names: &[&str]) -> Labels {
        Labels::of(names).unwrap()
    }

    #[test]
    fn labels_are_plain_lowercase_words() {
        assert!(valid_label("user:contacts"));
        assert!(valid_label("secret:github-token"));
        assert!(valid_label("private"));
        assert!(!valid_label(""));
        assert!(!valid_label("User"));
        assert!(!valid_label("a b"));
        assert!(!valid_label(":x"));
        assert!(!valid_label("*"));
        assert!(!valid_label(&"a".repeat(MAX_LABEL + 1)));
        assert!(Labels::of(["ok", "Not ok"]).is_err());
    }

    #[test]
    fn missing_labels_are_what_would_leak() {
        let some = labels(&["a", "b"]);
        assert_eq!(some.missing_in(&labels(&["a"])), ["b"]);
        assert_eq!(some.missing_in(&labels(&["a", "b", "c"])), Vec::<String>::new());
        assert_eq!(some.missing_in(&Labels::Empty), ["a", "b"]);
        assert_eq!(some.missing_in(&Labels::All), Vec::<String>::new());
        assert_eq!(Labels::Empty.missing_in(&Labels::Empty), Vec::<String>::new());
        assert_eq!(Labels::All.missing_in(&some), [ALL]);
    }

    #[test]
    fn too_many_labels_become_every_label() {
        let mut set = Labels::Empty;
        for i in 0..MAX_LABELS {
            set.add(&alloc::format!("l{i}"));
        }
        assert!(matches!(set, Labels::Set(_)));
        // One it has already changes nothing.
        set.add("l0");
        assert!(matches!(set, Labels::Set(_)));
        set.add("one-more");
        assert_eq!(set, Labels::All);
        assert_eq!(set.to_vec(), [ALL]);
        set.add_all(&labels(&["x"]));
        assert_eq!(set, Labels::All);
    }

    #[test]
    fn a_tainted_caller_may_not_call_an_untainted_callee() {
        let caller = Taint::new("contacts", false);
        let callee = Taint::new("helper", false);
        assert_eq!(caller.refusal(&callee), None);
        caller.add(&labels(&["user:contacts"]));
        assert_eq!(
            caller.refusal(&callee).as_deref(),
            Some("contacts holds data labeled user:contacts, which helper may not see")
        );
        // A callee that holds the label already may see more of it.
        callee.add(&labels(&["user:contacts", "other"]));
        assert_eq!(caller.refusal(&callee), None);
        // And a trusted one always may.
        let store = Taint::new("store", true);
        assert_eq!(caller.refusal(&store), None);
    }

    #[test]
    fn a_caller_takes_on_its_callees_labels() {
        let caller = Taint::new("app", false);
        let callee = Taint::new("helper", false);
        callee.add(&labels(&["user:health"]));
        drop(Taint::serving(&callee, &caller));
        assert_eq!(caller.labels(), labels(&["user:health"]));
        assert!(callee.caller().is_none());
    }

    #[test]
    fn a_trusted_instance_sees_its_caller_and_takes_on_nothing() {
        let caller = Taint::new("app", false);
        let store = Taint::new("store", true);
        store.add(&labels(&["x"]));
        assert!(store.labels().is_empty());
        let serving = Taint::serving(&store, &caller);
        let seen = store.caller().unwrap();
        assert_eq!(seen.name(), "app");
        // The store taints its caller with what it read.
        seen.add(&labels(&["user:contacts"]));
        drop(serving);
        assert!(store.caller().is_none());
        assert_eq!(caller.labels(), labels(&["user:contacts"]));
        // A trusted caller takes on nothing from an ordinary callee.
        let shell = Taint::new("shell", true);
        drop(Taint::serving(&caller, &shell));
        assert!(shell.labels().is_empty());
    }
}
