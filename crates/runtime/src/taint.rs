//! Labels, grants and the audit log: the kernel's side of the taint and
//! grants milestone (`squire:taint` in `wit/taint.wit`).
//!
//! Every instance has labels ([`squire_link::Taint`]), which kernel links
//! move with the data they carry. This module serves the interfaces around
//! them:
//!
//! - `caller`, for instances init's graph trusts with labeled data (the
//!   store): who is calling, with which labels, and tainting it with what
//!   it is handed.
//! - `release`, for egress: whether the user's grants let its caller's
//!   labels go to a host. Every answer lands in the audit log.
//! - `grants`, for the shell and init: the user's grants, and the audit
//!   log.
//!
//! A grant releases one label to one host for one instance, by name: a
//! name is unique among the instances alive, and only init and the shell's
//! launcher name instances. Grants last for one release or for the
//! session (until the machine restarts); none outlives a reboot yet.

use crate::capabilities::squire::taint::{caller, grants, release};
use crate::instances::Context;
use crate::{Guest, log};
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use squire_link::{Labels, Taint};
use wasmtime::{Result, format_err};

/// The most grants in force at once.
pub const MAX_GRANTS: usize = 64;

/// How many entries the audit log keeps: the newest.
pub const AUDIT_ENTRIES: usize = 256;

/// The longest host name.
const MAX_HOST: usize = 253;

/// Whether `host` is a host name (or an IPv4 address): lowercase letters,
/// digits, `-` and `.`, in labels of at most 63.
pub(crate) fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= MAX_HOST
        && host.split('.').all(|part| {
            !part.is_empty()
                && part.len() <= 63
                && part
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
}

/// One grant.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Grant {
    pub id: u32,
    pub app: String,
    pub label: String,
    pub host: String,
    pub once: bool,
}

/// One entry of the audit log.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Entry {
    pub time: u64,
    pub app: String,
    pub labels: Vec<String>,
    pub host: String,
    pub released: bool,
}

/// The grants in force, and the audit log.
#[derive(Default)]
pub(crate) struct Book {
    grants: Vec<Grant>,
    next: u32,
    audit: VecDeque<Entry>,
}

impl Book {
    /// Release `label` to `host` for `app`, once or for the session.
    pub fn give(&mut self, app: &str, label: &str, host: &str, once: bool) -> Result<u32, String> {
        if !squire_link::taint::valid_label(label) {
            return Err(format!("{label:?} is not a label"));
        }
        if !valid_host(host) {
            return Err(format!("{host:?} is not a host name"));
        }
        if !crate::instances::valid_name(app) {
            return Err(format!("{app:?} cannot name an instance"));
        }
        if self.grants.len() >= MAX_GRANTS {
            return Err(format!("too many grants (at most {MAX_GRANTS})"));
        }
        self.next += 1;
        self.grants.push(Grant {
            id: self.next,
            app: app.into(),
            label: label.into(),
            host: host.into(),
            once,
        });
        Ok(self.next)
    }

    /// Take back the grant `id`.
    pub fn revoke(&mut self, id: u32) -> Result<(), String> {
        let before = self.grants.len();
        self.grants.retain(|g| g.id != id);
        if self.grants.len() == before {
            return Err(format!("there is no grant {id}"));
        }
        Ok(())
    }

    /// The grants in force.
    pub fn grants(&self) -> &[Grant] {
        &self.grants
    }

    /// The audit log, oldest first.
    pub fn audit(&self) -> impl Iterator<Item = &Entry> {
        self.audit.iter()
    }

    /// May `app`, holding `labels`, send data to `host` at `time`? Returns
    /// the labels released, using up the grants for once it needs (a grant
    /// for the session first), or an error naming the labels no grant
    /// releases. Logs the answer, unless `app` holds no labels.
    pub fn release(
        &mut self,
        app: &str,
        labels: &Labels,
        host: &str,
        time: u64,
    ) -> Result<Vec<String>, String> {
        let wanted = labels.to_vec();
        if wanted.is_empty() {
            return Ok(wanted);
        }
        let mut missing = Vec::new();
        let mut once = Vec::new();
        if *labels == Labels::All {
            missing.push(squire_link::taint::ALL.to_string());
        } else {
            for label in &wanted {
                let grants = || {
                    self.grants
                        .iter()
                        .filter(|g| g.app == app && g.label == *label && g.host == host)
                };
                if grants().any(|g| !g.once) {
                    continue;
                }
                match grants().next() {
                    Some(grant) => once.push(grant.id),
                    None => missing.push(label.clone()),
                }
            }
        }
        let released = missing.is_empty();
        if released {
            self.grants.retain(|g| !once.contains(&g.id));
        }
        if self.audit.len() >= AUDIT_ENTRIES {
            self.audit.pop_front();
        }
        self.audit.push_back(Entry {
            time,
            app: app.into(),
            labels: wanted.clone(),
            host: host.into(),
            released,
        });
        if released {
            Ok(wanted)
        } else {
            Err(format!(
                "{app} holds data labeled {}, which no grant releases to {host}",
                missing.join(", ")
            ))
        }
    }
}

impl Guest {
    /// The kernel's grants and the instances they name, for an instance
    /// linked to `release` or `grants`.
    fn book(&self) -> Result<&Arc<Context>> {
        self.context
            .as_ref()
            .ok_or_else(|| format_err!("{} has no grants to look at", self.name))
    }

    /// Who calls this instance now, if it is trusted and serving a call.
    fn caller(&self) -> Option<Arc<Taint>> {
        self.taint.caller()
    }
}

impl caller::Host for Guest {
    fn name(&mut self) -> Result<Option<String>> {
        Ok(self.caller().map(|c| c.name().into()))
    }

    fn labels(&mut self) -> Result<Vec<String>> {
        Ok(self.caller().map(|c| c.labels().to_vec()).unwrap_or_default())
    }

    fn taint(&mut self, labels: Vec<String>) -> Result<Result<(), String>> {
        let labels = match Labels::of(&labels) {
            Ok(labels) => labels,
            Err(e) => return Ok(Err(e)),
        };
        if let Some(caller) = self.caller() {
            caller.add(&labels);
        }
        Ok(Ok(()))
    }
}

impl release::Host for Guest {
    fn release(&mut self, host: String) -> Result<Result<Vec<String>, String>> {
        let Some(caller) = self.caller() else {
            return Ok(Ok(Vec::new()));
        };
        let labels = caller.labels();
        if labels.is_empty() {
            return Ok(Ok(Vec::new()));
        }
        let context = self.book()?;
        let platform = context.platform;
        let host = host.to_ascii_lowercase();
        let answer = context
            .book
            .lock()
            .release(caller.name(), &labels, &host, platform.unix_time());
        match &answer {
            Ok(_) => log!(
                platform,
                "taint: released {labels} to {host} for {}",
                caller.name()
            ),
            Err(e) => log!(platform, "taint: refused: {e}"),
        }
        Ok(answer)
    }
}

impl grants::Host for Guest {
    fn give(
        &mut self,
        app: String,
        label: String,
        host: String,
        duration: grants::Duration,
    ) -> Result<Result<u32, String>> {
        let once = matches!(duration, grants::Duration::Once);
        let context = self.book()?;
        let given = context
            .book
            .lock()
            .give(&app, &label, &host.to_ascii_lowercase(), once);
        if given.is_ok() {
            let how = if once { "once" } else { "for the session" };
            log!(
                context.platform,
                "taint: {} granted {label} to {host} for {app}, {how}",
                self.name
            );
        }
        Ok(given)
    }

    fn revoke(&mut self, id: u32) -> Result<Result<(), String>> {
        Ok(self.book()?.book.lock().revoke(id))
    }

    fn current(&mut self) -> Result<Vec<grants::Grant>> {
        let context = self.book()?;
        let book = context.book.lock();
        Ok(book
            .grants()
            .iter()
            .map(|g| grants::Grant {
                id: g.id,
                app: g.app.clone(),
                label: g.label.clone(),
                host: g.host.clone(),
                duration: if g.once {
                    grants::Duration::Once
                } else {
                    grants::Duration::Session
                },
            })
            .collect())
    }

    fn audit(&mut self) -> Result<Vec<grants::Entry>> {
        let context = self.book()?;
        let book = context.book.lock();
        Ok(book
            .audit()
            .map(|e| grants::Entry {
                time: e.time,
                app: e.app.clone(),
                labels: e.labels.clone(),
                host: e.host.clone(),
                released: e.released,
            })
            .collect())
    }

    fn labels(&mut self, app: String) -> Result<Result<(Vec<String>, bool), String>> {
        Ok(match self.book()?.taint(&app) {
            Some(taint) => Ok((taint.labels().to_vec(), taint.trusted())),
            None => Err(format!("there is no instance called {app}")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(names: &[&str]) -> Labels {
        Labels::of(names).unwrap()
    }

    #[test]
    fn untainted_data_needs_no_grant_and_is_not_logged() {
        let mut book = Book::default();
        assert_eq!(book.release("app", &Labels::Empty, "a.test", 1), Ok(Vec::new()));
        assert_eq!(book.audit().count(), 0);
    }

    #[test]
    fn a_grant_releases_one_label_to_one_host_for_one_app() {
        let mut book = Book::default();
        book.give("contacts", "user:contacts", "a.test", false).unwrap();
        let held = labels(&["user:contacts"]);
        assert_eq!(
            book.release("contacts", &held, "a.test", 5),
            Ok(alloc::vec!["user:contacts".into()])
        );
        // Again: it lasts the session.
        assert!(book.release("contacts", &held, "a.test", 6).is_ok());
        // Not to another host, nor for another app, nor another label.
        assert_eq!(
            book.release("contacts", &held, "b.test", 7),
            Err("contacts holds data labeled user:contacts, which no grant releases to b.test".into())
        );
        assert!(book.release("other", &held, "a.test", 8).is_err());
        let more = labels(&["user:contacts", "user:health"]);
        assert_eq!(
            book.release("contacts", &more, "a.test", 9),
            Err("contacts holds data labeled user:health, which no grant releases to a.test".into())
        );
        let log: Vec<(u64, bool)> = book.audit().map(|e| (e.time, e.released)).collect();
        assert_eq!(log, [(5, true), (6, true), (7, false), (8, false), (9, false)]);
        assert_eq!(
            book.audit().last().unwrap().labels,
            ["user:contacts", "user:health"]
        );
    }

    #[test]
    fn a_grant_for_once_is_used_up() {
        let mut book = Book::default();
        book.give("app", "private", "a.test", true).unwrap();
        let held = labels(&["private"]);
        assert!(book.release("app", &held, "a.test", 1).is_ok());
        assert!(book.release("app", &held, "a.test", 2).is_err());
        assert!(book.grants().is_empty());
    }

    #[test]
    fn a_refusal_uses_up_nothing() {
        let mut book = Book::default();
        book.give("app", "a", "h.test", true).unwrap();
        assert!(book.release("app", &labels(&["a", "b"]), "h.test", 1).is_err());
        assert_eq!(book.grants().len(), 1);
    }

    #[test]
    fn a_session_grant_is_used_before_one_for_once() {
        let mut book = Book::default();
        book.give("app", "a", "h.test", true).unwrap();
        book.give("app", "a", "h.test", false).unwrap();
        assert!(book.release("app", &labels(&["a"]), "h.test", 1).is_ok());
        assert_eq!(book.grants().len(), 2);
    }

    #[test]
    fn every_label_is_never_released() {
        let mut book = Book::default();
        assert!(book.release("app", &Labels::All, "h.test", 1).is_err());
    }

    #[test]
    fn grants_can_be_revoked_and_are_bounded() {
        let mut book = Book::default();
        let id = book.give("app", "a", "h.test", false).unwrap();
        book.revoke(id).unwrap();
        assert!(book.revoke(id).is_err());
        assert!(book.release("app", &labels(&["a"]), "h.test", 1).is_err());
        for _ in 0..MAX_GRANTS {
            book.give("app", "a", "h.test", true).unwrap();
        }
        assert!(book.give("app", "a", "h.test", true).is_err());
    }

    #[test]
    fn grants_take_only_labels_and_host_names() {
        let mut book = Book::default();
        assert!(book.give("app", "Not a label", "h.test", true).is_err());
        assert!(book.give("app", "a", "h test", true).is_err());
        assert!(book.give("app", "a", "", true).is_err());
        assert!(book.give("app", "a", "UPPER.test", true).is_err());
        assert!(book.give("no such name!", "a", "h.test", true).is_err());
        assert!(book.give("app", "a", "10.0.2.2", true).is_ok());
    }

    #[test]
    fn the_audit_log_keeps_the_newest() {
        let mut book = Book::default();
        for time in 0..AUDIT_ENTRIES as u64 + 10 {
            let _ = book.release("app", &labels(&["a"]), "h.test", time);
        }
        assert_eq!(book.audit().count(), AUDIT_ENTRIES);
        assert_eq!(book.audit().next().unwrap().time, 10);
    }
}
