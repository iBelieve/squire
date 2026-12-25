//! Work that `start` started: a task of its own, which goes on beside the code
//! that started it, and can outlive it.
//!
//! What stops it ([`Interp::end_work`]) is a request: work stops where it waits,
//! as [`Flow::Stop`], which leaves every function on the way and drops what they
//! hold. A task that holds a Lock is done with that first, and one that waits
//! for the functions of an `at_once` stops those first.

use super::{Error, Eval, Flow, Fut, Interp, STUCK, Saved, Tasks};
use crate::ast::{At, Expr};
use crate::interp::Env;
use crate::value::{Object, Value};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::task::{Context, Poll};

/// The prelude's resource that holds one.
const TASK: &str = "Task";

/// Work that `start` started.
pub struct Work {
    /// Its task, among those of a call of a module's export ([`Tasks::call`]).
    call: u64,
    id: usize,
    /// Its code, until it is done.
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
    fn ask(&mut self, task: usize) {
        self.asked.insert(task);
        if self.turn != Some(task) {
            self.stop_waiting(task);
        }
    }

    /// If `task`, which waits, is to stop, and can: the tasks it waits for
    /// stop first, or else it runs next, to stop.
    pub(super) fn stop_waiting(&mut self, task: usize) {
        if !self.asked.contains(&task) || self.finishing.contains_key(&task) || !self.stopping.insert(task) {
            return;
        }
        let mut kids: Vec<usize> = self
            .parents
            .iter()
            .filter(|&(_, &parent)| parent == task)
            .map(|(&kid, _)| kid)
            .collect();
        kids.sort_unstable();
        if !kids.is_empty() {
            kids.into_iter().for_each(|kid| self.ask(kid));
            return;
        }
        if let Some(at) = self.looking.iter().position(|&looks| looks == task) {
            self.looking.remove(at);
            self.queue.push_back(task);
        } else if let Some(number) = self.callers.iter().find(|&(_, &caller)| caller == task) {
            // The call goes on, for nobody.
            let number = *number.0;
            self.callers.remove(&number);
            self.orphans.insert(number, Default::default());
            self.queue.push_back(task);
        }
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
        let work = Rc::new(Work {
            call: tasks.call,
            id: tasks.last,
            run: RefCell::new(Some(Box::pin(run))),
            done: Cell::new(false),
            asked: Cell::new(false),
            result: RefCell::default(),
        });
        let line = self.line.get();
        tasks.saved.insert(work.id, Saved { depth: 0, line });
        tasks.works.insert(work.id, work.clone());
        tasks.queue.push_back(work.id);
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
        tasks.asked.contains(&task)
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
        let mut run = work.run.take().expect("it runs once at a time");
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
            self.ask(work.id);
        }
    }
}
