//! A callee's `run` in the background: a call of its `run` export
//! (`squire:console/app`) that goes on beside the calls it serves, for as long
//! as it likes, and is made again in the instance that takes its place after a
//! trap.
//!
//! It is a task of Wasmtime's in the instance's store, so it goes on whenever
//! something runs that store's event loop: a session (see `serve.rs`) does as
//! long as it is not over, but lets others call the instance directly, which
//! runs the loop too.

use crate::Callee;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::mem::{replace, take};
use core::task::Waker;
use squire_sched::Handle;
use wasmtime::component::{Accessor, Instance};
use wasmtime::{Result, Store};

/// What `run` returns.
pub(crate) type End = Result<(), String>;

/// A callee's `run` that is not over, whichever instance it is in.
pub(crate) struct Background<U: Send + 'static> {
    pub(crate) args: Vec<String>,
    pub(crate) scheduler: Handle,
    /// It keeps its callee, which nobody else may hold.
    pub(crate) _callee: Arc<Callee<U>>,
}

/// How far the `run` in one instance is.
#[derive(Clone, Default)]
pub(crate) struct Run(Arc<spin::Mutex<State>>);

#[derive(Default)]
enum State {
    /// It never ran, or its end was told.
    #[default]
    Idle,
    /// It goes on. The waker is for its end.
    Going(Option<Waker>),
    Over(End),
}

impl Run {
    /// Call the `run` of `instance`, in `store`, with `args`. An error if it
    /// has none.
    pub(crate) fn start<U: Send + 'static>(
        store: &mut Store<U>,
        instance: &Instance,
        args: Vec<String>,
    ) -> Result<Run> {
        let func = instance.get_typed_func::<(Vec<String>,), (End,)>(&mut *store, "run")?;
        let run = Run::default();
        *run.0.lock() = State::Going(None);
        let ended = run.clone();
        store.spawn(async move |accessor: &Accessor<U>| {
            let (end,) = func.call_concurrent(accessor, (args,)).await?;
            let before = replace(&mut *ended.0.lock(), State::Over(end));
            if let State::Going(Some(waker)) = before {
                waker.wake();
            }
            Ok(())
        })?;
        Ok(run)
    }

    /// Whether it goes on, or nobody was told of its end yet.
    pub(crate) fn is_going(&self) -> bool {
        !matches!(*self.0.lock(), State::Idle)
    }

    /// How it ended, told once, or else wake `waker` when it does.
    pub(crate) fn ended(&self, waker: &Waker) -> Option<End> {
        let mut state = self.0.lock();
        match take(&mut *state) {
            State::Idle => None,
            State::Going(_) => {
                *state = State::Going(Some(waker.clone()));
                None
            }
            State::Over(end) => Some(end),
        }
    }
}
