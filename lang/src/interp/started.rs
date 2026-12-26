//! Work that `start` started: a task of its own, which goes on beside the code
//! that started it, and can outlive it.
//!
//! What stops it ([`Interp::end_work`]) is a request: work stops where it waits,
//! as [`Flow::Stop`], which leaves every function on the way and drops what they
//! hold. A task that holds a Lock is done with that first, and one that waits
//! for the functions of an `at_once` stops those first.

use super::{Error, Eval, Flow, Fut, Interp, STUCK, Saved, Tasks};
use crate::ast::{At, Block, Expr};
use crate::interp::{Env, Scope};
use crate::value::{Object, Value};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::task::{Context, Poll};

/// The prelude's resource that holds one.
const TASK: &str = "Task";

/// The prelude's function that waits until the cleanup of stopped work has
/// taken too long, and ends it.
const LIMIT_CLEANUP: &str = "__limit_cleanup";

/// How long that can take, in nanoseconds, unless `within` says so.
const CLEANUP: i64 = 1_000_000_000;

/// How a task, and those it waits for, are to stop.
pub(super) struct Stop {
    /// The first that was asked.
    root: usize,
    /// How long their `defer`s can take, in nanoseconds; the task that ends
    /// them then, once one of them runs; and whether it did.
    cleanup: i64,
    limiter: Cell<Option<usize>>,
    is_over: Cell<bool>,
}

impl Stop {
    fn new(root: usize, cleanup: i64) -> Rc<Stop> {
        Rc::new(Stop {
            root,
            cleanup,
            limiter: Cell::new(None),
            is_over: Cell::new(false),
        })
    }
}

/// Work that `start` started.
pub struct Work {
    /// Its task, among those of a call of a module's export ([`Tasks::call`]).
    call: u64,
    id: usize,
    /// Its code, until it is done; none yet of a task that ends the cleanup
    /// of others.
    run: RefCell<Option<Fut<'static, Eval>>>,
    done: Cell<bool>,
    /// Whether it is to stop: nobody wants its result.
    asked: Cell<bool>,
    result: RefCell<Option<Value>>,
}

impl Tasks {
    /// The task that `task` is under: the program's own (0), or one `start`
    /// started.
    fn root(&self, mut task: usize) -> usize {
        while let Some(&parent) = self.parents.get(&task) {
            task = parent;
        }
        task
    }

    /// Ask `task` to stop: at once if it waits, or else where it waits next.
    fn ask(&mut self, task: usize, stop: &Rc<Stop>) {
        if !self.has_stop(task, stop) {
            self.asked.entry(task).or_default().push(stop.clone());
        }
        if self.cleaning.contains_key(&task) {
            self.limit_cleanup(task);
        }
        if self.stopping.contains(&task) {
            // What it waits for ends as the earliest of these says.
            self.kids(task).into_iter().for_each(|kid| self.ask(kid, stop));
        } else if self.turn != Some(task) {
            self.stop_waiting(task);
        }
    }

    fn has_stop(&self, task: usize, stop: &Rc<Stop>) -> bool {
        let of = self.asked.get(&task);
        of.is_some_and(|all| all.iter().any(|one| Rc::ptr_eq(one, stop)))
    }

    /// Whether `task` is in a `defer` that can wait, and may go on with it.
    fn cleans(&self, task: usize) -> bool {
        let of = self.asked.get(&task);
        self.cleaning.contains_key(&task) && !of.is_some_and(|all| all.iter().any(|stop| stop.is_over.get()))
    }

    /// If `task`, which waits, is to stop, and can: the tasks it waits for
    /// stop first, or else it runs next, to stop.
    pub(super) fn stop_waiting(&mut self, task: usize) {
        let Some(stops) = self.asked.get(&task).cloned() else {
            return;
        };
        if self.cleans(task) || self.finishing.contains_key(&task) || self.ready.contains(&task) {
            return;
        }
        if !self.stopping.insert(task) {
            return;
        }
        let kids = self.kids(task);
        if !kids.is_empty() {
            for kid in kids {
                stops.iter().for_each(|stop| self.ask(kid, stop));
            }
            return;
        }
        if let Some(at) = self.looking.iter().position(|&looks| looks == task) {
            self.looking.remove(at);
            self.queue.push_back(task);
        } else if let Some(number) = self.callers.iter().find(|&(_, &caller)| caller == task) {
            let number = *number.0;
            self.callers.remove(&number);
            if self.can_cancel.remove(&number) {
                self.cancelling.insert(number, task);
            } else {
                // The call goes on, for nobody.
                self.orphans.insert(number, Default::default());
            }
            self.queue.push_back(task);
        }
    }

    /// The tasks that `task` started with `at_once`, and waits for, in order.
    fn kids(&self, task: usize) -> Vec<usize> {
        let of = self.parents.iter().filter(|&(_, &parent)| parent == task);
        let mut kids: Vec<usize> = of.map(|(&kid, _)| kid).collect();
        kids.sort_unstable();
        kids
    }

    /// `task`, which waits, has what it waited for.
    pub(super) fn go_on(&mut self, task: usize) {
        if !self.stopping.contains(&task) {
            self.ready.insert(task);
        }
        self.queue.push_back(task);
    }

    /// `__stop_others(cleanup)`: the running task and others were started by
    /// one `at_once`. Stop those.
    pub(super) fn stop_others(&mut self, cleanup: i64) {
        let Some(&parent) = self.parents.get(&self.current) else {
            return;
        };
        for kid in self.kids(parent) {
            if kid != self.current {
                self.ask(kid, &Stop::new(kid, cleanup));
            }
        }
    }

    // Cleanup: what a `defer` does as its task stops, which can wait.

    /// `task` is to stop, and is in a `defer` that can wait: it can go on for
    /// as long as its cleanup may take.
    fn limit_cleanup(&mut self, task: usize) {
        for stop in self.asked[&task].clone() {
            if stop.limiter.get().is_some() {
                continue;
            }
            self.last += 1;
            let id = self.last;
            stop.limiter.set(Some(id));
            self.limits.insert(id, stop);
            self.add_work(id, None, 0);
        }
    }

    /// `task` is done with what it finished first, which its cleanup's limit
    /// does not count: where the clock of one runs already, for others, it has
    /// one of its own.
    fn clean_from_now(&mut self, task: usize) {
        if self.cleaning.contains_key(&task) {
            return;
        }
        for stop in self.asked.get_mut(&task).into_iter().flatten() {
            if stop.limiter.get().is_some() {
                *stop = Stop::new(task, stop.cleanup);
            }
        }
    }

    /// The running task `starts` a `defer` that can wait, or ends it.
    fn clean(&mut self, starts: bool) {
        let task = self.current;
        // One in work that is finished first is part of that.
        if self.finishing.contains_key(&task) {
            return;
        }
        let count = self.cleaning.entry(task).or_default();
        if starts {
            *count += 1;
            self.stopping.remove(&task);
            if self.asked.contains_key(&task) {
                self.limit_cleanup(task);
            }
        } else {
            *count -= 1;
            if *count == 0 {
                self.cleaning.remove(&task);
            }
        }
    }

    /// `__cleanup_limit()`, in the task that ends it.
    pub(super) fn cleanup_limit(&self) -> i64 {
        self.limits
            .get(&self.current)
            .map_or(CLEANUP, |stop| stop.cleanup)
    }

    /// `__cleanup_over()`: the time that the running task waited for is over.
    pub(super) fn cleanup_over(&mut self) {
        let Some(stop) = self.limits.remove(&self.current) else {
            return;
        };
        stop.is_over.set(true);
        self.end_cleanup(stop.root, &stop);
    }

    /// `task`, or the tasks it waits for as it stops, clean up no more.
    fn end_cleanup(&mut self, task: usize, stop: &Rc<Stop>) {
        if !self.has_stop(task, stop) {
            return;
        }
        if self.stopping.contains(&task) {
            for kid in self.kids(task) {
                self.end_cleanup(kid, stop);
            }
        } else {
            self.stop_waiting(task);
        }
    }

    /// `task` ended, which had `stops`: nothing waits for the end of its
    /// cleanup any more.
    pub(super) fn cleaned_up(&mut self, task: usize, stops: &[Rc<Stop>]) {
        for stop in stops.iter().filter(|stop| stop.root == task) {
            if let Some(limiter) = stop.limiter.get()
                && self.works.contains_key(&limiter)
            {
                self.ask(limiter, &Stop::new(limiter, CLEANUP));
            }
        }
    }

    /// A task of its own, which runs `run`.
    fn add_work(&mut self, id: usize, run: Option<Fut<'static, Eval>>, line: u32) -> Rc<Work> {
        let work = Rc::new(Work {
            call: self.call,
            id,
            run: RefCell::new(run),
            done: Cell::new(false),
            asked: Cell::new(false),
            result: RefCell::default(),
        });
        self.saved.insert(id, Saved { depth: 0, line });
        self.works.insert(id, work.clone());
        self.queue.push_back(id);
        work
    }

    /// Whether work goes on, or a call for nobody.
    pub(super) fn goes_on(&self) -> bool {
        !self.works.is_empty() || !self.orphans.is_empty()
    }
}

impl Interp {
    /// `start f(args)`, as the parser makes it: a call of a function literal.
    /// It runs once the code here waits.
    pub(super) async fn start_work(&self, call: &At<Expr>, env: &Option<Env>) -> Eval {
        let Expr::Call(callee, args, _) = &call.node else {
            unreachable!("the parser makes it a call");
        };
        if self.in_module.get() && !self.tasks.borrow().can_start {
            return self.fail(
                "a task cannot start here: tasks run only while a call of an async export does".into(),
            );
        }
        let f = self.expr(callee, env).await?;
        // The function owns all it is given.
        let args = self.args_for(&args.all(), |_| true, env).await?.values;
        let own = self.clone();
        let run = async move {
            if own.is_stopping() {
                own.drop_all(args)?;
                return Err(Flow::Stop);
            }
            own.apply(&f, args, 0).await
        };
        let mut tasks = self.tasks.borrow_mut();
        tasks.last += 1;
        let id = tasks.last;
        let work = tasks.add_work(id, Some(Box::pin(run)), self.line.get());
        let fields = vec![
            ("handle".into(), Value::Started(work)),
            ("is_over".into(), Value::Bool(false)),
        ];
        Ok(Value::Object(Rc::new(Object {
            name: TASK.into(),
            fields: RefCell::new(fields.into()),
            resource: true,
            resources: 0,
            lent: Default::default(),
        })))
    }

    /// The prelude's built-in `name`, on `work`.
    pub(super) fn of_work(&self, name: &str, work: &Rc<Work>) -> Eval {
        match name {
            "__done" => Ok(Value::Bool(work.done.get())),
            "__result" => match work.result.take() {
                Some(value) => Ok(value),
                None => self.fail("this task has no result".into()),
            },
            _ => {
                self.end_work(work);
                Ok(Value::Nil)
            }
        }
    }

    /// Ask `work` to stop.
    fn end_work(&self, work: &Rc<Work>) {
        if work.done.get() || work.asked.replace(true) {
            return;
        }
        let mut tasks = self.tasks.borrow_mut();
        if tasks.call == work.call {
            tasks.ask_work(work);
        } else {
            self.elsewhere.borrow_mut().push(work.clone());
        }
    }

    /// `__finish(starts)`: the running task does not stop until it ends what
    /// it starts here. Whether it is to stop where it waits next.
    pub(super) fn finish_first(&self, starts: bool) -> bool {
        let mut tasks = self.tasks.borrow_mut();
        let task = tasks.current;
        let count = tasks.finishing.entry(task).or_default();
        match starts {
            true => *count += 1,
            false => *count -= 1,
        }
        if *count > 0 {
            return false;
        }
        tasks.finishing.remove(&task);
        tasks.clean_from_now(task);
        tasks.asked.contains_key(&task) && !tasks.cleans(task)
    }

    /// The code of the task that ends the cleanup of others.
    fn limiter(&self) -> Fut<'static, Eval> {
        let own = self.clone();
        Box::pin(async move {
            own.waited()?;
            let f = own.global(LIMIT_CLEANUP).expect("the prelude has it");
            own.apply(&f, Vec::new(), 0).await
        })
    }

    /// `defer { cleanup }`, and the code after it, `body`.
    pub(super) async fn deferring(&self, body: &Block, cleanup: &Block, env: &Option<Env>) -> Eval {
        let result = match self.block(body, env).await {
            Ok(value) => Ok(value),
            // A test is no function: a `?` that leaves it is its failure.
            Err(flow @ Flow::Return(_)) if !Scope::in_function(env) => return Err(flow),
            Err(Flow::Return(value)) => Ok(value),
            Err(Flow::Stop) => Err(Flow::Stop),
            Err(failed) => return Err(failed),
        };
        let mut waits = false;
        crate::ast::walk(cleanup, false, &mut |node, _| {
            waits |= matches!(node, crate::ast::Node::Expr(Expr::Await(_)));
        });
        if waits {
            self.tasks.borrow_mut().clean(true);
        }
        let cleaned = self.block(cleanup, env).await;
        if waits {
            self.tasks.borrow_mut().clean(false);
        }
        match (cleaned, result) {
            (Ok(_), result) => result,
            (Err(flow), Ok(value)) => Err(self.abandon(flow, vec![value])),
            (Err(flow), Err(_)) => Err(flow),
        }
    }

    /// Whether the running task is to stop where it waited.
    pub(super) fn is_stopping(&self) -> bool {
        let tasks = self.tasks.borrow();
        tasks.stopping.contains(&tasks.current)
    }

    /// The running task waited: it goes on, or stops there.
    pub(super) fn waited(&self) -> Result<(), Flow> {
        match self.is_stopping() {
            true => Err(Flow::Stop),
            false => Ok(()),
        }
    }

    /// Give the running task its turn, in `main` (the program, unless that is
    /// done) or in what `start` started. Ready is what the program gave, or how
    /// something failed.
    pub(super) fn resume(&self, main: Option<&mut Fut<'_, Eval>>) -> Poll<Eval> {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let (task, root) = {
            let mut tasks = self.tasks.borrow_mut();
            let task = tasks.current;
            tasks.ran = true;
            tasks.turn = Some(task);
            tasks.ready.remove(&task);
            (task, tasks.root(task))
        };
        let polled = match (main, root) {
            (Some(main), 0) => main.as_mut().poll(&mut cx),
            _ => self.run_work(root, &mut cx),
        };
        let mut tasks = self.tasks.borrow_mut();
        tasks.turn = None;
        tasks.stop_waiting(task);
        tasks.turn_done();
        polled
    }

    fn run_work(&self, id: usize, cx: &mut Context<'_>) -> Poll<Eval> {
        let work = self.tasks.borrow().works[&id].clone();
        let mut run = work.run.take().unwrap_or_else(|| self.limiter());
        let result = match run.as_mut().poll(cx) {
            Poll::Pending => {
                *work.run.borrow_mut() = Some(run);
                return Poll::Pending;
            }
            Poll::Ready(result) => result,
        };
        self.end_task(id);
        self.tasks.borrow_mut().works.remove(&id);
        // One that failed is never done: all stops with it.
        work.done.set(matches!(result, Ok(_) | Err(Flow::Stop)));
        match result {
            Ok(value) if work.asked.get() => {
                if let Err(flow) = self.drop_value(value) {
                    return Poll::Ready(Err(flow));
                }
            }
            Ok(value) => *work.result.borrow_mut() = Some(value),
            Err(Flow::Stop) => {}
            Err(flow) => return Poll::Ready(Err(flow)),
        }
        Poll::Pending
    }

    /// Run what `start` started, once the program is done or waits for an
    /// input, until all of it is done or waits.
    pub(super) fn settle(&self) -> Result<(), Flow> {
        loop {
            let next = self.tasks.borrow_mut().queue.pop_front();
            let Some(task) = next else { break };
            self.switch(task);
            if let Poll::Ready(Err(flow)) = self.resume(None) {
                return Err(flow);
            }
        }
        self.switch(0);
        Ok(())
    }

    /// [`settle`](Self::settle), after an input.
    pub fn run_started(&self) -> Result<(), Box<Error>> {
        self.settle_top(self.settle().map(|()| Value::Nil)).map(|_| ())
    }

    /// Something failed: no task goes on.
    pub fn end_tasks(&self) {
        self.tasks.take();
    }

    /// Run `future` (a top-level statement, or a call), and the tasks that can
    /// run meanwhile, until it is done.
    pub(super) fn drive<'a>(&'a self, future: impl Future<Output = Eval> + 'a) -> Eval {
        let mut future: Fut<'a, Eval> = Box::pin(future);
        loop {
            if let Poll::Ready(value) = self.resume(Some(&mut future)) {
                return value;
            }
            let next = self.tasks.borrow_mut().queue.pop_front();
            let Some(task) = next else {
                return self.fail(STUCK.into());
            };
            self.switch(task);
        }
    }

    /// What each call that is not done has to stop, as another one asked it.
    pub(super) fn stop_elsewhere<'a>(&self, open: impl Iterator<Item = &'a mut super::Open>) {
        let asked = self.elsewhere.take();
        if asked.is_empty() {
            return;
        }
        for call in open {
            for work in &asked {
                if work.call == call.tasks.call {
                    call.tasks.ask_work(work);
                    call.can_run = true;
                }
            }
        }
    }
}

impl Tasks {
    fn ask_work(&mut self, work: &Work) {
        if self.works.contains_key(&work.id) {
            self.ask(work.id, &Stop::new(work.id, CLEANUP));
        }
    }
}
