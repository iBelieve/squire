//! The interpreter: walks the checked syntax tree.
//!
//! The checker has ruled out type errors, so what can still go wrong here
//! is what types cannot see: an index out of range, an Int overflowing,
//! dividing by zero. Those stop the program with an error. So do running
//! too long and nesting too deep, which keep the REPL responsive and its
//! stack bounded.

use crate::ast::{
    Arm, At, BinOp, Block, Callee, Contract, Expr, FieldsPattern, Filled, FnDef, Form, Holds, MAX_SHOWN,
    Maker, Pattern, Piece, Share, Stmt, StmtKind, Target, TypeBody, UnOp, param_bit, resource_args,
};
use crate::builtins;
use crate::check::{EQ, is_self};
use crate::risk::{self, Taken};
use crate::rules::KEEPER;
use crate::types::Width;
use crate::value::{
    Closure, Floats, Held, IterCall, Object, Record, Stopped, Value, clip, compare, copied, equal,
};
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::VecDeque;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::{Pin, pin};
use std::rc::{Rc, Weak};
use std::task::{Context, Poll, Waker};

/// How many steps one input may take before it is stopped. A TLS handshake with
/// a made-up cipher takes about 3 million, nearly all of them for its hashes.
pub const MAX_STEPS: u64 = 20_000_000;

/// How deeply evaluation may nest (expressions within expressions, calls
/// within calls), so the interpreter stays within its stack: a Squire call
/// takes 3 to 5 levels. The tightest stack is not the component's own
/// (`STACK_SIZE`) but Wasmtime's limit on the native stack that WebAssembly
/// frames take (1 MiB in Squire's engines, `crates/engine`). With 512 KiB,
/// under QEMU, Winch's code fit 1,500 levels and Cranelift's not 1,000.
pub const MAX_DEPTH: u32 = 1_000;

/// The prelude's methods that change a Map in several steps. The step and
/// depth limits stop them before they start or not at all: one stopped
/// halfway would leave a Map that does not hold together, and a session
/// goes on after an error.
const WHOLE: &[&str] = &["Map.insert", "Map.remove", "Map.clear"];

/// How much deeper than its call one of [`WHOLE`] may nest.
const WHOLE_DEPTH: u32 = 50;

/// The most output one input may print, in bytes.
pub const MAX_OUTPUT: usize = 64 * 1024;

/// The longest list, string or Bytes that a program may build, whichever way
/// it runs. Lengths, and the sum of two, then fit an `i32` in compiled code
/// (`rt/rt.wat` has this number too). Its memory often ends sooner.
pub const MAX_LEN: usize = 1 << 28;

/// The longest that a REPL's input may build, and all that the interpreter
/// runs inside a component. The language's own has 64 MiB of memory in
/// Squire's kernel, and a list this long takes 16 MiB of it, or three times
/// that as it grows. Running out would end the session, not just the input.
pub const MAX_SESSION_LEN: usize = 1 << 20;

/// How many items copied or bytes scanned count as one step.
const WORK_PER_STEP: usize = 16;

/// Local variables: a scope and the scopes around it.
pub type Env = Rc<Scope>;

pub struct Scope {
    vars: RefCell<Vec<(Rc<str>, Value)>>,
    /// A function's parameters that borrow a resource for the call: the
    /// caller still owns them, so they are not dropped when it returns.
    lent: RefCell<Vec<Rc<str>>>,
    /// The variables that name a loan: nothing moves it out of them, and it
    /// ends with the scope.
    loans: RefCell<Vec<Rc<str>>>,
    /// The type parameters (as bits) of the function this is in that stand
    /// for resources in this call of it.
    resources: u64,
    /// Whether it is a call's, which holds its parameters.
    is_call: bool,
    parent: Option<Env>,
}

impl Scope {
    fn new(parent: Option<Env>) -> Env {
        let resources = resources_in(&parent);
        Scope::with(parent, resources, false)
    }

    /// The scope of a call where the type parameters `resources` stand for
    /// resources.
    fn of_call(parent: Option<Env>, resources: u64) -> Env {
        Scope::with(parent, resources, true)
    }

    fn with(parent: Option<Env>, resources: u64, is_call: bool) -> Env {
        Rc::new(Scope {
            vars: RefCell::new(Vec::new()),
            lent: RefCell::new(Vec::new()),
            loans: RefCell::new(Vec::new()),
            resources,
            is_call,
            parent,
        })
    }

    /// Whether code there is a function's, not a program's or a test's own.
    fn in_function(env: &Option<Env>) -> bool {
        std::iter::successors(env.as_ref(), |scope| scope.parent.as_ref()).any(|scope| scope.is_call)
    }

    fn define(&self, name: &Rc<str>, value: Value) {
        let mut vars = self.vars.borrow_mut();
        // Each `let _ = ...` keeps its value to the end of the scope, as
        // compiled code does: it may be a resource to drop then.
        if &**name == "_" {
            vars.push((name.clone(), value));
            return;
        }
        match vars.iter_mut().find(|(n, _)| n == name) {
            Some((_, slot)) => *slot = value,
            None => vars.push((name.clone(), value)),
        }
    }

    /// Note how it keeps the value of its variable `name`: `lent` for the
    /// call, or as a loan.
    fn keeps(&self, name: Rc<str>, lent: bool, is_loan: bool) {
        if lent {
            self.lent.borrow_mut().push(name);
        } else if is_loan {
            self.loans.borrow_mut().push(name);
        }
    }

    /// Note that all its variables name a loan.
    fn names_loan(&self) {
        let names = self.vars.borrow().iter().map(|(name, _)| name.clone()).collect();
        *self.loans.borrow_mut() = names;
    }
}

/// Why a program stopped.
#[derive(Debug)]
pub struct Error {
    pub message: String,
    /// Whether a contract or a rule of a type is false.
    pub contract: bool,
    /// The line it stopped on, in the source of the function it was in.
    pub line: u32,
    /// Where it was: the functions it was in, innermost first.
    pub frames: Vec<Frame>,
}

/// A call an error happened in.
#[derive(Debug)]
pub struct Frame {
    pub def: Rc<FnDef>,
    /// The line it was on, in the source the function is in.
    pub line: u32,
}

impl Frame {
    pub fn name(&self) -> &str {
        self.def.name.as_deref().unwrap_or("fn")
    }

    /// The function, and its line counted from its first: in the REPL,
    /// where a line of the source says little.
    fn report(&self) -> String {
        let line = self.line.saturating_sub(self.def.pos.line) + 1;
        format!("{} line {line}", self.name())
    }
}

impl Error {
    /// The error as the REPL shows it.
    pub fn report(&self, multiline: bool) -> String {
        let mut text = format!("error: {}", self.message);
        if !self.frames.is_empty() {
            let frames: Vec<String> = self.frames.iter().map(Frame::report).collect();
            text.push_str(&format!(" (in {}", frames.join(", called from ")));
            if multiline {
                text.push_str(&format!(", called from line {}", self.line));
            }
            text.push(')');
        } else if multiline {
            text.push_str(&format!(" (line {})", self.line));
        }
        text
    }
}

/// What leaving top-level code by `flow` says.
fn message(flow: Flow) -> String {
    match flow {
        Flow::Error(e) => e.message,
        _ => "return, break or continue outside where it belongs".into(),
    }
}

/// Whether `message` is the error of running into one of the
/// interpreter's limits, which compiled code does not have: on steps,
/// output and nesting, and on comparing and hashing (`crate::value`). A
/// program's own error may read the same.
pub fn is_limit(message: &str) -> bool {
    [
        "stopped after ",
        "printed more than ",
        "nested too deeply",
        "too big to compare",
        "too big to hash",
    ]
    .iter()
    .any(|limit| message.contains(limit))
}

/// How evaluation leaves an expression early.
pub enum Flow {
    Error(Box<Error>),
    Return(Value),
    Break,
    Continue,
    /// To the `else` of the [`Expr::IfAll`] around it.
    ToElse,
    /// The task is to stop: it leaves every function ([`started`]).
    Stop,
}

type Eval = Result<Value, Flow>;

/// A boxed future: how the interpreter's async functions recurse.
type Fut<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Whether `expr` needs no future: a literal, a variable, or an operator on
/// such. Most expressions are, and they cost no allocation. (The parser
/// bounds how deeply expressions nest.)
fn simple(expr: &At<Expr>) -> bool {
    match &expr.node {
        Expr::Nil
        | Expr::Bool(_)
        | Expr::Int(..)
        | Expr::Float(_)
        | Expr::Char(..)
        | Expr::Str(_)
        | Expr::Var(_)
        | Expr::Case(_) => true,
        Expr::Binary(_, left, right) => simple(left) && simple(right),
        _ => false,
    }
}

/// What [`Interp::expr`] gives: a value ready at once, or a future.
enum ExprFut<'a> {
    Ready(Option<Eval>),
    Pending(Fut<'a, Eval>),
}

impl Future for ExprFut<'_> {
    type Output = Eval;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Eval> {
        match self.get_mut() {
            ExprFut::Ready(value) => Poll::Ready(value.take().expect("polled after it was ready")),
            ExprFut::Pending(future) => future.as_mut().poll(cx),
        }
    }
}

/// What the interpreter needs of records, enums and traits: the order of
/// each record's and case's fields, and the traits' default methods.
#[derive(Clone, Default)]
pub struct Types {
    records: HashMap<Rc<str>, Rc<[Rc<str>]>>,
    /// The records above that are classes or resources.
    classes: HashSet<Rc<str>>,
    /// The classes above that are resources.
    resources: HashSet<Rc<str>>,
    /// The methods that check the rules of the records above that have some.
    keepers: HashMap<Rc<str>, Rc<str>>,
    /// The named fields of the cases that have them, by the whole names of
    /// those (`Shape.Rect`).
    case_fields: HashMap<Rc<str>, Rc<[Rc<str>]>>,
    /// The whole names of each enum's cases, in the order it defines them.
    cases: HashMap<Rc<str>, Rc<[Rc<str>]>>,
    traits: HashMap<Rc<str>, TraitDefaults>,
}

/// A trait's default methods, and the types that use them.
#[derive(Clone, Default)]
struct TraitDefaults {
    /// Each default method, by its name.
    methods: HashMap<Rc<str>, Rc<FnDef>>,
    /// For each type with the trait, the defaults it uses.
    users: HashMap<Rc<str>, Vec<Rc<str>>>,
    /// For each type with the trait, every method its impl gave it.
    impls: HashMap<Rc<str>, Vec<Rc<str>>>,
}

mod lend;
mod started;
use lend::Lent;
pub(crate) use lend::Made;
pub use started::Work;

/// The interpreter. A clone runs the same program: they share its
/// [`State`]. A Stream's writer keeps one, as it runs between the calls
/// that read the Stream.
#[derive(Clone)]
pub struct Interp {
    state: Rc<State>,
    pub max_steps: u64,
    /// The longest list or string it may build.
    pub max_len: usize,
    /// Where a module's imports go (see [`crate::module`]).
    pub host: Option<Rc<dyn Host>>,
    /// Where printed lines go, if not to [`output`](State::output): a
    /// module's console. Then there is no limit on output.
    pub print_to: Option<Rc<PrintFn>>,
    /// Where it notes the ways the code goes, if that is wanted.
    pub taken: Option<Rc<Taken>>,
}

impl std::ops::Deref for Interp {
    type Target = State;

    fn deref(&self) -> &State {
        &self.state
    }
}

/// The arguments of a call.
struct Passed {
    values: Vec<Value>,
    /// What the call uses, or what uses the Iter it gives.
    made: Made,
}

/// What changes as a program runs.
#[derive(Default)]
pub struct State {
    /// The types the program defines: a Stream's writer that runs across
    /// inputs sees those defined since it started.
    pub types: RefCell<Rc<Types>>,
    pub globals: RefCell<HashMap<Rc<str>, Value>>,
    /// What the program printed, a line each.
    pub output: RefCell<Vec<String>>,
    output_bytes: Cell<usize>,
    steps: Cell<u64>,
    /// The running task's: see [`Saved`].
    depth: Cell<u32>,
    /// Whether a method that changes a Map runs ([`WHOLE`]).
    whole: Cell<bool>,
    line: Cell<u32>,
    /// Resources that globals held before the input defined them again,
    /// dropped once it (or a module's call) finishes.
    retired: RefCell<Vec<Value>>,
    /// Resources whose owner is done with them, but which something still
    /// uses: they drop once nothing does (see [`lend`]).
    unowned: RefCell<Vec<Value>>,
    /// The Locks there are ([`Interp::free_locks`]).
    locks: RefCell<Vec<Weak<Object>>>,
    /// The loops walking lists now.
    walks: RefCell<Vec<Rc<lend::Walk>>>,
    /// How many calls of a module's exports [`Interp::calls`] made so far.
    called: Cell<u64>,
    /// Whether the program is a module: only calls of its exports that can
    /// wait may start tasks ([`Tasks::can_start`]).
    pub in_module: Cell<bool>,
    /// The tasks `at_once` started, and which may run.
    tasks: RefCell<Tasks>,
    /// The calls of a module's exports that are done, but started what goes
    /// on ([`Interp::calls`]).
    open: RefCell<Vec<Open>>,
    /// What the running call asked to stop that another one started.
    elsewhere: RefCell<Vec<Rc<Work>>>,
    /// Where `yield` puts its item: the slot of each Iter whose code is
    /// running, the innermost last.
    yielding: RefCell<Vec<Rc<Slot>>>,
    /// The values of the program's `const`s, worked out as it was built
    /// ([`crate::comptime`]), by name; None if it was not, as in the REPL,
    /// where each runs when it is entered, and so does a `comptime assert`.
    constants: RefCell<Option<Rc<crate::comptime::Constants>>>,
    /// What reads the files that `embed_bytes` and `embed_text` name, as
    /// the program is built.
    embed: RefCell<Option<Rc<crate::comptime::Embed>>>,
}

/// Where an Iter's code puts the item it yields, for the loop using it;
/// and whether that loop ended, so that the Iter's code ends too.
#[derive(Default)]
struct Slot {
    item: RefCell<Option<Value>>,
    stop: Cell<bool>,
}

/// An Iter as a loop uses it: its function's code, run a piece at a time.
struct Running<'a> {
    run: Fut<'a, Eval>,
    slot: Rc<Slot>,
    done: bool,
}

/// What running an Iter's code until it yields gives.
enum Next {
    Item(Value),
    Done(Eval),
}

impl<'a> Running<'a> {
    /// Its next item, or `None` once its code is done.
    async fn next(&mut self, interp: &Interp) -> Option<Result<Value, Flow>> {
        if self.done {
            return None;
        }
        match (Step {
            running: self,
            interp,
        })
        .await
        {
            Next::Item(item) => Some(Ok(item)),
            Next::Done(result) => {
                self.done = true;
                match result {
                    Ok(_) => None,
                    Err(flow) => Some(Err(flow)),
                }
            }
        }
    }

    /// The loop using it ended early: end its code, as if it returned
    /// where it yielded.
    async fn stop(&mut self, interp: &Interp) -> Result<(), Flow> {
        self.slot.stop.set(true);
        while !self.done {
            if let Some(Err(flow)) = self.next(interp).await {
                return Err(flow);
            }
        }
        Ok(())
    }
}

/// What writes a Stream: the call of a function that yields its items,
/// which runs, in the task of who reads the Stream, as it is read.
#[derive(Default)]
pub struct Writer {
    /// The function, its arguments, and which of its type parameters stand
    /// for resources (as bits), until it starts.
    call: RefCell<Option<(Value, Vec<Value>, u64)>>,
    running: RefCell<Option<Running<'static>>>,
    /// Whether a task reads it: from when it asks for an item until it has
    /// it. Nobody else can meanwhile, not even the writer's own code.
    reading: Cell<bool>,
    /// What it has of the interpreter while it does not run: its depth
    /// counts from its reader's.
    saved: RefCell<Saved>,
    /// What it gave last: an item, or as it ended, its Result.
    given: RefCell<Option<Value>>,
}

impl Writer {
    /// Run it until it yields an item, which is then in `given`, or ends,
    /// with its Result there: whether it yielded one.
    async fn read(&self, interp: &Interp) -> Result<bool, Flow> {
        if self.reading.get() {
            return interp.fail("this Stream is being read".into());
        }
        let call = self.call.take();
        if let Some((f, args, resources)) = call {
            let own = interp.clone();
            *self.running.borrow_mut() = Some(Running {
                run: Box::pin(async move { own.write(f, args, resources).await }),
                slot: Rc::default(),
                done: false,
            });
        }
        if self.running.borrow().is_none() {
            return interp.fail("this Stream's writer failed".into());
        }
        let reading = Reading::new(self);
        let reader = interp.tasks.borrow().current;
        let next = std::future::poll_fn(|cx| {
            let mut running = self.running.borrow_mut();
            let Some(running) = running.as_mut() else {
                unreachable!("only its reader ends it");
            };
            // Another task may run here: one its code started.
            if interp.tasks.borrow().current != reader {
                return pin!(Step { running, interp }).poll(cx);
            }
            let depth = interp.depth.get();
            interp.swap_kept(&mut self.saved.borrow_mut(), depth);
            let next = pin!(Step { running, interp }).poll(cx);
            interp.swap_kept(&mut self.saved.borrow_mut(), depth);
            next
        })
        .await;
        reading.done();
        let (value, yielded) = match next {
            Next::Item(item) => (item, true),
            Next::Done(result) => {
                self.running.take();
                (result?, false)
            }
        };
        *self.given.borrow_mut() = Some(value);
        Ok(yielded)
    }

    /// Its reader left: end its code, as if it returned where it yielded.
    /// That only drops things, so it cannot suspend.
    fn stop(&self, interp: &Interp) -> Result<(), Flow> {
        if let Some((_, args, _)) = self.call.take() {
            // It keeps everything it was passed.
            return interp.drop_all(args.into_iter().filter(Value::holds_resource).collect());
        }
        if self.reading.get() {
            return interp.fail("this Stream is being read".into());
        }
        match &*self.running.borrow() {
            Some(running) => running.slot.stop.set(true),
            None => return Ok(()),
        }
        let mut ended = pin!(self.read(interp));
        match ended.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(result) => result.map(drop),
            Poll::Pending => interp.fail("a Stream's writer suspended as it ended".into()),
        }
    }
}

/// A read of a Stream that is under way. If its task ends first, as another
/// one failed, the writer fails too: what it waits for never comes.
struct Reading<'w>(&'w Writer);

impl<'w> Reading<'w> {
    fn new(writer: &'w Writer) -> Self {
        writer.reading.set(true);
        Reading(writer)
    }

    /// It has what it asked for.
    fn done(self) {
        self.0.reading.set(false);
        std::mem::forget(self);
    }
}

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        self.0.reading.set(false);
        self.0.running.take();
    }
}

/// Run an Iter's code until it yields an item or is done.
struct Step<'r, 'a> {
    running: &'r mut Running<'a>,
    interp: &'r Interp,
}

impl Future for Step<'_, '_> {
    type Output = Next;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Next> {
        let slot = self.running.slot.clone();
        self.interp.yielding.borrow_mut().push(slot.clone());
        let polled = self.running.run.as_mut().poll(cx);
        self.interp.yielding.borrow_mut().pop();
        match polled {
            Poll::Ready(result) => Poll::Ready(Next::Done(result)),
            Poll::Pending => match slot.item.borrow_mut().take() {
                Some(item) => Poll::Ready(Next::Item(item)),
                // It suspended: its task waits.
                None => Poll::Pending,
            },
        }
    }
}

/// `yield`: put the item in the slot and wait until the loop asks for
/// the next (or ends, which ends the Iter's code as `return` would).
struct Yield {
    slot: Rc<Slot>,
    item: Option<Value>,
}

impl Future for Yield {
    type Output = Result<(), Flow>;
    fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Flow>> {
        match self.item.take() {
            Some(item) => {
                *self.slot.item.borrow_mut() = Some(item);
                Poll::Pending
            }
            None if self.slot.stop.get() => Poll::Ready(Err(Flow::Return(Value::Nil))),
            None => Poll::Ready(Ok(())),
        }
    }
}

/// A module's way out: what its imports do (see [`Interp::host`]). A
/// function from an import's index and arguments to its result is one
/// where no call waits.
pub trait Host {
    /// Call `import` with `args`.
    fn call(&self, import: u32, args: Vec<Value>) -> Result<Called, String>;

    /// A call that [`call`](Self::call) said is under way and is now done,
    /// if any: its number, and its result. With `wait`, no task can run
    /// until there is one, so wait for it (none: no call will ever be
    /// done).
    fn done(&self, wait: bool) -> Option<(u32, Result<Value, String>)>;

    /// Whether a call of `import` that is under way can be cancelled, as
    /// nothing is left of it then ([`crate::module::Func::can_cancel`]).
    fn can_cancel(&self, _import: u32) -> bool {
        false
    }

    /// Cancel the call of that number: its result is not wanted.
    fn cancel(&self, _call: u32) {}
}

/// What calling an import gives.
pub enum Called {
    /// Its result.
    Done(Value),
    /// The number the host gave the call of an async import, whose result
    /// comes later ([`Host::done`]): the task that made it waits.
    UnderWay(u32),
}

impl<F: Fn(u32, Vec<Value>) -> Result<Value, String>> Host for F {
    fn call(&self, import: u32, args: Vec<Value>) -> Result<Called, String> {
        self(import, args).map(Called::Done)
    }

    fn done(&self, _: bool) -> Option<(u32, Result<Value, String>)> {
        None
    }
}

/// How a drop outside any call went.
fn outcome(dropped: Result<(), Flow>) -> Result<(), String> {
    match dropped {
        Ok(()) => Ok(()),
        Err(Flow::Error(e)) => Err(e.report(false)),
        Err(_) => Err("return, break or continue outside where it belongs".into()),
    }
}

/// Where a module's printed lines go: see [`Interp::print_to`].
pub type PrintFn = dyn Fn(&str);

impl Default for Interp {
    fn default() -> Interp {
        let state = State::default();
        state.line.set(1);
        Interp {
            state: Rc::new(state),
            max_steps: MAX_STEPS,
            max_len: match cfg!(target_arch = "wasm32") {
                true => MAX_SESSION_LEN,
                false => MAX_LEN,
            },
            host: None,
            print_to: None,
            taken: None,
        }
    }
}

impl Interp {
    /// Start an input: a fresh step count and output.
    pub fn start(&self) {
        self.steps.set(0);
        self.depth.set(0);
        self.whole.set(false);
        self.output.borrow_mut().clear();
        self.output_bytes.set(0);
        self.retired.borrow_mut().clear();
        // What a Stream that a global holds still uses drops once it is done.
        self.unowned.borrow_mut().retain(lend::is_used);
        // What an earlier input started goes on.
        if !self.tasks.borrow().goes_on() {
            self.tasks.take();
        }
    }

    /// Drop `old`, which a global held, once this input (or call) ends.
    pub(crate) fn retire(&self, old: Value) {
        self.retired.borrow_mut().push(old);
    }

    /// Drop what globals held before this input replaced them.
    pub fn finish(&self) -> Result<(), String> {
        let mut first = Ok(());
        for value in self.retired.take() {
            let dropped = self.finish_value(Some(value));
            if first.is_ok() {
                first = dropped;
            }
        }
        // A Stream among them is done with what it used.
        first.and(outcome(self.drop_unused()))
    }

    /// Drop `value`, made by a top-level statement and not kept.
    pub fn finish_value(&self, value: Option<Value>) -> Result<(), String> {
        value.map_or(Ok(()), |value| outcome(self.drop_value(value)))
    }

    /// Run a whole program as compiled code runs it: each top-level
    /// statement in turn, then what one makes and does not keep drops;
    /// once all ran, what globals held before they were defined again
    /// drops, then what they hold, by name. Stops at the first error,
    /// which it returns (its message, without where it happened).
    pub fn run_program(&mut self, program: &Block) -> Result<(), String> {
        self.start();
        self.hoist_globals(program);
        for stmt in &program.stmts {
            let value = self.run_top(stmt).map_err(|e| e.message)?;
            if matches!(&stmt.kind, StmtKind::Expr(expr) if !stays(expr)) {
                self.drop_value(value).map_err(message)?;
            }
        }
        self.end_program()
    }

    /// Drop what the globals held before they were defined again, then
    /// what they hold, as a program ends.
    pub fn end_program(&self) -> Result<(), String> {
        let values = self.retired.take().into_iter().chain(self.held_globals());
        let mut first = Ok(());
        for value in values {
            let dropped = self.drop_value(value).map_err(message);
            if first.is_ok() {
                first = dropped;
            }
        }
        // A Stream among them is done with what it used.
        first
            .and(self.drop_unused().map_err(message))
            .and_then(|()| self.settle().map_err(message))
    }

    /// Drop every global's resources, as the session forgets them.
    pub fn drop_globals(&self) -> Result<(), String> {
        self.retired.take();
        self.held_globals()
            .into_iter()
            .for_each(|value| self.retire(value));
        self.finish()
    }

    /// The globals that hold resources, by name.
    fn held_globals(&self) -> Vec<Value> {
        let globals = self.globals.borrow();
        let mut held: Vec<(&Rc<str>, &Value)> = globals
            .iter()
            .filter(|(_, value)| value.holds_resource())
            .collect();
        held.sort_by_key(|(name, _)| *name);
        held.into_iter().map(|(_, value)| value.clone()).collect()
    }

    /// Give the program the values its `const`s had as it was built: it
    /// does not work them out again, nor run its `comptime assert`s.
    pub fn set_constants(&self, constants: Rc<crate::comptime::Constants>) {
        *self.constants.borrow_mut() = Some(constants);
    }

    /// Let `embed_bytes` and `embed_text` read files with `embed`.
    pub fn set_embed(&self, embed: Rc<crate::comptime::Embed>) {
        *self.embed.borrow_mut() = Some(embed);
    }

    /// The bytes of the file `path` names, for `embed_bytes` on the line
    /// running now.
    pub fn embedded(&self, path: &str) -> Result<Vec<u8>, String> {
        let embed = self.embed.borrow().clone();
        match embed {
            Some(embed) => embed(self.line.get(), path),
            None => Err(format!(
                "{path} cannot be read here: a const reads files as its package is built, by squire check, test or squire-mkimage"
            )),
        }
    }

    /// A global's value.
    pub fn global(&self, name: &str) -> Option<Value> {
        self.globals.borrow().get(name).cloned()
    }

    /// Define a top-level program's functions, before any of it runs.
    pub fn hoist_globals(&mut self, program: &Block) {
        // The consts the build worked out have their values before any code
        // runs.
        let constants = self.constants.borrow().clone();
        for stmt in program.stmts.iter().filter(|s| s.comptime) {
            if let (StmtKind::Let(name, ..), Some(constants)) = (&stmt.kind, &constants)
                && let Some(value) = constants.get(name)
            {
                self.define(name, value.clone(), &None);
            }
        }
        for stmt in &program.stmts {
            let StmtKind::Type(def) = &stmt.kind else {
                continue;
            };
            // Its checks come with it.
            let keeper: Rc<str> = format!("{}.{KEEPER}", def.name).into();
            let ruled = program.stmts.iter().any(|stmt| match &stmt.kind {
                StmtKind::Fn(f) => f.name.as_ref() == Some(&keeper) && f.source == def.source,
                _ => false,
            });
            let mut types = self.types.borrow_mut();
            let keepers = &mut Rc::make_mut(&mut types).keepers;
            match ruled {
                true => keepers.insert(def.name.clone(), keeper),
                false => keepers.remove(&def.name),
            };
            drop(types);
            match &def.body {
                TypeBody::Refined(_) => {}
                TypeBody::Record(fields) => {
                    let names = fields.iter().map(|(f, _)| f.clone()).collect();
                    Rc::make_mut(&mut self.types.borrow_mut())
                        .records
                        .insert(def.name.clone(), names);
                    Rc::make_mut(&mut self.types.borrow_mut())
                        .classes
                        .remove(&def.name);
                    Rc::make_mut(&mut self.types.borrow_mut())
                        .resources
                        .remove(&def.name);
                }
                TypeBody::Class(fields) | TypeBody::Resource(fields) => {
                    let names = fields.iter().map(|(f, ..)| f.clone()).collect();
                    Rc::make_mut(&mut self.types.borrow_mut())
                        .records
                        .insert(def.name.clone(), names);
                    Rc::make_mut(&mut self.types.borrow_mut())
                        .classes
                        .insert(def.name.clone());
                    if matches!(def.body, TypeBody::Resource(_)) {
                        Rc::make_mut(&mut self.types.borrow_mut())
                            .resources
                            .insert(def.name.clone());
                    } else {
                        Rc::make_mut(&mut self.types.borrow_mut())
                            .resources
                            .remove(&def.name);
                    }
                }
                TypeBody::Enum(cases) => {
                    let names = cases
                        .iter()
                        .map(|(case, _)| format!("{}.{case}", def.name).into());
                    Rc::make_mut(&mut self.types.borrow_mut())
                        .cases
                        .insert(def.name.clone(), names.collect());
                    for (case, holds) in cases {
                        if let Holds::Fields(fields) = holds {
                            let names = fields.iter().map(|(f, _)| f.clone()).collect();
                            let full = format!("{}.{case}", def.name);
                            Rc::make_mut(&mut self.types.borrow_mut())
                                .case_fields
                                .insert(full.into(), names);
                        }
                    }
                }
            }
        }
        // Traits before impls, which take their defaults. A trait defined
        // again gives its new defaults to the types that use them.
        for stmt in &program.stmts {
            if let StmtKind::Trait(def) = &stmt.kind {
                let mut types = self.types.borrow_mut();
                let entry = Rc::make_mut(&mut types)
                    .traits
                    .entry(def.name.clone())
                    .or_default();
                entry.methods = def
                    .methods
                    .iter()
                    .filter(|m| m.default)
                    .map(|m| (Rc::from(m.def.method_name()), m.def.clone()))
                    .collect();
                for (key, methods) in &entry.users {
                    for method in methods {
                        if let Some(def) = entry.methods.get(method) {
                            self.state
                                .globals
                                .borrow_mut()
                                .insert(format!("{key}.{method}").into(), closure(def, None));
                        }
                    }
                }
            }
        }
        // An impl defined again first loses the methods it gave its type:
        // its trait may have dropped some.
        for stmt in &program.stmts {
            if let StmtKind::Impl(def) = &stmt.kind {
                let mut types = self.types.borrow_mut();
                let entry = Rc::make_mut(&mut types)
                    .traits
                    .entry(def.trait_name.clone())
                    .or_default();
                for method in entry.impls.remove(&def.target).unwrap_or_default() {
                    self.state
                        .globals
                        .borrow_mut()
                        .remove(&*format!("{}.{method}", def.target));
                }
                entry.impls.insert(
                    def.target.clone(),
                    def.methods.iter().map(|m| m.method_name().into()).collect(),
                );
                for method in &def.methods {
                    let name = method.name.clone().expect("named");
                    self.state
                        .globals
                        .borrow_mut()
                        .insert(name, closure(method, None));
                }
                let entry = Rc::make_mut(&mut types)
                    .traits
                    .entry(def.trait_name.clone())
                    .or_default();
                let inherited: Vec<Rc<str>> = entry
                    .methods
                    .keys()
                    .filter(|m| !def.methods.iter().any(|d| d.method_name() == &***m))
                    .cloned()
                    .collect();
                for method in &inherited {
                    let name: Rc<str> = format!("{}.{method}", def.target).into();
                    self.state
                        .globals
                        .borrow_mut()
                        .insert(name, closure(&entry.methods[method], None));
                }
                entry
                    .impls
                    .get_mut(&def.target)
                    .expect("inserted")
                    .extend(inherited.iter().cloned());
                entry.users.insert(def.target.clone(), inherited);
            }
        }
        for stmt in &program.stmts {
            if let StmtKind::Fn(def) = &stmt.kind {
                let name = def.name.clone().expect("named");
                // A function in place of a resource drops it.
                if let Some(old) = self.state.globals.borrow_mut().insert(name, closure(def, None))
                    && old.holds_resource()
                {
                    self.retire(old);
                }
            }
        }
    }

    /// The name a value's type's methods go under, as the checker's
    /// [`type_key`](crate::check::type_key): `Point`, `List`, `Option`.
    fn type_key(&self, value: &Value) -> Option<Rc<str>> {
        Some(match value {
            Value::Nil => "Nil".into(),
            Value::Bool(_) => "Bool".into(),
            Value::Int(_) => "Int".into(),
            Value::Sized(width, _) => width.name().into(),
            Value::Float(_) => "Float".into(),
            Value::Char(_) => "Char".into(),
            Value::Str(_) => "Str".into(),
            Value::Bytes(_) => "Bytes".into(),
            Value::U8x16(_) => "U8x16".into(),
            Value::Mask16(_) => "Mask16".into(),
            Value::Secret(_) => "Secret".into(),
            Value::List(_) => "List".into(),
            Value::Iter(_) => "Iter".into(),
            Value::Writer(_) | Value::Started(_) => return None,
            Value::Loan(_) => return self.type_key(&value.seen()),
            Value::Range(..) => "Range".into(),
            Value::Record(record) => record.name.clone(),
            Value::Object(object) => object.name.clone(),
            Value::Case(case, _) => case.rsplit_once('.')?.0.into(),
            Value::Tuple(_) | Value::Fn(_) => return None,
        })
    }

    /// Run one top-level statement, for its value.
    pub fn run_top(&self, stmt: &Stmt) -> Result<Value, Box<Error>> {
        self.settle_top(self.drive(self.stmt(stmt, None)))
    }

    /// Run a test's body, as [`run_top`](Self::run_top) does a statement.
    pub fn run_test(&self, body: &At<Expr>) -> Result<(), Box<Error>> {
        self.line.set(body.pos.line);
        self.settle_top(self.drive(async { self.expr(body, &None).await }))
            .map(|_| ())
    }

    /// Call the global function `name` by itself, with steps of its own.
    pub fn call(&self, name: &str, args: Vec<Value>) -> Result<Value, Box<Error>> {
        self.start();
        self.settle_top(self.drive(self.call_method(name, args)))
    }

    /// How many steps the code run last took.
    pub fn steps_taken(&self) -> u64 {
        self.steps.get()
    }

    /// End a top-level statement that gave `result`.
    fn settle_top(&self, result: Eval) -> Result<Value, Box<Error>> {
        match result {
            Ok(value) => Ok(value),
            Err(Flow::Error(e)) => Err(e),
            // A module's top-level `?` on an Err: its start fails. A
            // test's: it does.
            Err(Flow::Return(Value::Case(name, Some(e)))) if &*name == "Result.Err" => {
                Err(self.error(e.value().display()))
            }
            Err(Flow::Return(_) | Flow::Break | Flow::Continue | Flow::ToElse | Flow::Stop) => {
                Err(self.error("return, break or continue outside where it belongs".into()))
            }
        }
    }

    /// Print a line (or several, if `text` has newlines).
    pub fn print(&self, text: &str) -> Result<(), String> {
        if let Some(print_to) = &self.print_to {
            text.split('\n').for_each(|line| print_to(line));
            return Ok(());
        }
        self.output_bytes.set(self.output_bytes.get() + text.len() + 1);
        if self.output_bytes.get() > MAX_OUTPUT {
            return Err(format!("printed more than {} KiB", MAX_OUTPUT / 1024));
        }
        self.output
            .borrow_mut()
            .extend(text.split('\n').map(String::from));
        Ok(())
    }

    fn error(&self, message: String) -> Box<Error> {
        Box::new(Error {
            message,
            contract: false,
            line: self.line.get(),
            frames: Vec::new(),
        })
    }

    /// The code goes `way` at `node`.
    fn goes<T>(&self, node: &T, way: usize) {
        if let Some(taken) = &self.taken {
            taken.note(node, way);
        }
    }

    /// The code goes in at `node`, a choice with two ways, or past it.
    /// Gives `goes_in` back.
    fn chooses<T>(&self, node: &T, goes_in: bool) -> bool {
        self.goes(node, if goes_in { risk::IN } else { risk::PAST });
        goes_in
    }

    fn fail<T>(&self, message: String) -> Result<T, Flow> {
        Err(Flow::Error(self.error(message)))
    }

    fn lookup(&self, name: &str, env: &Option<Env>) -> Option<Value> {
        let mut scope = env.as_deref();
        while let Some(s) = scope {
            if let Some((_, value)) = s.vars.borrow().iter().find(|(n, _)| **n == *name) {
                return Some(value.clone());
            }
            scope = s.parent.as_deref();
        }
        self.global(name)
    }

    fn set(&self, name: &Rc<str>, value: Value, env: &Option<Env>) {
        let mut scope = env.as_deref();
        while let Some(s) = scope {
            if let Some((_, slot)) = s.vars.borrow_mut().iter_mut().find(|(n, _)| n == name) {
                *slot = value;
                return;
            }
            scope = s.parent.as_deref();
        }
        self.globals.borrow_mut().insert(name.clone(), value);
    }

    fn define(&self, name: &Rc<str>, value: Value, env: &Option<Env>) {
        match env {
            Some(scope) => scope.define(name, value),
            None => {
                self.globals.borrow_mut().insert(name.clone(), value);
            }
        }
    }

    // Statements.

    async fn block(&self, block: &Block, env: &Option<Env>) -> Eval {
        let scope = Some(Scope::new(env.clone()));
        self.block_in(block, &scope).await
    }

    /// Run `block` in `env`, which is its own scope.
    async fn block_in(&self, block: &Block, env: &Option<Env>) -> Eval {
        for stmt in &block.stmts {
            if let StmtKind::Fn(def) = &stmt.kind {
                self.define(def.name.as_ref().expect("named"), closure(def, env.clone()), env);
            }
        }
        let mut result = Ok(Value::Nil);
        for (i, stmt) in block.stmts.iter().enumerate() {
            result = match &stmt.kind {
                // The block's value moves out of it.
                StmtKind::Expr(expr) if i + 1 == block.stmts.len() => {
                    self.line.set(stmt.pos.line);
                    self.take(expr, env).await
                }
                // A resource made and not kept ends here.
                StmtKind::Expr(expr) if !stays(expr) => self
                    .stmt(stmt, env.clone())
                    .await
                    .and_then(|value| self.drop_value(value).map(|()| Value::Nil)),
                _ => self.stmt(stmt, env.clone()).await,
            };
            if result.is_err() {
                break;
            }
        }
        if let Some(scope) = env {
            // Its resources end with it, unless the program failed.
            if !matches!(result, Err(Flow::Error(_))) {
                let line = self.line.get();
                if let Err(e) = self.drop_scope(scope) {
                    result = Err(e);
                }
                self.line.set(line);
            }
            release(scope);
        }
        result
    }

    /// Drop the resources `scope` still owns, the last defined first.
    fn drop_scope(&self, scope: &Env) -> Result<(), Flow> {
        let owned: Vec<Value> = {
            let lent = scope.lent.borrow();
            let mut vars = scope.vars.borrow_mut();
            vars.iter_mut()
                .rev()
                .filter(|(name, value)| value.holds_resource() && !lent.contains(name))
                .map(|(_, value)| std::mem::replace(value, Value::Nil))
                .collect()
        };
        // Pulled out last first: drop_all drops the last of its list first.
        self.drop_all(owned.into_iter().rev().collect())
    }

    /// End `value` if it holds resources: run each one's `drop` method,
    /// if it has one, then drop its fields, the last first.
    /// One that fails does not stop the rest: the first error comes back
    /// once all are dropped.
    pub fn drop_value(&self, value: Value) -> Result<(), Flow> {
        let mut first = Ok(());
        let mut stack = vec![value];
        while let Some(value) = stack.pop() {
            match value {
                value if value.holds_resource() && self.drops_later(&value) => {}
                // Its owner may have waited for this.
                Value::Loan(loan) => {
                    if loan.end() {
                        let dropped = self.drop_unused();
                        if first.is_ok() {
                            first = dropped;
                        }
                    }
                }
                Value::Object(object) if object.resource => {
                    let method = format!("{}.drop", object.name);
                    if let Some(f) = self.global(&method) {
                        let this = vec![Value::Object(object.clone())];
                        let dropped = self.call_once(&f, this, object.resources);
                        if first.is_ok() {
                            first = dropped.map(drop);
                        }
                    }
                    let fields = std::mem::take(&mut *object.fields.borrow_mut());
                    // Pushed in order, so the last field pops first.
                    stack.extend(
                        fields
                            .into_vec()
                            .into_iter()
                            .map(|(_, value)| value)
                            .filter(Value::holds_resource),
                    );
                }
                Value::Case(_, Some(held)) if held.holds_resource() => stack.push(held.value().clone()),
                // Its fields, the last first.
                Value::Record(record) if record.owns => {
                    stack.extend(
                        record
                            .fields
                            .iter()
                            .map(|(_, value)| value.clone())
                            .filter(Value::holds_resource),
                    );
                }
                // Its parts, the last first, as a record's fields.
                Value::Tuple(tuple) if tuple.owns => {
                    stack.extend(tuple.parts.iter().filter(|v| v.holds_resource()).cloned());
                }
                // Its items, the first first.
                Value::List(list) if list.owns => {
                    let items = std::mem::take(&mut *list.change());
                    stack.extend(items.into_iter().rev().filter(Value::holds_resource));
                }
                _ => {}
            }
        }
        first
    }

    /// An argument (or field) returned early, with `?`: drop what the
    /// call had already taken or made, which nothing will own now.
    fn abandon(&self, flow: Flow, taken: Vec<Value>) -> Flow {
        if matches!(flow, Flow::Error(_)) {
            return flow;
        }
        match self.drop_all(taken) {
            Ok(()) => flow,
            Err(e) => e,
        }
    }

    /// The code that gave `result` was the last to use what `made` keeps:
    /// what waited for that drops, then what was made just for it.
    fn done_with(&self, made: Made, result: Eval) -> Eval {
        match self.give_back(made.lent, result) {
            Ok(value) => self.drop_all(made.temps).map(|()| value),
            Err(flow) => Err(self.abandon(flow, made.temps)),
        }
    }

    /// [`Self::abandon`], for a call that was lent `lent` so far.
    fn abandon_lent(&self, lent: Lent, flow: Flow, taken: Vec<Value>) -> Flow {
        match self.give_back(lent, Err(flow)) {
            Err(flow) => self.abandon(flow, taken),
            Ok(_) => unreachable!("it failed or left"),
        }
    }

    /// `expr`'s value, moved out of the variable that holds it if it is a
    /// resource: the variable will not be read again (the checker made
    /// sure), and is not dropped when its scope ends. If it is a field of
    /// the variable, what else that holds still is. An Iter that lends its
    /// items yields what is lent to it, which stays where it is.
    async fn take(&self, expr: &At<Expr>, env: &Option<Env>) -> Eval {
        if let Expr::Field(..) = expr.node {
            let value = self.expr(expr, env).await?;
            if value.holds_resource()
                && !expr.is_lent()
                && let Some((name, path)) = field_path(expr)
                && !is_lent(name, env)
            {
                change_local(name, env, |slot| *slot = without(slot, &path));
            }
            return Ok(value);
        }
        let Expr::Var(name) = &expr.node else {
            return self.expr(expr, env).await;
        };
        let lent = is_lent(name, env);
        let mut scope = env.as_deref();
        while let Some(s) = scope {
            if let Some((_, slot)) = s.vars.borrow_mut().iter_mut().find(|(n, _)| n == name) {
                return match slot.holds_resource() {
                    // A use of it, which leaves it where it is.
                    true if expr.borrows() => Ok(slot.loaned()),
                    true if !lent && !expr.is_lent() => Ok(std::mem::replace(slot, Value::Nil)),
                    _ => self.shared(expr, slot.clone()),
                };
            }
            scope = s.parent.as_deref();
        }
        self.expr(expr, env).await
    }

    /// The values of `args` for a function with these parameters: moved
    /// into `own` ones, lent to the rest.
    async fn args_for(
        &self,
        args: &[&At<Expr>],
        owns: impl Fn(usize) -> bool,
        env: &Option<Env>,
    ) -> Result<Passed, Flow> {
        let mut values = Vec::with_capacity(args.len());
        let mut temps = Vec::new();
        let mut lent = Lent::default();
        // What this call owns so far: moved in, or made for it.
        let mut taken = Vec::new();
        // The items to change where they are.
        let mut changing = Vec::new();
        for (i, arg) in args.iter().enumerate() {
            let own = owns(i);
            let late = |(_, indexes): &(_, Vec<_>)| crate::ast::shares_late(indexes, args);
            let value = match arg.steps().filter(late) {
                Some((root, indexes)) => {
                    Box::pin(self.steps_to(root, &indexes, env))
                        .await
                        .map(|(value, steps)| {
                            changing.push((i, steps));
                            value
                        })
                }
                None if own => self.take(arg, env).await,
                None => self.expr(arg, env).await,
            };
            let mut value = match value {
                Ok(value) => value,
                Err(flow) => return Err(self.abandon_lent(lent, flow, taken)),
            };
            if value.holds_resource() && (own || !stays(arg)) {
                taken.push(value.clone());
                if !own {
                    let seen = value.seen();
                    temps.push(std::mem::replace(&mut value, seen));
                }
            } else if value.holds_resource() {
                lent.join(self.lend(&value));
            }
            // What was made for an Iter lasts as long as this call uses it.
            if let Value::Iter(it) = &value {
                let made = it.made.take();
                taken.extend(made.temps.iter().cloned());
                temps.extend(made.temps);
                lent.join(made.lent);
            }
            values.push(value);
        }
        for (i, steps) in changing {
            values[i] = match Box::pin(self.again(&steps)).await {
                Ok(value) => value,
                Err(flow) => return Err(self.abandon_lent(lent, flow, taken)),
            };
        }
        Ok(Passed {
            values,
            made: Made { temps, lent },
        })
    }

    /// A call gave `result`: it is done with what it was given, unless that
    /// is an Iter, whose code runs as it is used.
    fn after(&self, made: Made, result: Eval) -> Eval {
        if let Ok(Value::Iter(it)) = &result {
            *it.made.borrow_mut() = made;
            return result;
        }
        self.done_with(made, result)
    }

    /// The item to change that `indexes` lead to from the list `root`
    /// gives, and on the way each list and the index into it.
    async fn steps_to(
        &self,
        root: &At<Expr>,
        indexes: &[&At<Expr>],
        env: &Option<Env>,
    ) -> Result<(Value, Vec<(Value, Value)>), Flow> {
        let mut value = self.expr(root, env).await?;
        let mut steps = Vec::with_capacity(indexes.len());
        for index in indexes {
            if !steps.is_empty() {
                self.own_items(&value)?;
            }
            let index = self.expr(index, env).await?;
            let item = self.item(&value, &index).await?;
            steps.push((std::mem::replace(&mut value, item), index));
        }
        Ok((value, steps))
    }

    /// The item that `steps` lead to, now that all that the change needs
    /// is worked out: that may have given a list on the way a second name,
    /// which is to keep its items as they are.
    async fn again(&self, steps: &[(Value, Value)]) -> Eval {
        let mut value = steps[0].0.clone();
        for (_, index) in steps {
            self.own_items(&value)?;
            value = self.item(&value, index).await?;
        }
        Ok(value)
    }

    /// The item of `base` at `index`.
    async fn item(&self, base: &Value, index: &Value) -> Eval {
        match base {
            Value::Object(_) => {
                self.call_method("Map.at", vec![base.clone(), index.clone()])
                    .await
            }
            _ => self.item_now(base, index),
        }
    }

    /// [`Self::item`], of anything but a Map.
    fn item_now(&self, base: &Value, index: &Value) -> Eval {
        Ok(match base {
            Value::Secret(of) => Value::secret(self.item_now(of, index)?),
            Value::List(items) => {
                let items = items.borrow();
                let i = self.index(index, items.len())?;
                items[i].clone()
            }
            Value::Bytes(bytes) => {
                let bytes = bytes.borrow();
                let i = self.index(index, bytes.len())?;
                Value::of_bits(Width::U8, bytes[i].into())
            }
            Value::Range(start, end) => match index {
                Value::Int(i) if (0..range_len(*start, *end)).contains(i) => Value::Int(start + i),
                Value::Int(i) => {
                    return self.fail(format!(
                        "index {i} is out of range (the length is {})",
                        range_len(*start, *end)
                    ));
                }
                _ => return self.fail("indexes are Ints".into()),
            },
            _ => return self.fail("cannot index that".into()),
        })
    }

    /// Give a list items of its own, or a Map's values.
    fn own_items(&self, value: &Value) -> Result<(), Flow> {
        match value {
            Value::Object(map) => match map.get("values") {
                Some(values) => self.own_items(&values),
                None => Ok(()),
            },
            _ => {
                if let Value::List(list) = value {
                    self.leave_walks(list);
                }
                self.charge_change(value)?;
                value.own_items();
                Ok(())
            }
        }
    }

    /// Charge for the copy that a change of `value` makes, if it is a list
    /// or Bytes that shares its items.
    fn charge_change(&self, value: &Value) -> Result<(), Flow> {
        match value.shared_len() {
            Some(len) => self.charge(len),
            None => Ok(()),
        }
    }

    async fn stmt(&self, stmt: &Stmt, env: Option<Env>) -> Eval {
        self.line.set(stmt.pos.line);
        let env = &env;
        let built = stmt.comptime && env.is_none() && self.constants.borrow().is_some();
        match &stmt.kind {
            // What the build worked out: an assert that held, a const's value.
            StmtKind::Expr(_) if built => Ok(Value::Nil),
            StmtKind::Let(name, ..) if built => {
                let value = self
                    .constants
                    .borrow()
                    .as_ref()
                    .and_then(|c| c.get(name).cloned());
                let Some(value) = value else {
                    return self.fail(format!("{name} has no value from the build"));
                };
                self.define(name, value, env);
                Ok(Value::Nil)
            }
            StmtKind::Expr(expr) => self.expr(expr, env).await,
            StmtKind::Let(name, _, expr, _) => {
                let value = self.take(expr, env).await?;
                if expr.is_lent()
                    && let Some(scope) = env
                {
                    scope.loans.borrow_mut().push(name.clone());
                }
                // A global defined again drops what it held.
                if env.is_none()
                    && let Some(old) = self.global(name).filter(|v| v.holds_resource())
                {
                    self.retire(old);
                }
                self.define(name, value, env);
                Ok(Value::Nil)
            }
            StmtKind::Unpack(pattern, value) => {
                // As a match: taking apart a lent variable (or a global,
                // in a block) lends its parts; the top level takes it.
                let lends = env.is_some()
                    && match &value.node {
                        Expr::Var(name) => !is_owned(name, env),
                        _ => stays(value),
                    };
                let is_loan = value.is_lent();
                let value = match lends {
                    true => self.expr(value, env).await?,
                    false => self.take(value, env).await?,
                };
                let parts = Scope::new(None);
                let mut unbound = Vec::new();
                if !self.matches(pattern, &value, &parts, &mut unbound) {
                    return self.fail(format!("{} does not fit this pattern", value.repr()));
                }
                // What the pattern does not name ends here.
                if !lends {
                    self.drop_all(unbound)?;
                }
                drop(value);
                for (name, part) in std::mem::take(&mut *parts.vars.borrow_mut()) {
                    if env.is_none()
                        && let Some(old) = self.global(&name).filter(|v| v.holds_resource())
                    {
                        self.retire(old);
                    }
                    self.define(&name, part, env);
                    if let Some(scope) = env {
                        scope.keeps(name, lends, is_loan);
                    }
                }
                Ok(Value::Nil)
            }
            StmtKind::LetElse(pattern, value, otherwise) => {
                let (subject, lends) = self.subject(value, env).await?;
                let is_loan = value.is_lent();
                let Some((parts, unbound)) = self.fits(pattern, &subject, lends, env) else {
                    // What does not fit ends here, before the else.
                    if !lends {
                        self.drop_value(subject)?;
                    }
                    self.goes(otherwise, risk::PAST);
                    Box::pin(self.block(otherwise, env)).await?;
                    return self.fail("the else of this let did not leave".into());
                };
                self.goes(otherwise, risk::IN);
                drop(subject);
                self.drop_all(unbound)?;
                for (name, part) in std::mem::take(&mut *parts.vars.borrow_mut()) {
                    self.define(&name, part, env);
                    if let Some(scope) = env {
                        scope.keeps(name, lends, is_loan);
                    }
                }
                Ok(Value::Nil)
            }
            // Defined when the block started.
            StmtKind::Fn(_) | StmtKind::Type(_) | StmtKind::Trait(_) | StmtKind::Impl(_) => Ok(Value::Nil),
            // No part of the program: `run_test` runs it.
            StmtKind::Test(..) => Ok(Value::Nil),
            StmtKind::Assign(Target::Var(name), op, value) => {
                let mut value = self.take(value, env).await?;
                let old = self.lookup(name, env);
                if let Some(op) = op {
                    let Some(old) = old else {
                        return self.fail(format!("{name} has no value yet"));
                    };
                    value = self.binary(*op, old, value)?;
                    self.set(name, value, env);
                    return Ok(Value::Nil);
                }
                let global = !is_local(name, env);
                self.set(name, value, env);
                match old {
                    Some(old) if global && old.holds_resource() => self.retire(old),
                    Some(old) => self.drop_value(old)?,
                    None => {}
                }
                Ok(Value::Nil)
            }
            StmtKind::Assign(Target::Index(list, index), op, value) => {
                let (list, index, value) = self.item_to_change(list, index, Some(value), env).await?;
                let mut value = value.expect("it is given one");
                if let Value::Bytes(bytes) = list.open() {
                    let i = self.index(&index, bytes.borrow().len())?;
                    if let Some(op) = op {
                        let old = Value::of_bits(Width::U8, bytes.borrow()[i].into());
                        value = self.binary(*op, old, value)?;
                    }
                    let Value::Sized(Width::U8, byte) = *value.open() else {
                        return self.fail("only U8s go in Bytes".into());
                    };
                    Rc::make_mut(&mut bytes.borrow_mut())[i] = byte as u8;
                    return Ok(Value::Nil);
                }
                if let map @ Value::Object(_) = list {
                    if let Some(op) = op {
                        let old = self
                            .call_method("Map.at", vec![map.clone(), index.clone()])
                            .await?;
                        value = self.binary(*op, old, value)?;
                    }
                    return self.call_method("Map.insert", vec![map, index, value]).await;
                }
                let Value::List(items) = list else {
                    return self.fail("only lists can be assigned into".into());
                };
                if let Err(e) = self.changeable(&items) {
                    return self.fail(e);
                }
                let i = self.index(&index, items.borrow().len())?;
                if let Some(op) = op {
                    let old = items.borrow()[i].clone();
                    value = self.binary(*op, old, value)?;
                }
                let old = std::mem::replace(&mut items.change()[i], value);
                self.drop_value(old)?;
                Ok(Value::Nil)
            }
            StmtKind::Assign(Target::Field(place, field), op, value) => {
                let base = self.expr(place, env).await?;
                let mut value = self.take(value, env).await?;
                let Value::Object(object) = base else {
                    return self.fail(format!("only an object's fields can change, not .{field}"));
                };
                if let Some(op) = op {
                    let Some(old) = object.get(field) else {
                        return self.fail(format!("{} has no field {field}", object.name));
                    };
                    value = self.binary(*op, old, value)?;
                }
                match object.set(field, value) {
                    Some(old) => self.drop_value(old)?,
                    None => return self.fail(format!("{} has no field {field}", object.name)),
                }
                // A method's own object is checked when it returns.
                if !is_self(place) {
                    let name = object.name.clone();
                    self.keep_rules(&name, &Value::Object(object)).await?;
                }
                Ok(Value::Nil)
            }
            StmtKind::Return(value) => {
                let value = match value {
                    Some(value) => self.take(value, env).await?,
                    None => Value::Nil,
                };
                Err(Flow::Return(value))
            }
            StmtKind::Yield(value) => {
                let value = self.take(value, env).await?;
                self.yield_item(value).await?;
                Ok(Value::Nil)
            }
            StmtKind::Contract(contract) => Box::pin(self.contract(contract, env)).await,
            StmtKind::Break => Err(Flow::Break),
            StmtKind::Continue => Err(Flow::Continue),
            StmtKind::ToElse => Err(Flow::ToElse),
        }
    }

    /// `for name in it { body }`, over an Iter: its code runs between
    /// rounds, and ends with the loop, however the loop ends. `expr` is the
    /// whole loop.
    async fn for_iter(
        &self,
        expr: &Expr,
        name: &Rc<str>,
        it: &IterCall,
        body: &Block,
        env: &Option<Env>,
    ) -> Eval {
        let mut running = self.start_iter(it)?;
        while let Some(item) = running.next(self).await {
            let item = item?;
            self.goes(expr, risk::IN);
            // The round owns its item, unless it moves it on, or is lent it.
            let is_lent = it.lends && !item.has_loan();
            let item = if is_lent && it.loans.get() {
                item.loaned()
            } else {
                item
            };
            let scope = Scope::new(env.clone());
            if is_lent && !it.loans.get() {
                scope.lent.borrow_mut().push(name.clone());
            }
            scope.define(name, item);
            let scope = Some(scope);
            self.steps.set(self.steps.get() + 1);
            let mut ended = match self.block(body, &scope).await {
                Ok(value) => self.drop_value(value),
                Err(flow) => Err(flow),
            };
            if !matches!(ended, Err(Flow::Error(_)))
                && let Some(scope) = &scope
                && let Err(e) = self.drop_scope(scope)
            {
                ended = Err(e);
            }
            match ended {
                Ok(()) | Err(Flow::Continue) => {}
                Err(Flow::Break) => {
                    running.stop(self).await?;
                    return Ok(Value::Nil);
                }
                // Nothing drops once the program failed.
                Err(Flow::Error(e)) => return Err(Flow::Error(e)),
                Err(flow) => {
                    running.stop(self).await?;
                    return Err(flow);
                }
            }
        }
        self.goes(expr, risk::PAST);
        Ok(Value::Nil)
    }

    /// Hand `item` to the loop using the Iter whose function is running:
    /// it goes on once the loop asks for the next, or ends (as `return`
    /// would) if the loop ended instead.
    async fn yield_item(&self, item: Value) -> Result<(), Flow> {
        let Some(slot) = self.yielding.borrow().last().cloned() else {
            return self.fail("yield outside an Iter's function".into());
        };
        Yield {
            slot,
            item: Some(item),
        }
        .await
    }

    /// Start running the Iter `it`: its function's code runs as the
    /// items are asked for.
    fn start_iter<'a>(&'a self, it: &IterCall) -> Result<Running<'a>, Flow> {
        let Some(args) = it.args.borrow_mut().take() else {
            return self.fail("this Iter was used already".into());
        };
        let (f, resources) = (it.f.clone(), it.resources);
        Ok(Running {
            run: Box::pin(async move { self.generate(f, args, resources).await }),
            slot: Rc::default(),
            done: false,
        })
    }

    /// Run the function `f` of an Iter: what it yields goes to the loop
    /// using the Iter. One that does not yield hands on the Iter it
    /// returns.
    async fn generate(&self, f: Value, args: Vec<Value>, resources: u64) -> Eval {
        let value = self.apply_now(&f, args, resources).await?;
        let Value::Iter(inner) = value else {
            return Ok(Value::Nil);
        };
        let made = inner.made.take();
        let result = self.hand_on(&inner).await;
        self.done_with(made, result)
    }

    /// Yield the items of the Iter `it` as those of the one whose function is
    /// running.
    async fn hand_on(&self, it: &IterCall) -> Eval {
        let mut inner = self.start_iter(it)?;
        while let Some(item) = inner.next(self).await {
            if let Err(flow) = self.yield_item(item?).await {
                inner.stop(self).await?;
                return match flow {
                    Flow::Return(_) => Ok(Value::Nil),
                    flow => Err(flow),
                };
            }
        }
        Ok(Value::Nil)
    }

    /// Run the function `f`, which writes a Stream, for the Result it ends
    /// with: Ok, unless a `?` in it returned an Err.
    async fn write(&self, f: Value, args: Vec<Value>, resources: u64) -> Eval {
        Ok(match self.apply_now(&f, args, resources).await? {
            Value::Nil => Value::Case("Result.Ok".into(), Some(Held::new(Value::Nil))),
            result => result,
        })
    }

    /// Exchange what a Stream's writer keeps of the interpreter with what
    /// its reader does, whose depth is `depth`.
    fn swap_kept(&self, saved: &mut Saved, depth: u32) {
        let theirs = self.depth.replace(depth + saved.depth);
        saved.depth = theirs - depth;
        saved.line = self.line.replace(saved.line);
    }

    // Expressions.

    /// Evaluate `expr`, counting the step and the nesting. Calls and
    /// binary operators, the way recursion goes, get futures of their own
    /// rather than going through [`Interp::eval`]: each future's code is a
    /// function of its own in the end, and the native stack a level of
    /// recursion takes is what those functions' frames take (a WebAssembly
    /// stack of 1 MiB in the kernel: `crates/engine`).
    ///
    /// [`simple`] expressions, the most common, need no future at all: they
    /// are ready at once.
    fn expr<'a>(&'a self, expr: &'a At<Expr>, env: &'a Option<Env>) -> ExprFut<'a> {
        // `await` only marks the calls in it.
        if let Expr::Await(inner) = &expr.node {
            return self.expr(inner, env);
        }
        match simple(expr) {
            true => ExprFut::Ready(Some(self.now(expr, env))),
            false => ExprFut::Pending(self.nested(expr, env)),
        }
    }

    /// `value`, which `expr` gave, as the checker says code goes on with
    /// it: with a name of its own for a list something else has too, or
    /// with the items of the list its own, as one of them is to change.
    fn shared(&self, expr: &At<Expr>, value: Value) -> Eval {
        if expr.changes() {
            self.own_items(&value)?;
        }
        Ok(match expr.share() {
            Share::No => value,
            Share::IfHeld | Share::Yes => value.second_name(),
        })
    }

    /// Evaluate a [`simple`] expression, counting its steps and nesting as
    /// [`Interp::counted`] does.
    fn now(&self, expr: &At<Expr>, env: &Option<Env>) -> Eval {
        self.step()?;
        if self.depth.get() >= MAX_DEPTH {
            return self.fail("nested too deeply: is there endless recursion?".into());
        }
        Ok(match &expr.node {
            Expr::Nil => Value::Nil,
            Expr::Bool(b) => Value::Bool(*b),
            Expr::Int(n, width) => match Value::of_int(*width, *n) {
                Some(value) => value,
                None => return self.fail(format!("{n} does not fit in {}", width.name())),
            },
            Expr::Float(x) => Value::Float(*x),
            Expr::Char(c, byte) => match byte {
                true => Value::Sized(Width::U8, u64::from(u32::from(*c))),
                false => Value::Char(*c),
            },
            Expr::Str(s) => Value::Str(s.clone()),
            Expr::Var(name) => match self.lookup(name, env) {
                Some(value) => value.seen(),
                None => return self.fail(format!("{name} has no value yet (its definition has not run)")),
            },
            Expr::Case(case) => Value::Case(case.full(), None),
            Expr::Binary(op, left, right) => {
                let depth = self.depth.get();
                self.depth.set(depth + 1);
                let value = self
                    .now(left, env)
                    .and_then(|l| Ok((l, self.now(right, env)?)))
                    .and_then(|(l, r)| self.binary(*op, l, r));
                self.depth.set(depth);
                value?
            }
            _ => unreachable!("not a simple expression"),
        })
        .and_then(|value| self.shared(expr, value))
        .map(|value| if expr.borrows() { value.loaned() } else { value })
    }

    fn step(&self) -> Result<(), Flow> {
        self.steps.set(self.steps.get() + 1);
        if self.steps.get() > self.max_steps && !self.whole.get() {
            return self.fail(format!(
                "stopped after {} steps: is there an endless loop?",
                self.max_steps
            ));
        }
        Ok(())
    }

    /// Evaluate an expression that needs a future.
    fn nested<'a>(&'a self, expr: &'a At<Expr>, env: &'a Option<Env>) -> Fut<'a, Eval> {
        match &expr.node {
            Expr::Call(..) if !expr.borrows() => self.counted(None, self.eval_call(expr, env)),
            Expr::Method(..) if !expr.borrows() => self.counted(None, self.eval_method(expr, env)),
            Expr::Call(..) | Expr::Method(..) => self.counted(None, async move {
                let value = match &expr.node {
                    Expr::Call(..) => self.eval_call(expr, env).await?,
                    _ => self.eval_method(expr, env).await?,
                };
                Ok(value.loaned())
            }),
            Expr::While(..) | Expr::WhileLet(..) | Expr::For(..) => {
                self.counted(None, self.eval_loop(expr, env))
            }
            Expr::Record(name, fields, base, filled) => {
                self.counted(None, self.eval_record(name, fields, base, filled, env))
            }
            Expr::Binary(op, left, right) => self.counted(None, async move {
                let l = self.expr(left, env).await?;
                let r = self.expr(right, env).await?;
                self.binary(*op, l, r)
            }),
            _ => self.counted(Some(expr), self.eval(expr, env)),
        }
    }

    /// `eval`, as one step, and one level of nesting. What it gives is
    /// [`Interp::shared`] as `expr` says, if that is given. (Here, as a
    /// future around `eval`'s would take more of the stack.)
    fn counted<'a>(
        &'a self,
        expr: Option<&'a At<Expr>>,
        eval: impl Future<Output = Eval> + 'a,
    ) -> Fut<'a, Eval> {
        Box::pin(async move {
            self.step()?;
            self.depth.set(self.depth.get() + 1);
            let value = if self.depth.get() > MAX_DEPTH {
                self.fail("nested too deeply: is there endless recursion?".into())
            } else {
                eval.await
            };
            self.depth.set(self.depth.get() - 1);
            match expr {
                Some(expr) => self.shared(expr, value?),
                None => value,
            }
        })
    }

    async fn eval(&self, expr: &At<Expr>, env: &Option<Env>) -> Eval {
        Ok(match &expr.node {
            Expr::Nil
            | Expr::Bool(_)
            | Expr::Int(..)
            | Expr::Float(_)
            | Expr::Char(..)
            | Expr::Str(_)
            | Expr::Var(_)
            | Expr::Case(_)
            | Expr::Await(_) => {
                unreachable!("Interp::expr evaluates these")
            }
            Expr::List(items, owns) if expr.borrows() => {
                // It has no items: nothing that is made here is lent.
                debug_assert!(items.is_empty());
                Value::list_of(Vec::new(), owns.given(resources_in(env))).loaned()
            }
            Expr::List(items, owns) => {
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    match self.take(item, env).await {
                        Ok(value) => values.push(value),
                        Err(flow) => return Err(self.abandon(flow, values)),
                    }
                }
                Value::list_of(values, owns.given(resources_in(env)))
            }
            Expr::Tuple(parts) => {
                let mut values = Vec::with_capacity(parts.len());
                for part in parts {
                    match self.take(part, env).await {
                        Ok(value) => values.push(value),
                        Err(flow) => return Err(self.abandon(flow, values)),
                    }
                }
                Value::tuple(values)
            }
            Expr::Unary(op, operand) => match (op, self.expr(operand, env).await?) {
                (UnOp::Neg, Value::Int(n)) => match n.checked_neg() {
                    Some(n) => Value::Int(n),
                    None => return self.fail("Int overflow".into()),
                },
                (UnOp::Neg, Value::Sized(width, bits)) => match Value::of_int(width, -width.value(bits)) {
                    Some(value) => value,
                    None => return self.fail(format!("{} overflow in -", width.name())),
                },
                (UnOp::Not, value @ (Value::Int(_) | Value::Sized(..))) => {
                    let (width, bits) = value.bits().expect("an integer");
                    Value::of_bits(width, !bits)
                }
                (UnOp::Neg, Value::Float(x)) => Value::Float(-x),
                (UnOp::Not, Value::Bool(b)) => Value::Bool(!b),
                (UnOp::Not, Value::Mask16(bits)) => Value::Mask16(!bits),
                (UnOp::Not, Value::Secret(of)) => Value::secret(match (&*of, of.bits()) {
                    (Value::Bool(b), _) => Value::Bool(!b),
                    (_, Some((width, bits))) => Value::of_bits(width, !bits),
                    _ => return self.fail("bad operand".into()),
                }),
                _ => return self.fail("bad operand".into()),
            },
            Expr::And(left, right) => {
                let asks = self.truth(left, env).await?;
                Value::Bool(self.chooses(expr, asks) && self.truth(right, env).await?)
            }
            Expr::Or(left, right) => {
                let asks = !self.truth(left, env).await?;
                Value::Bool(!self.chooses(expr, asks) || self.truth(right, env).await?)
            }
            Expr::Range(start, end) => match (self.expr(start, env).await?, self.expr(end, env).await?) {
                (Value::Int(start), Value::Int(end)) => Value::Range(start, end),
                _ => return self.fail("ranges are of Ints".into()),
            },
            Expr::Call(..)
            | Expr::Method(..)
            | Expr::Binary(..)
            | Expr::Record(..)
            | Expr::While(..)
            | Expr::WhileLet(..)
            | Expr::For(..) => {
                unreachable!("Interp::nested evaluates these apart, which keeps this one's stack small")
            }
            Expr::Index(base, index) => {
                let held = self.expr(base, env).await?;
                let index = match self.expr(index, env).await {
                    Ok(index) => index,
                    Err(flow) if stays(base) => return Err(flow),
                    Err(flow) => return Err(self.abandon(flow, vec![held])),
                };
                let value = match held.seen() {
                    map @ Value::Object(_) => self.call_method("Map.at", vec![map, index]).await?,
                    list => self.item_now(&list, &index)?,
                };
                self.part_of(expr, base, held, value)?
            }
            Expr::Block(block) | Expr::Body(block) => match self.block(block, env).await {
                Err(Flow::Return(value)) if matches!(expr.node, Expr::Body(_)) => value,
                result => result?,
            },
            Expr::Defer(body, cleanup) => Box::pin(self.deferring(body, cleanup, env)).await?,
            Expr::If(cond, then, otherwise) => {
                let holds = self.truth(cond, env).await?;
                if self.chooses(expr, holds) {
                    let value = self.block(then, env).await?;
                    match otherwise {
                        Some(_) => value,
                        // Without an else, it gives Nil: a resource the
                        // block ended with ends here, as a loop body's.
                        None => {
                            self.drop_value(value)?;
                            Value::Nil
                        }
                    }
                } else if let Some(otherwise) = otherwise {
                    self.expr(otherwise, env).await?
                } else {
                    Value::Nil
                }
            }
            Expr::IfAll(all, otherwise) => match self.expr(all, env).await {
                Err(Flow::ToElse) => self.expr(otherwise, env).await?,
                result => result?,
            },
            Expr::Fn(def) => closure(def, env.clone()),
            Expr::Interp(pieces) => {
                let mut text = String::new();
                for piece in pieces {
                    match piece {
                        Piece::Text(s) => text.push_str(s),
                        Piece::Code(expr) => {
                            let value = self.expr(expr, env).await?;
                            let shown = value.display();
                            if !stays(expr) {
                                self.drop_value(value)?;
                            }
                            let value = shown;
                            self.charge(value.len())?;
                            text.push_str(&value);
                        }
                    }
                    if text.len() > self.max_len {
                        return self.fail(format!("strings can be at most {} MiB", self.max_len >> 20));
                    }
                }
                Value::str(&text)
            }
            Expr::Field(base, field) => {
                let held = self.expr(base, env).await?;
                let value = match held.seen() {
                    Value::Record(record) => match record.fields.iter().find(|(f, _)| f == field) {
                        Some((_, value)) => value.clone(),
                        None => return self.fail(format!("{} has no field {field}", record.name)),
                    },
                    Value::Tuple(tuple) => {
                        match field.parse::<usize>().ok().and_then(|i| tuple.parts.get(i)) {
                            Some(value) => value.clone(),
                            None => return self.fail(format!("this tuple has no part {field}")),
                        }
                    }
                    Value::Object(object) => match object.get(field) {
                        Some(value) => value,
                        None => return self.fail(format!("{} has no field {field}", object.name)),
                    },
                    _ => {
                        return self.fail(format!(
                            "only records, tuples and objects have fields, like .{field}"
                        ));
                    }
                };
                self.part_of(expr, base, held, value)?
            }
            Expr::Match(subject_expr, arms, form) => {
                let (subject, lends) = match form {
                    // It only looks at a variable too.
                    Form::Is if stays(subject_expr) => (self.expr(subject_expr, env).await?, true),
                    _ => self.subject(subject_expr, env).await?,
                };
                if lends && subject.holds_resource() {
                    let lent = self.lend(&subject);
                    let result = self.arms(expr, subject, lends, arms, form, env).await;
                    return self.give_back(lent, result);
                }
                return self.arms(expr, subject, lends, arms, form, env).await;
            }
            Expr::Start(call) => Box::pin(self.start_work(call, env)).await?,
            Expr::Try(inner) => match self.take(inner, env).await? {
                Value::Case(name, Some(value)) if matches!(&*name, "Option.Some" | "Result.Ok") => {
                    self.goes(expr, risk::IN);
                    value.value().clone()
                }
                done @ Value::Case(..) => {
                    self.goes(expr, risk::PAST);
                    return Err(Flow::Return(done));
                }
                _ => return self.fail("? works on an Option or a Result".into()),
            },
        })
    }

    /// `value`, a field or an item that `expr` read from `held`, the value of
    /// `base`: resources made, or lent, just to read it end here.
    fn part_of(&self, expr: &At<Expr>, base: &At<Expr>, held: Value, value: Value) -> Eval {
        let value = match expr.borrows() {
            true => value.loaned(),
            false => value.seen(),
        };
        if held.holds_resource() && !stays(base) {
            self.drop_value(held)?;
        }
        Ok(value)
    }

    /// Evaluate a loop.
    async fn eval_loop(&self, expr: &Expr, env: &Option<Env>) -> Eval {
        Ok(match expr {
            Expr::While(cond, body) => {
                loop {
                    let holds = self.truth(cond, env).await?;
                    if !self.chooses(expr, holds) {
                        break;
                    }
                    match self.block(body, env).await {
                        Ok(value) => self.drop_value(value)?,
                        Err(Flow::Continue) => {}
                        Err(Flow::Break) => break,
                        Err(flow) => return Err(flow),
                    }
                }
                Value::Nil
            }
            Expr::WhileLet(pattern, value_expr, body) => {
                loop {
                    let (subject, lends) = self.subject(value_expr, env).await?;
                    let Some((scope, unbound)) = self.fits(pattern, &subject, lends, env) else {
                        // What does not fit ends here, and so does the loop.
                        self.goes(expr, risk::PAST);
                        if !lends {
                            self.drop_value(subject)?;
                        }
                        break;
                    };
                    self.goes(expr, risk::IN);
                    if !lends && value_expr.is_lent() {
                        scope.names_loan();
                    }
                    let lent = match lends {
                        true => self.lend(&subject),
                        false => Lent::default(),
                    };
                    drop(subject);
                    self.drop_all(unbound)?;
                    let scope = Some(scope);
                    let mut ended = match self.block(body, &scope).await {
                        Ok(value) => self.drop_value(value),
                        Err(flow) => Err(flow),
                    };
                    if !matches!(ended, Err(Flow::Error(_)))
                        && let Some(scope) = &scope
                        && let Err(e) = self.drop_scope(scope)
                    {
                        ended = Err(e);
                    }
                    match self.give_back(lent, ended.map(|()| Value::Nil)) {
                        Ok(_) | Err(Flow::Continue) => {}
                        Err(Flow::Break) => break,
                        Err(flow) => return Err(flow),
                    }
                }
                Value::Nil
            }
            Expr::For(_, iter, _, Some(stream)) => {
                let scope = Scope::new(env.clone());
                let value = self.take(crate::ast::loop_head(iter), env).await?;
                scope.define(&crate::ast::LOOP_STREAM.into(), value);
                let result = self.expr(stream, &Some(scope.clone())).await;
                // The Stream ends with the loop, unless the program failed.
                if !matches!(result, Err(Flow::Error(_))) {
                    self.drop_scope(&scope)?;
                }
                result?
            }
            Expr::For(name, iter, body, _) => {
                let iterated = self.expr(iter, env).await?;
                // A list of resources made just to loop over ends after
                // the loop, however it ends; its items are lent to it.
                let temp = (!stays(crate::ast::loop_head(iter)) && iterated.holds_resource())
                    .then(|| iterated.clone());
                let is_secret = matches!(iterated, Value::Secret(_));
                let result = match iterated.open().seen() {
                    // A list is walked where it is.
                    Value::List(list) => {
                        let len = list.borrow().len();
                        self.charge(len)?;
                        let walking = self.walk(list);
                        let backwards = **name == *crate::rules::BACKWARDS;
                        let items = (0..len).map(|i| walking.item(if backwards { len - 1 - i } else { i }));
                        let result = self.rounds(expr, name, items, body, env).await;
                        drop(walking);
                        self.give_back(Lent::default(), result)
                    }
                    Value::Bytes(bytes) => {
                        let bytes = bytes.borrow().clone();
                        self.charge(bytes.len())?;
                        let items = bytes.iter().map(|&b| {
                            let item = Value::of_bits(Width::U8, b.into());
                            if is_secret { Value::secret(item) } else { item }
                        });
                        self.rounds(expr, name, items, body, env).await
                    }
                    Value::Range(start, end) => {
                        let items = (start..end).map(Value::Int);
                        self.rounds(expr, name, items, body, env).await
                    }
                    Value::Str(s) => {
                        self.charge(s.len())?;
                        self.rounds(expr, name, s.chars().map(Value::Char), body, env)
                            .await
                    }
                    Value::Iter(it) => {
                        let made = it.made.take();
                        let result = self.for_iter(expr, name, &it, body, env).await;
                        return self.done_with(made, result);
                    }
                    _ => return self.fail("cannot loop over that".into()),
                };
                let temp = temp.into_iter().collect();
                match result {
                    Ok(value) => self.drop_all(temp).map(|()| value)?,
                    Err(flow) => return Err(self.abandon(flow, temp)),
                }
            }
            _ => unreachable!("a loop"),
        })
    }

    /// The rounds of the loop `expr`, `for name in items { body }`.
    async fn rounds(
        &self,
        expr: &Expr,
        name: &Rc<str>,
        items: impl Iterator<Item = Value>,
        body: &Block,
        env: &Option<Env>,
    ) -> Eval {
        for item in items {
            self.goes(expr, risk::IN);
            // A scope for each round, so closures keep their round's item.
            let scope = Scope::new(env.clone());
            // Lent its item: a match on it, or a let taking it
            // apart, only looks.
            scope.lent.borrow_mut().push(name.clone());
            scope.define(name, item);
            self.steps.set(self.steps.get() + 1);
            match self.block(body, &Some(scope)).await {
                Ok(value) => self.drop_value(value)?,
                Err(Flow::Continue) => {}
                Err(Flow::Break) => return Ok(Value::Nil),
                Err(flow) => return Err(flow),
            }
        }
        self.goes(expr, risk::PAST);
        Ok(Value::Nil)
    }

    /// Evaluate a call.
    async fn eval_call(&self, expr: &Expr, env: &Option<Env>) -> Eval {
        Ok(match expr {
            Expr::Call(callee, args, new) => {
                let resources = args.resources(resources_in(env));
                let args: Vec<&At<Expr>> = args.all();
                if let Some(f) = new {
                    return self.call_global(f, &args, resources, env).await;
                }
                match &callee.node {
                    Expr::Var(name) => self.call_named(name, &args, resources, env).await?,
                    Expr::Case(case) => {
                        let held = self.take(args[0], env).await?;
                        Value::Case(case.full(), Some(Held::new(held)))
                    }
                    _ => {
                        let f = self.expr(callee, env).await?;
                        self.call_value(&f, &args, 0, env).await?
                    }
                }
            }
            _ => unreachable!("a call"),
        })
    }

    /// The whole names of the cases of the enum `name`, in order.
    fn cases_of(&self, name: &str) -> Rc<[Rc<str>]> {
        self.types.borrow().cases.get(name).cloned().unwrap_or_default()
    }

    /// Which of its enum's cases `value` is, from 0.
    fn case_index(&self, value: &Value) -> Option<i64> {
        let Value::Case(case, _) = value else {
            return None;
        };
        i64::try_from(self.place_of(case)?).ok()
    }

    /// Where the case with this whole name is in its enum, from 0.
    fn place_of(&self, case: &str) -> Option<usize> {
        let cases = self.cases_of(case.rsplit_once('.')?.0);
        cases.iter().position(|c| **c == *case)
    }

    /// Which of two values comes first, as `<` and `sort` have it (see
    /// [`compare`]): cases go in the order they are declared.
    pub fn compare(
        &self,
        a: &Value,
        b: &Value,
        floats: Floats,
        work: &mut usize,
    ) -> Result<Option<Ordering>, &'static str> {
        let cases = |a: &str, b: &str| self.place_of(a).cmp(&self.place_of(b));
        compare(a, b, floats, &cases, work)
    }

    /// Evaluate a method call.
    async fn eval_method(&self, expr: &Expr, env: &Option<Env>) -> Eval {
        Ok(match expr {
            Expr::Method(_, _, _, Callee::Cases(of)) => {
                let cases = self.cases_of(of);
                Value::list(cases.iter().map(|case| Value::Case(case.clone(), None)).collect())
            }
            Expr::Method(receiver, name, args, chosen) => {
                // What the checker chose: a later method of the same name
                // does not change what this code calls.
                let resources = args.resources(resources_in(env));
                let args = args.all();
                let mut all: Vec<&At<Expr>> = Vec::with_capacity(args.len() + 1);
                if !matches!(chosen, Callee::Static(_)) {
                    all.push(receiver);
                }
                all.extend(args);
                match chosen {
                    Callee::Cases(_) => unreachable!("has no receiver"),
                    Callee::CaseIndex => {
                        let passed = self.args_for(&all, |_| false, env).await?;
                        let value = match self.case_index(&passed.values[0]) {
                            Some(index) => Ok(Value::Int(index)),
                            None => self.fail("not a case".into()),
                        };
                        self.after(passed.made, value)?
                    }
                    Callee::Method(f) | Callee::Static(f) => {
                        self.call_global(f, &all, resources, env).await?
                    }
                    Callee::Builtin => {
                        let passed = self.args_for(&all, |i| builtins::owns(name, i), env).await?;
                        let value = self.call_builtin(name, passed.values, 0).await;
                        self.after(passed.made, value)?
                    }
                    // A trait's method: the one of the type the receiver
                    // has, now. Trait methods lend all their parameters.
                    Callee::Trait(name) => {
                        let passed = self.args_for(&all, |_| false, env).await?;
                        let method: Rc<str> = match self.type_key(&passed.values[0]) {
                            Some(key) => format!("{key}.{name}").into(),
                            None => return self.fail(format!("a function has no method {name}")),
                        };
                        let value = match self.global(&method) {
                            Some(f) => self.apply(&f, passed.values, 0).await,
                            None => return self.fail(format!("no method {method}")),
                        };
                        self.after(passed.made, value)?
                    }
                }
            }
            _ => unreachable!("a method call"),
        })
    }

    /// The arm of the match `expr` that fits `subject`, evaluated.
    async fn arms(
        &self,
        expr: &Expr,
        subject: Value,
        lends: bool,
        arms: &[Arm],
        form: &Form,
        env: &Option<Env>,
    ) -> Eval {
        let line = self.line.get();
        for (i, arm) in arms.iter().enumerate() {
            if let Some((scope, unbound)) = self.fits(&arm.pattern, &subject, lends, env) {
                if let Some(guard) = &arm.guard {
                    self.line.set(arm.pos.line);
                    // The guard only looks at what the pattern names.
                    let names = scope.vars.borrow().iter().map(|(n, _)| n.clone()).collect();
                    let lent = scope.lent.replace(names);
                    let passes = self.truth(guard, &Some(scope.clone())).await;
                    scope.lent.replace(lent);
                    self.line.set(line);
                    match passes {
                        Ok(true) => {}
                        Ok(false) => {
                            self.goes(expr, risk::guard_fails(i));
                            continue;
                        }
                        // Leaving ends the value matched.
                        Err(flow) => {
                            return Err(match lends {
                                true => flow,
                                false => self.abandon(flow, vec![subject]),
                            });
                        }
                    }
                }
                self.goes(expr, risk::arm(i));
                if !lends && matches!(expr, Expr::Match(subject, ..) if subject.is_lent()) {
                    scope.names_loan();
                }
                drop(subject);
                self.drop_all(unbound)?;
                self.line.set(arm.pos.line);
                let scope = Some(scope);
                let mut value = self.take(&arm.body, &scope).await;
                // Without an else, nothing takes the value.
                if *form == Form::IfLet
                    && let Ok(made) = value
                {
                    value = self.drop_value(made).map(|()| Value::Nil);
                }
                if !matches!(value, Err(Flow::Error(_)))
                    && let Some(scope) = &scope
                    && let Err(e) = self.drop_scope(scope)
                {
                    value = Err(e);
                }
                self.line.set(line);
                return value;
            }
        }
        self.fail(format!("no arm of this match fits {}", subject.repr()))
    }

    /// The value a match or a `while let` matches, and whether it only
    /// looks at it: what it names in a field, a global or a lent variable
    /// is lent to its body. Otherwise it takes the value.
    async fn subject(&self, expr: &At<Expr>, env: &Option<Env>) -> Result<(Value, bool), Flow> {
        let lends = match &expr.node {
            Expr::Var(name) => !is_owned(name, env),
            _ => stays(expr),
        };
        let value = match lends {
            true => self.expr(expr, env).await?,
            false => self.take(expr, env).await?,
        };
        Ok((value, lends))
    }

    /// If `subject` fits `pattern`: a scope with the pattern's names (lent
    /// if `lends`), and the resources it does not name, which end now
    /// (none if it lends). Those it names are the scope's.
    fn fits(
        &self,
        pattern: &Pattern,
        subject: &Value,
        lends: bool,
        env: &Option<Env>,
    ) -> Option<(Env, Vec<Value>)> {
        let scope = Scope::new(env.clone());
        let mut unbound = Vec::new();
        if !self.matches(pattern, subject, &scope, &mut unbound) {
            return None;
        }
        if lends {
            let names = scope.vars.borrow().iter().map(|(n, _)| n.clone()).collect();
            *scope.lent.borrow_mut() = names;
            unbound.clear();
        }
        Some((scope, unbound))
    }

    /// Whether `value` fits `pattern`; if it does, its names are defined
    /// in `scope`, and the parts holding resources that it does not name
    /// are added to `unbound`, in order.
    fn matches(&self, pattern: &Pattern, value: &Value, scope: &Env, unbound: &mut Vec<Value>) -> bool {
        match (pattern, value) {
            (Pattern::Any, value) => {
                if value.holds_resource() {
                    unbound.push(value.clone());
                }
                true
            }
            (Pattern::Bind(name), value) => {
                scope.define(name, value.clone());
                true
            }
            (Pattern::Int(n), value @ (Value::Int(_) | Value::Sized(..))) => {
                value.int().is_some_and(|(_, m)| *n == m)
            }
            (Pattern::Char(c), Value::Char(d)) => c == d,
            // One of a byte: the checker made sure it is ASCII.
            (Pattern::Char(c), Value::Sized(..)) => {
                value.int() == Some((Width::U8, i128::from(u32::from(*c))))
            }
            // What a pattern named, or left out, before it did not fit is
            // forgotten.
            (Pattern::Or(either), value) => {
                let names = either[0].names();
                if names.is_empty() {
                    if !either
                        .iter()
                        .any(|p| self.matches(p, value, scope, &mut Vec::new()))
                    {
                        return false;
                    }
                    if value.holds_resource() {
                        unbound.push(value.clone());
                    }
                    return true;
                }
                either.iter().any(|pattern| {
                    let inner = Scope::new(None);
                    let mut left_out = Vec::new();
                    if !self.matches(pattern, value, &inner, &mut left_out) {
                        return false;
                    }
                    unbound.append(&mut left_out);
                    let vars = inner.vars.borrow();
                    for name in &names {
                        let (_, value) = vars.iter().find(|(n, _)| n == *name).expect("each names it");
                        scope.define(name, value.clone());
                    }
                    true
                })
            }
            (Pattern::Range(range), Value::Char(c)) => range.contains(u32::from(*c).into()),
            (Pattern::Range(range), value @ (Value::Int(_) | Value::Sized(..))) => {
                value.int().is_some_and(|(_, n)| range.contains(n))
            }
            (Pattern::Str(s), Value::Str(t)) => s == t,
            (Pattern::Bool(b), Value::Bool(c)) => b == c,
            (Pattern::Case(name, inner), Value::Case(case, holds)) => {
                name.full() == *case
                    && match (inner, holds) {
                        (Some(inner), Some(holds)) => self.matches(inner, holds.value(), scope, unbound),
                        (None, _) => true,
                        (Some(_), None) => false,
                    }
            }
            (Pattern::Fields(pattern), Value::Record(record)) => {
                self.matches_fields(pattern, record, scope, unbound)
            }
            (Pattern::Fields(pattern), Value::Case(case, Some(held))) => {
                matches!(&pattern.name, Maker::Case(name) if name.full() == *case)
                    && held
                        .fields()
                        .is_some_and(|record| self.matches_fields(pattern, record, scope, unbound))
            }
            (Pattern::Tuple(patterns), Value::Tuple(tuple)) => {
                patterns.len() == tuple.parts.len()
                    && patterns
                        .iter()
                        .zip(tuple.parts.iter())
                        .all(|(pattern, part)| self.matches(pattern, part, scope, unbound))
            }
            _ => false,
        }
    }

    /// Whether the fields of `record` fit those of `pattern`, as
    /// [`Self::matches`]. In the order the type defines them, whatever
    /// order the pattern has: what a match drops, it drops in that order.
    fn matches_fields(
        &self,
        pattern: &FieldsPattern,
        record: &Record,
        scope: &Env,
        unbound: &mut Vec<Value>,
    ) -> bool {
        record
            .fields
            .iter()
            .all(|(field, value)| self.matches(pattern.field(field), value, scope, unbound))
    }

    async fn truth(&self, expr: &At<Expr>, env: &Option<Env>) -> Result<bool, Flow> {
        match self.expr(expr, env).await? {
            Value::Bool(b) => Ok(b),
            _ => self.fail("conditions are Bools".into()),
        }
    }

    /// An index into something `len` long.
    fn index(&self, index: &Value, len: usize) -> Result<usize, Flow> {
        match index {
            Value::Int(i) if *i >= 0 && (*i as u64) < len as u64 => Ok(*i as usize),
            Value::Int(i) => self.fail(format!("index {i} is out of range (the length is {len})")),
            _ => self.fail("indexes are Ints".into()),
        }
    }

    async fn call_named(&self, name: &str, args: &[&At<Expr>], resources: u64, env: &Option<Env>) -> Eval {
        match self.lookup(name, env) {
            Some(f) => self.call_value(&f, args, resources, env).await,
            None => self.call_unbound(name, args, resources, env).await,
        }
    }

    /// The list (or Map) `list` that is to change at `index`, the index, and
    /// `new`, the value for there. They are worked out in this order, and
    /// then the list is found once more if that may have moved it.
    async fn item_to_change(
        &self,
        list: &At<Expr>,
        index: &At<Expr>,
        new: Option<&At<Expr>>,
        env: &Option<Env>,
    ) -> Result<(Value, Value, Option<Value>), Flow> {
        let args = [Some(index), new];
        let args: Vec<&At<Expr>> = args.into_iter().flatten().collect();
        let late = |(_, indexes): &(_, Vec<_>)| crate::ast::shares_late(indexes, &args);
        let (list, steps) = match list.steps().filter(late) {
            Some((root, indexes)) => Box::pin(self.steps_to(root, &indexes, env)).await?,
            None => (self.expr(list, env).await?, Vec::new()),
        };
        // A Map keeps its key.
        let index = self.take(index, env).await?;
        let new = match new {
            Some(new) => Some(self.take(new, env).await?),
            None => None,
        };
        let list = match steps.is_empty() {
            true => list,
            false => Box::pin(self.again(&steps)).await?,
        };
        self.charge_change(&list)?;
        Ok((list, index, new))
    }

    /// `take(list[index])`, or `replace(list[index], new)`: what was there.
    async fn change_item(
        &self,
        list: &At<Expr>,
        index: &At<Expr>,
        new: Option<&At<Expr>>,
        env: &Option<Env>,
    ) -> Eval {
        let (list, index, new) = self.item_to_change(list, index, new, env).await?;
        if let Value::Secret(bytes) = &list {
            let open = new.map(|new| new.open().clone());
            return self.replace_item(bytes, &index, open).map(Value::secret);
        }
        self.replace_item(&list, &index, new)
    }

    /// Put `new`, or what `take` leaves, at `index` in `list`: what was there.
    fn replace_item(&self, list: &Value, index: &Value, new: Option<Value>) -> Eval {
        match (list, new) {
            (Value::List(items), new) => {
                if let Err(e) = self.changeable(items) {
                    return self.fail(e);
                }
                let i = self.index(index, items.borrow().len())?;
                let item = &mut items.change()[i];
                let new = new.unwrap_or_else(|| item.emptied());
                Ok(std::mem::replace(item, new))
            }
            (Value::Bytes(bytes), Some(Value::Sized(Width::U8, byte))) => {
                let i = self.index(index, bytes.borrow().len())?;
                let byte = std::mem::replace(&mut Rc::make_mut(&mut bytes.borrow_mut())[i], byte as u8);
                Ok(Value::of_bits(Width::U8, byte.into()))
            }
            _ => self.fail("only an item of a list can be taken".into()),
        }
    }

    /// Call `name`, which is no variable: a place form, `drop` or
    /// a built-in. A future of its own, so that calling a function does not
    /// take the stack these need.
    fn call_unbound<'a>(
        &'a self,
        name: &'a str,
        args: &'a [&'a At<Expr>],
        resources: u64,
        env: &'a Option<Env>,
    ) -> Fut<'a, Eval> {
        Box::pin(async move {
            if builtins::is_place_form(name, args.len()) {
                // `take(x.f)`, `replace(x.f, new)`: change the place, for
                // what it held.
                // The place's object first, then the new value, as for an
                // assignment: nothing is taken until both are known.
                if let Expr::Index(list, index) = &args[0].node {
                    return self.change_item(list, index, args.get(1).copied(), env).await;
                }
                let object = match &args[0].node {
                    Expr::Field(base, field) => match self.expr(base, env).await? {
                        Value::Object(object) => Some(object),
                        _ => {
                            return self.fail(format!("only an object's fields can change, not .{field}"));
                        }
                    },
                    _ => None,
                };
                let new = match args.get(1) {
                    Some(value) => Some(self.take(value, env).await?),
                    None => None,
                };
                match &args[0].node {
                    Expr::Var(var) => {
                        let Some(old) = self.lookup(var, env) else {
                            return self.fail(format!("{var} has no value yet"));
                        };
                        self.set(var, new.unwrap_or_else(|| old.emptied()), env);
                        Ok(old)
                    }
                    Expr::Field(_, field) => {
                        let object = object.expect("an object");
                        let new = new.or_else(|| object.get(field).map(|old| old.emptied()));
                        match new.and_then(|new| object.set(field, new)) {
                            Some(old) => Ok(old),
                            None => self.fail(format!("{} has no field {field}", object.name)),
                        }
                    }
                    _ => self.fail(format!("{name} changes a variable, a field or an item")),
                }
            } else if name == "drop" && args.len() == 1 {
                // `drop(x)`: end the resource now.
                let value = self.take(args[0], env).await?;
                self.drop_value(value)?;
                Ok(Value::Nil)
            } else {
                // `__host(import, owns, args...)`: `owns` says which of the
                // arguments the import takes for good.
                let host_owns = match (name == crate::module::HOST, args.get(1).map(|a| &a.node)) {
                    (true, Some(Expr::Int(owns, _))) => Some(*owns as u64),
                    _ => None,
                };
                let owns = |i: usize| match host_owns {
                    Some(owns) => i >= 2 && owns >> (i - 2).min(63) & 1 == 1,
                    None => builtins::owns(name, i),
                };
                let passed = self.args_for(args, owns, env).await?;
                let value = self.call_builtin(name, passed.values, resources).await;
                self.after(passed.made, value)
            }
        })
    }

    /// Evaluate a record: what `name` makes, of its `fields`, a `base` and
    /// defaults.
    async fn eval_record(
        &self,
        name: &Maker,
        fields: &[(Rc<str>, At<Expr>)],
        base: &Option<Box<At<Expr>>>,
        filled: &Option<Box<Filled>>,
        env: &Option<Env>,
    ) -> Eval {
        let types = self.types.borrow().clone();
        let order = match name {
            Maker::Record(name) => types.records.get(name),
            Maker::Case(case) => types.case_fields.get(&case.full()),
        };
        let order = order.cloned().unwrap_or_else(|| Rc::new([]));
        let mut values: Vec<Option<Value>> = vec![None; order.len()];
        for (field, expr) in fields.iter().chain(Filled::defaults(filled)) {
            let value = match self.take(expr, env).await {
                Ok(value) => value,
                Err(flow) => {
                    let taken = values.into_iter().flatten().filter(Value::holds_resource);
                    return Err(self.abandon(flow, taken.collect()));
                }
            };
            if let Some(i) = order.iter().position(|f| f == field) {
                values[i] = Some(value);
            }
        }
        let base: Option<Vec<Value>> = match base {
            Some(base) => match self.expr(base, env).await? {
                Value::Record(base) => Some(base.fields.iter().map(|(_, v)| v.second_name()).collect()),
                Value::Object(base) => Some(
                    base.fields
                        .borrow()
                        .iter()
                        .map(|(_, v)| v.second_name())
                        .collect(),
                ),
                _ => return self.fail("only a record or an object can follow ..".into()),
            },
            None => None,
        };
        self.charge(order.len())?;
        let mut out = Vec::with_capacity(order.len());
        for (i, (field, value)) in order.iter().zip(values).enumerate() {
            let value = match (value, &base) {
                (Some(value), _) => value,
                (None, Some(base)) if base.len() == order.len() => base[i].clone(),
                _ => return self.fail(format!("{name} has no value for {field}")),
            };
            out.push((field.clone(), value));
        }
        let made = match name {
            Maker::Case(case) => Value::Case(case.full(), Some(Held::with_fields(case, out.into()))),
            Maker::Record(name) if types.classes.contains(name) => Value::Object(Rc::new(Object {
                name: name.clone(),
                fields: RefCell::new(out.into()),
                resource: types.resources.contains(name),
                resources: filled
                    .as_ref()
                    .map_or(0, |filled| resource_args(&filled.resources, resources_in(env))),
                lent: Default::default(),
            })),
            Maker::Record(name) => Value::record(name.clone(), out.into()),
        };
        if let (Maker::Record(name), Value::Object(object)) = (name, &made)
            && &**name == LOCK
        {
            self.note_lock(object);
        }
        if let Maker::Record(name) = name {
            self.keep_rules(name, &made).await?;
        }
        Ok(made)
    }

    fn note_lock(&self, lock: &Rc<Object>) {
        let mut locks = self.locks.borrow_mut();
        if locks.len() == locks.capacity() {
            locks.retain(|lock| lock.strong_count() > 0);
        }
        locks.push(Rc::downgrade(lock));
    }

    /// An input failed, and its tasks with it: none has a Lock now, or waits
    /// for one.
    pub fn free_locks(&self) {
        for lock in self.locks.take().iter().filter_map(Weak::upgrade) {
            for (field, value) in lock.fields.borrow_mut().iter_mut() {
                if &**field == LINE {
                    *value = Value::list(Vec::new());
                }
            }
            self.note_lock(&lock);
        }
    }

    /// Fail if `contract` does not hold. Apart from the other statements, as
    /// what it needs of the stack would add to each call's.
    async fn contract(&self, contract: &Contract, env: &Option<Env>) -> Eval {
        if self.truth(&contract.condition, env).await? {
            return Ok(Value::Nil);
        }
        let (before, after) = contract.failure();
        let mut message = String::new();
        for (i, text) in before.iter().enumerate() {
            message.push_str(text);
            if let Some((_, value)) = contract.shown.get(i) {
                let shown = self.expr(value, env).await?.repr();
                message.push_str(&clip(shown, MAX_SHOWN));
            }
        }
        message.push_str(after);
        let mut error = self.error(message);
        error.contract = true;
        Err(Flow::Error(error))
    }

    /// Call the method `name`, which the syntax being run stands for.
    async fn call_method(&self, name: &str, args: Vec<Value>) -> Eval {
        match self.global(name) {
            Some(f) => Box::pin(self.apply(&f, args, 0)).await,
            None => self.fail(format!("no method {name}")),
        }
    }

    /// Fail if `value`, of the type `name`, breaks one of its rules.
    async fn keep_rules(&self, name: &str, value: &Value) -> Result<(), Flow> {
        let keeper = self.types.borrow().keepers.get(name).cloned();
        if let Some(keeper) = keeper {
            self.call_method(&keeper, vec![value.clone()]).await?;
        }
        Ok(())
    }

    /// Call the global function `name`.
    async fn call_global(&self, name: &str, args: &[&At<Expr>], resources: u64, env: &Option<Env>) -> Eval {
        match self.global(name) {
            Some(f) => self.call_value(&f, args, resources, env).await,
            None => self.fail(format!("no function {name}")),
        }
    }

    /// Call the function `f` with `args`, moving them into its `own`
    /// parameters and lending them to the rest.
    async fn call_value(&self, f: &Value, args: &[&At<Expr>], resources: u64, env: &Option<Env>) -> Eval {
        let def = match f {
            Value::Fn(closure) => Some(closure.def.clone()),
            _ => None,
        };
        let params = def.as_deref().map_or(&[][..], |def| &def.params[..]);
        let passed = self
            .args_for(args, |i| params.get(i).is_some_and(|p| p.own), env)
            .await?;
        let value = self.apply(f, passed.values, resources).await;
        self.after(passed.made, value)
    }

    /// Drop each of `values`, the last first.
    pub(crate) fn drop_all(&self, values: Vec<Value>) -> Result<(), Flow> {
        let mut first = Ok(());
        for value in values.into_iter().rev() {
            let dropped = self.drop_value(value);
            if first.is_ok() {
                first = dropped;
            }
        }
        first
    }

    /// `resources` says whether it is given functions that give back some.
    async fn call_builtin(&self, name: &str, mut args: Vec<Value>, resources: u64) -> Eval {
        if name == crate::module::HOST
            && let Some(host) = self.host.clone()
            && let Some(Value::Int(import)) = args.first()
        {
            let import = *import as u32;
            // The import's index, and which arguments it owns.
            let owned = args.drain(..2.min(args.len())).nth(1);
            let owned = owned.map_or(0, |mask| if let Value::Int(mask) = mask { mask } else { 0 });
            let lent: Vec<Value> = (args.iter().enumerate())
                .filter(|(i, arg)| owned >> i & 1 == 0 && arg.holds_resource())
                .map(|(_, arg)| arg.clone())
                .collect();
            self.charge(args.iter().map(size).sum())?;
            return match host.call(import, args) {
                Ok(Called::Done(value)) => Ok(value),
                Ok(Called::UnderWay(call)) => {
                    if host.can_cancel(import) {
                        self.tasks.borrow_mut().can_cancel.insert(call);
                    }
                    self.wait_host(call, &lent).await
                }
                Err(message) => self.fail(message),
            };
        }
        match name {
            "yield_now" => return self.yield_now().await,
            "__finish" => {
                let stops = self.finish_first(matches!(args[0], Value::Bool(true)));
                return Ok(Value::Bool(stops));
            }
            "__stop_others" => {
                if let Value::Int(cleanup) = args[0] {
                    self.tasks.borrow_mut().stop_others(cleanup);
                }
                return Ok(Value::Nil);
            }
            "__cleanup_limit" => return Ok(Value::Int(self.tasks.borrow().cleanup_limit())),
            "__cleanup_over" => {
                self.tasks.borrow_mut().cleanup_over();
                return Ok(Value::Nil);
            }
            "__done" | "__result" | "__end" => {
                return match args.first() {
                    Some(Value::Started(work)) => self.of_work(name, work),
                    _ => self.fail(format!("{name}: expected a task")),
                };
            }
            "__look" => return self.look(matches!(args[0], Value::Bool(true))).await,
            "at_once" => {
                let fs = match &args[0] {
                    Value::List(fs) => fs.borrow().to_vec(),
                    _ => return self.fail("at_once: expected a list of functions".into()),
                };
                return self.at_once(fs, resources != 0).await;
            }
            "__written" | "__item" | "__outcome" | "__stop" => {
                let Some(Value::Writer(writer)) = args.first().cloned() else {
                    return self.fail(format!("{name}: expected a Stream's writer"));
                };
                return match name {
                    "__written" => writer.read(self).await.map(Value::Bool),
                    "__stop" => writer.stop(self).map(|()| Value::Nil),
                    _ => match writer.given.take() {
                        Some(value) => Ok(value),
                        None => self.fail("a Stream's writer gave nothing".into()),
                    },
                };
            }
            _ => {}
        }
        let Some(builtin) = builtins::find(name) else {
            return self.fail(format!("{name} has no value yet (its definition has not run)"));
        };
        if builtin.walks {
            self.charge(args.iter().map(size).sum())?;
        }
        if builtins::changes(name) {
            self.charge_change(&args[0])?;
        }
        // What is made of a secret is one.
        let is_secret = builtins::calculates_with_secret(name, &args);
        if is_secret {
            args = args.iter().map(|arg| arg.open().clone()).collect();
        }
        match (builtin.run)(self, args) {
            Ok(value) if is_secret && name != "len" && !matches!(value, Value::Nil) => {
                Ok(Value::secret(value))
            }
            Ok(value) => Ok(value),
            Err(message) => self.fail(format!("{name}: {message}")),
        }
    }

    /// Call the function `f`, which cannot suspend (the checker made
    /// sure): a `drop` or an `eq`.
    fn call_once(&self, f: &Value, args: Vec<Value>, resources: u64) -> Eval {
        let mut call = pin!(self.apply(f, args, resources));
        match call.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(value) => value,
            Poll::Pending => self.fail("a method that cannot suspend did".into()),
        }
    }

    /// Call the function `f`. One whose result is an Iter makes it, and
    /// runs as it is used; so does one that writes a Stream.
    ///
    /// In this call, its type parameters `resources` (as bits) stand for
    /// resources.
    async fn apply(&self, f: &Value, args: Vec<Value>, resources: u64) -> Eval {
        if let Value::Fn(closure) = f
            && crate::ast::writes_stream(&closure.def).is_some()
        {
            let writer = Writer {
                call: RefCell::new(Some((f.clone(), args, resources))),
                ..Writer::default()
            };
            let fields = vec![
                ("writer".into(), Value::Writer(Rc::new(writer))),
                ("ended".into(), Value::Bool(false)),
            ];
            return Ok(Value::Object(Rc::new(Object {
                name: crate::check::STREAM.into(),
                fields: RefCell::new(fields.into()),
                resource: true,
                // Its drop has no items at hand.
                resources: 0,
                lent: Default::default(),
            })));
        }
        if let Value::Fn(closure) = f
            && makes_iter(&closure.def)
        {
            let lends = closure.def.lends(
                |i| param_bit(i as usize) & resources != 0,
                |i| matches!(&args[i], Value::Iter(it) if it.lends),
            );
            return Ok(Value::Iter(Rc::new(IterCall {
                lends,
                loans: Cell::default(),
                f: f.clone(),
                args: RefCell::new(Some(args)),
                made: RefCell::default(),
                resources,
            })));
        }
        if let Value::Fn(closure) = f {
            for (at, arg) in args.iter().enumerate() {
                if let Value::Iter(it) = arg
                    && it.lends
                    && closure.def.gives_items(at)
                {
                    it.loans.set(true);
                }
            }
        }
        self.apply_now(f, args, resources).await
    }

    /// Run the function `f`'s code.
    async fn apply_now(&self, f: &Value, args: Vec<Value>, resources: u64) -> Eval {
        let Value::Fn(f) = f else {
            return self.fail("only functions can be called".into());
        };
        let def = &f.def;
        if args.len() != def.params.len() {
            return self.fail(format!(
                "expected {} arguments, got {}",
                def.params.len(),
                args.len()
            ));
        }
        self.goes(&**def, risk::IN);
        // A function made in another's code is in that call still.
        let resources = resources | resources_in(&f.env);
        let scope = Scope::of_call(f.env.clone(), resources);
        let changes = def.keeps.get().then(|| args[0].clone());
        for (param, arg) in def.params.iter().zip(args) {
            if !param.own {
                scope.lent.borrow_mut().push(param.name.clone());
            }
            scope.define(&param.name, arg);
        }
        let caller_line = self.line.get();
        self.depth.set(self.depth.get() + 1);
        let whole = def
            .name
            .as_deref()
            .is_some_and(|name| name.starts_with("Map.") && WHOLE.contains(&name));
        let deepest = MAX_DEPTH - if whole { WHOLE_DEPTH } else { 0 };
        let outer = self.whole.replace(whole || self.whole.get());
        let result = if self.depth.get() > deepest {
            self.fail("nested too deeply: is there endless recursion?".into())
        } else {
            let result = self.block_in(&def.body, &Some(scope)).await;
            match changes {
                Some(object) if matches!(result, Ok(_) | Err(Flow::Return(_))) => {
                    let name = self.type_key(&object).unwrap_or_default();
                    Box::pin(self.keep_rules(&name, &object)).await.and(result)
                }
                _ => result,
            }
        };
        self.whole.set(outer);
        self.depth.set(self.depth.get() - 1);
        self.line.set(caller_line);
        match result {
            Ok(value) | Err(Flow::Return(value)) => Ok(value),
            Err(Flow::Error(mut e)) => {
                if e.frames.len() < 8 && !def.is_check() {
                    e.frames.push(Frame {
                        def: def.clone(),
                        line: e.line,
                    });
                }
                e.line = caller_line;
                Err(Flow::Error(e))
            }
            Err(flow) => Err(flow),
        }
    }

    pub fn binary(&self, op: BinOp, l: Value, r: Value) -> Result<Value, Flow> {
        use Value::{Float, Str};
        // What is made of a secret is one.
        if let (Value::Secret(_), _) | (_, Value::Secret(_)) = (&l, &r) {
            let made = self.binary(op, l.open().clone(), r.open().clone())?;
            return Ok(Value::secret(made));
        }
        if let (Some((width, a)), Some((_, b))) = (l.int(), r.int())
            && !matches!(op, BinOp::Eq | BinOp::Ne)
        {
            return self.integers(op, width, a, b).or_else(|e| self.fail(e));
        }
        Ok(match (op, l, r) {
            (BinOp::Eq | BinOp::Ne, l, r) => {
                let mut work = 0;
                let eq = equal(&l, &r, &mut work, &mut |a, b, depth| {
                    self.equal_objects(a, b, depth)
                });
                self.charge(size(&l) + work)?;
                let eq = eq.or_else(|e| match e {
                    Stopped::TooMuch(why) => self.fail(why.into()),
                    Stopped::Eq(flow) => Err(flow),
                })?;
                Value::Bool(eq == (op == BinOp::Eq))
            }
            (BinOp::Same | BinOp::NotSame, Value::Object(a), Value::Object(b)) => {
                Value::Bool(Rc::ptr_eq(&a, &b) == (op == BinOp::Same))
            }
            (BinOp::BitAnd, Value::Mask16(a), Value::Mask16(b)) => Value::Mask16(a & b),
            (BinOp::BitOr, Value::Mask16(a), Value::Mask16(b)) => Value::Mask16(a | b),
            (BinOp::BitXor, Value::Mask16(a), Value::Mask16(b)) => Value::Mask16(a ^ b),
            (BinOp::Add, Float(a), Float(b)) => Float(a + b),
            (BinOp::Sub, Float(a), Float(b)) => Float(a - b),
            (BinOp::Mul, Float(a), Float(b)) => Float(a * b),
            (BinOp::Div, Float(a), Float(b)) => Float(a / b),
            (BinOp::Rem, Float(a), Float(b)) => Float(a % b),
            (BinOp::Add, Str(a), Str(b)) => {
                self.charge(a.len() + b.len())?;
                if a.len() + b.len() > self.max_len {
                    return self.fail(format!("strings can be at most {} MiB", self.max_len >> 20));
                }
                Value::str(&format!("{a}{b}"))
            }
            (BinOp::Add, Value::Bytes(a), Value::Bytes(b)) => {
                let (a, b) = (a.borrow(), b.borrow());
                self.charge(a.len() + b.len())?;
                if a.len() + b.len() > self.max_len {
                    return self.fail(format!("Bytes can hold at most {} MiB", self.max_len >> 20));
                }
                Value::bytes([&a[..], &b[..]].concat())
            }
            (BinOp::Add, Value::List(a), Value::List(b)) => {
                self.charge(a.borrow().len() + b.borrow().len())?;
                let mut items = copied(&a.borrow());
                items.extend(copied(&b.borrow()));
                if items.len() > self.max_len {
                    return self.fail(format!("lists can hold at most {} items", self.max_len));
                }
                Value::list(items)
            }
            (BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge, l, r) => {
                let mut work = 0;
                let ordering = self.compare(&l, &r, Floats::Numbers, &mut work);
                self.charge(work)?;
                let ordering = match ordering {
                    Ok(ordering) => ordering,
                    Err(why) => return self.fail(why.into()),
                };
                Value::Bool(match ordering {
                    None => false,
                    Some(o) => match op {
                        BinOp::Lt => o.is_lt(),
                        BinOp::Le => o.is_le(),
                        BinOp::Gt => o.is_gt(),
                        _ => o.is_ge(),
                    },
                })
            }
            // Of secrets.
            (BinOp::BitAnd, Value::Bool(a), Value::Bool(b)) => Value::Bool(a & b),
            (BinOp::BitOr, Value::Bool(a), Value::Bool(b)) => Value::Bool(a | b),
            (BinOp::BitXor, Value::Bool(a), Value::Bool(b)) => Value::Bool(a ^ b),
            (op, _, _) => return self.fail(format!("bad operands for {op}")),
        })
    }

    /// Whether two objects of a class are equal, as its `impl Eq` says. They
    /// are `depth` deep in the values that are compared, which counts as
    /// nesting: comparing those took the stack too.
    fn equal_objects(&self, a: &Rc<Object>, b: &Rc<Object>, depth: u32) -> Result<bool, Flow> {
        let Some(eq) = self.global(&format!("{}.{EQ}", a.name)) else {
            return self.fail(format!("{} has no {EQ}", a.name));
        };
        let nested = self.depth.get();
        self.depth.set(nested + depth + 1);
        let args = vec![Value::Object(a.clone()), Value::Object(b.clone())];
        let equal = self.call_once(&eq, args, 0);
        self.depth.set(nested);
        Ok(matches!(equal?, Value::Bool(true)))
    }

    /// `a op b`, on integers: `a` is of the type `width`, and so is `b`,
    /// except for how far a shift goes. Overflow is an error; shifts drop
    /// the bits shifted out.
    fn integers(&self, op: BinOp, width: Width, a: i128, b: i128) -> Result<Value, String> {
        let overflow = || format!("{} overflow in {op}", width.name());
        let checked = |n: Option<i128>| n.and_then(|n| Value::of_int(width, n)).ok_or_else(overflow);
        let (x, y) = (width.bits_of(a), width.bits_of(b));
        Ok(match op {
            BinOp::Add => checked(a.checked_add(b))?,
            BinOp::Sub => checked(a.checked_sub(b))?,
            BinOp::Mul => checked(a.checked_mul(b))?,
            BinOp::Div | BinOp::Rem if b == 0 => return Err("division by zero".into()),
            BinOp::Div => checked(a.checked_div(b))?,
            BinOp::Rem => checked(a.checked_rem(b))?,
            BinOp::BitAnd => Value::of_bits(width, x & y),
            BinOp::BitOr => Value::of_bits(width, x | y),
            BinOp::BitXor => Value::of_bits(width, x ^ y),
            BinOp::Shl | BinOp::Shr => {
                if !(0..width.bits() as i128).contains(&b) {
                    return Err(format!(
                        "cannot shift {} by {b}: it has {} bits",
                        width.a_name(),
                        width.bits()
                    ));
                }
                let b = b as u32;
                match op {
                    BinOp::Shl => Value::of_bits(width, x << b),
                    // Signed: the sign fills in from the left.
                    _ if width.signed() => Value::of_bits(width, width.bits_of(a >> b)),
                    _ => Value::of_bits(width, x >> b),
                }
            }
            BinOp::Lt => Value::Bool(a < b),
            BinOp::Le => Value::Bool(a <= b),
            BinOp::Gt => Value::Bool(a > b),
            BinOp::Ge => Value::Bool(a >= b),
            BinOp::Eq | BinOp::Ne => Value::Bool((a == b) == (op == BinOp::Eq)),
            BinOp::Same | BinOp::NotSame => return Err(format!("bad operands for {op}")),
        })
    }

    /// Count `work` (items copied, bytes scanned) against the step limit: a
    /// step that copies a big list costs as much as many small ones.
    pub fn charge(&self, work: usize) -> Result<(), Flow> {
        self.steps.set(self.steps.get() + (work / WORK_PER_STEP) as u64);
        if self.steps.get() > self.max_steps && !self.whole.get() {
            return self.fail(format!(
                "stopped after {} steps: is there an endless loop?",
                self.max_steps
            ));
        }
        Ok(())
    }

    /// [`charge`](Self::charge), for built-ins.
    pub fn charge_builtin(&self, work: usize) -> Result<(), String> {
        match self.charge(work) {
            Ok(()) => Ok(()),
            Err(Flow::Error(e)) => Err(e.message),
            Err(_) => Ok(()),
        }
    }

    /// Check that a list or string of `len` may be built.
    pub fn check_len(&self, len: usize) -> Result<(), String> {
        if len > self.max_len {
            return Err(format!(
                "lists and strings can hold at most {} items",
                self.max_len
            ));
        }
        Ok(())
    }
}

/// How many Ints `start..end` holds (at most `i64::MAX`). In i64, not
/// usize: the component's usize is 32 bits.
pub fn range_len(start: i64, end: i64) -> i64 {
    if end <= start {
        0
    } else {
        end.checked_sub(start).unwrap_or(i64::MAX)
    }
}

/// Roughly how much work looking at all of `value` takes.
fn size(value: &Value) -> usize {
    match value {
        Value::Str(s) => s.len(),
        Value::List(items) => items.borrow().len(),
        Value::Bytes(bytes) => bytes.borrow().len(),
        Value::Secret(of) => size(of),
        _ => 1,
    }
}

/// Break the reference cycles a finished block leaves behind: a function
/// defined in a scope holds the scope, which holds the function. If
/// nothing else holds the scope or those functions (they did not escape:
/// returned, stored, captured), empty it. Cycles through escaped functions
/// still leak until a real collector (WebAssembly GC) takes over.
fn release(scope: &Env) {
    let vars = scope.vars.borrow();
    let mut cycles = 0;
    for (_, value) in vars.iter() {
        if let Value::Fn(f) = value
            && f.env.as_ref().is_some_and(|env| Rc::ptr_eq(env, scope))
        {
            if Rc::strong_count(f) > 1 {
                return;
            }
            cycles += 1;
        }
    }
    if cycles > 0 && Rc::strong_count(scope) == 1 + cycles {
        drop(vars);
        let vars = std::mem::take(&mut *scope.vars.borrow_mut());
        drop(vars);
    }
}

fn closure(def: &Rc<FnDef>, env: Option<Env>) -> Value {
    Value::Fn(Rc::new(Closure {
        def: def.clone(),
        env,
    }))
}

/// The type parameters (as bits) that stand for resources in the code of
/// `env`.
fn resources_in(env: &Option<Env>) -> u64 {
    env.as_ref().map_or(0, |scope| scope.resources)
}

/// Whether `name` is a local variable in `env` that owns its value: not
/// a global, not lent to the function or by one, and not of the code around
/// the function.
fn is_owned(name: &str, env: &Option<Env>) -> bool {
    let mut scope = env.as_deref();
    let mut is_around = false;
    while let Some(s) = scope {
        if s.vars.borrow().iter().any(|(n, _)| &**n == name) {
            let is_noted = |names: &RefCell<Vec<Rc<str>>>| names.borrow().iter().any(|n| &**n == name);
            return !is_around && !is_noted(&s.lent) && !is_noted(&s.loans);
        }
        is_around |= s.is_call;
        scope = s.parent.as_deref();
    }
    false
}

/// The variable that the field `expr` is in, and the way to it from there:
/// `x` and `a`, `b` for `x.a.b`.
fn field_path(expr: &Expr) -> Option<(&str, Vec<&str>)> {
    match expr {
        Expr::Var(name) => Some((name, Vec::new())),
        Expr::Field(base, field) => {
            let (name, mut path) = field_path(base)?;
            path.push(field);
            Some((name, path))
        }
        _ => None,
    }
}

/// Whether the code in `env` is only lent what its local variable `name` holds, if that is a
/// resource: what a function uses of the code around it, it always is.
fn is_lent(name: &str, env: &Option<Env>) -> bool {
    let mut scope = env.as_deref();
    let mut is_around = false;
    while let Some(s) = scope {
        if s.vars.borrow().iter().any(|(n, _)| &**n == name) {
            return is_around || s.lent.borrow().iter().any(|n| &**n == name);
        }
        is_around |= s.is_call;
        scope = s.parent.as_deref();
    }
    false
}

/// Run `change` on the local variable `name` in `env`.
fn change_local(name: &str, env: &Option<Env>, change: impl FnOnce(&mut Value)) {
    let mut scope = env.as_deref();
    while let Some(s) = scope {
        if let Some((_, slot)) = s.vars.borrow_mut().iter_mut().find(|(n, _)| &**n == name) {
            return change(slot);
        }
        scope = s.parent.as_deref();
    }
}

/// The record or tuple `value` with nothing in the field at `path`.
fn without(value: &Value, path: &[&str]) -> Value {
    let Some((field, rest)) = path.split_first() else {
        return Value::Nil;
    };
    match value {
        Value::Record(record) => Value::Record(Rc::new(Record {
            name: record.name.clone(),
            fields: record
                .fields
                .iter()
                .map(|(f, v)| {
                    (
                        f.clone(),
                        if **f == **field {
                            without(v, rest)
                        } else {
                            v.clone()
                        },
                    )
                })
                .collect(),
            owns: record.owns,
        })),
        Value::Tuple(tuple) => Value::Tuple(Rc::new(crate::value::Tuple {
            parts: tuple
                .parts
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    if i.to_string() == **field {
                        without(v, rest)
                    } else {
                        v.clone()
                    }
                })
                .collect(),
            owns: tuple.owns,
        })),
        value => value.clone(),
    }
}

/// Whether `name` is a local variable in `env`, not a global.
fn is_local(name: &str, env: &Option<Env>) -> bool {
    let mut scope = env.as_deref();
    while let Some(s) = scope {
        if s.vars.borrow().iter().any(|(n, _)| &**n == name) {
            return true;
        }
        scope = s.parent.as_deref();
    }
    false
}

/// Whether `expr` names a place that holds a value (a variable or a
/// field), rather than making one.
pub fn is_place(expr: &Expr) -> bool {
    matches!(expr, Expr::Var(_) | Expr::Field(..) | Expr::Index(..))
}

/// Whether what `expr` gives stays in a place, so that code which only looks
/// at it does not drop it: not a value or a loan made for that code.
pub fn stays(expr: &At<Expr>) -> bool {
    is_place(expr) && !expr.is_lent()
}

// Tasks.
//
// A task is a call `at_once` started, one `start` did, or the program itself
// (task 0). The program is one future, as is each call that `start` started
// ([`started`]), and polling one runs one task under it: the one
// `Tasks::current` names, which each `at_once` on the way down passes
// to the child it belongs to. A task suspends by returning `Pending`,
// after it put itself in the run queue (`yield_now`) or while its
// children run (`at_once`) or a call of the host's is under way
// (`wait_host`); `Interp::drive` then runs the next one queued. Each call of a
// module's export is a program of its own: `calls` runs several that
// overlap.

/// The scheduler: every task, which one runs, and which may run next.
#[derive(Default)]
struct Tasks {
    /// The number of the call of a module's export they are of
    /// ([`Interp::calls`]); 0 for other code.
    call: u64,
    current: usize,
    /// Each task but the program, by id: the task whose `at_once` started it.
    parents: HashMap<usize, usize>,
    /// The ids `at_once` gave out (the program is 0).
    last: usize,
    /// The tasks ready to run, in order.
    queue: VecDeque<usize>,
    /// What each task that is not running keeps of the interpreter.
    saved: HashMap<usize, Saved>,
    /// The task waiting for each call of the host's that is under way.
    callers: HashMap<u32, usize>,
    /// The results of calls that are done, for the tasks that made them.
    results: HashMap<usize, Result<Value, String>>,
    /// The tasks that look again once another ran, in order
    /// ([`Interp::look`]).
    looking: Vec<usize>,
    /// Whether a task ran since the last [`Tasks::turn_done`], and only
    /// looked again; and whether tasks may have changed something since the
    /// other calls heard of it.
    ran: bool,
    looked: bool,
    news: bool,
    /// What `start` started that is not done, by its task.
    works: HashMap<usize, Rc<Work>>,
    /// The task that has its turn.
    turn: Option<usize>,
    /// The tasks that are to stop, and what they stop with; those of them
    /// that waited since and now do; and how many things each task is to
    /// finish before it does.
    asked: HashMap<usize, Vec<Rc<started::Stop>>>,
    stopping: HashSet<usize>,
    finishing: HashMap<usize, u32>,
    /// How many `defer`s that can wait each task is in.
    cleaning: HashMap<usize, u32>,
    /// The tasks in the queue that have what they waited for: they go on,
    /// to stop where they wait next.
    ready: HashSet<usize>,
    /// The tasks that wait to end the cleanup of others.
    limits: HashMap<usize, Rc<started::Stop>>,
    /// The calls of the host's under way that can be cancelled.
    can_cancel: HashSet<u32>,
    /// Those that are cancelled once their callers run, to stop.
    cancelling: HashMap<u32, usize>,
    /// The calls of the host's under way whose callers stopped, with what
    /// they still use.
    orphans: HashMap<u32, lend::Lent>,
    /// Whether tasks can start, in a call of a module's export.
    can_start: bool,
}

/// In the queue of tasks of a call of a module's export, once it first
/// suspended: the turn of the host and the other calls (see
/// [`Interp::calls`]).
const OTHERS_TURN: usize = usize::MAX;

/// The prelude's resource that one task at a time may use, and its field that
/// says which.
const LOCK: &str = "Lock";
const LINE: &str = "line";

/// Why [`Interp::drive`] fails.
const STUCK: &str = "every task is waiting, and nothing will wake them";

/// A call of a module's export that is not done, or started what goes on.
struct Open {
    /// Its code, until it is done.
    call: Option<Fut<'static, Eval>>,
    started: bool,
    /// Its tasks and what the running one keeps, while it has no turn.
    tasks: Tasks,
    saved: Saved,
    /// Whether tasks of its can run, or all wait for the host.
    can_run: bool,
}

/// What a task keeps of the interpreter while it does not run: as it
/// suspends, its own [`State::depth`] and [`State::line`] make way for the
/// next task's.
#[derive(Default)]
struct Saved {
    depth: u32,
    line: u32,
}

impl Tasks {
    /// A task had its turn, if any did: those that look for something look
    /// again, unless it only did that itself, in vain.
    fn turn_done(&mut self) {
        let looked = std::mem::take(&mut self.looked);
        if std::mem::take(&mut self.ran) && !looked {
            self.news = true;
            self.queue.extend(self.looking.drain(..));
        }
    }

    /// Whether the host's call `number` is one of theirs.
    fn called(&self, number: u32) -> bool {
        self.callers.contains_key(&number)
            || self.cancelling.contains_key(&number)
            || self.orphans.contains_key(&number)
    }

    /// Whether `task` is `ancestor` or one it started, or one they started...
    fn within(&self, mut task: usize, ancestor: usize) -> bool {
        loop {
            if task == ancestor {
                return true;
            }
            match self.parents.get(&task) {
                Some(&parent) => task = parent,
                None => return false,
            }
        }
    }
}

impl Interp {
    /// Call each function with its arguments, as a component does whose
    /// callers don't wait for each other: each starts, in order, and has a
    /// turn until it is done or all its tasks that can run did; then they
    /// go on in turns, while the host finishes calls of theirs. As each is
    /// done, `ended` gets its place in `calls` and what it gave. The first
    /// error `ended` gives ends them all, as a component traps. Each says
    /// whether it can start tasks.
    pub fn calls(
        &self,
        calls: Vec<(Value, Vec<Value>, bool)>,
        mut ended: impl FnMut(usize, Eval) -> Result<(), String>,
    ) -> Result<(), String> {
        // Calls that are done but started what goes on.
        let mut open: Vec<Option<Open>> = self.open.take().into_iter().map(Some).collect();
        let before = open.len();
        let mut turn = |open: &mut Vec<Option<Open>>, i: usize, done| {
            let call = open[i].as_mut().expect("an open call");
            let result = self.turn(call, done);
            let news = std::mem::take(&mut call.tasks.news);
            if call.call.is_none() && !call.tasks.goes_on() {
                open[i] = None;
            }
            if news {
                for other in open.iter_mut().flatten() {
                    other.can_run |= !other.tasks.looking.is_empty();
                }
            }
            self.stop_elsewhere(open.iter_mut().flatten());
            match result {
                Some(result) if i >= before => {
                    let after = ended(i - before, result);
                    // What it drops may be what another call started.
                    self.stop_elsewhere(open.iter_mut().flatten());
                    after
                }
                Some(Err(Flow::Error(e))) => Err(e.report(true)),
                _ => Ok(()),
            }
        };
        for i in 0..before {
            if open[i].as_ref().is_some_and(|call| call.can_run) {
                turn(&mut open, i, None)?;
            }
        }
        for (f, args, can_start) in calls {
            self.called.set(self.called.get() + 1);
            let own = self.clone();
            open.push(Some(Open {
                call: Some(Box::pin(async move { own.apply(&f, args, 0).await })),
                started: false,
                tasks: Tasks {
                    call: self.called.get(),
                    can_start,
                    ..Tasks::default()
                },
                saved: Saved::default(),
                can_run: true,
            }));
            let last = open.len() - 1;
            turn(&mut open, last, None)?;
        }
        let count = open.len();
        let mut last = count.saturating_sub(1);
        // What they started goes on in the next ones.
        while open.iter().flatten().any(|call| call.call.is_some()) {
            // The next that can run, after the last that did.
            let next = (1..=count)
                .map(|k| (last + k) % count)
                .find(|&i| open[i].as_ref().is_some_and(|call| call.can_run));
            let done = self.host.as_ref().and_then(|host| host.done(next.is_none()));
            let i = match (&done, next) {
                (Some((number, _)), _) => open
                    .iter()
                    .position(|call| call.as_ref().is_some_and(|c| c.tasks.called(*number)))
                    .expect("a call under way"),
                (None, Some(i)) => i,
                (None, None) => break,
            };
            last = i;
            turn(&mut open, i, done)?;
        }
        if let Some(any) = open
            .iter()
            .position(|call| call.as_ref().is_some_and(|c| c.call.is_some()))
        {
            return ended(any - before, self.fail(STUCK.into()));
        }
        *self.open.borrow_mut() = open.into_iter().flatten().collect();
        Ok(())
    }

    /// Run the tasks of `open` that can, each once, after a call of the
    /// host's it made is `done`, if one is: its result, if it gave that now,
    /// or how something failed.
    fn turn(&self, open: &mut Open, done: Option<(u32, Result<Value, String>)>) -> Option<Eval> {
        self.swap(open);
        let result = self.turn_in(open, done);
        self.tasks.borrow_mut().queue.retain(|&task| task != OTHERS_TURN);
        open.can_run = !self.tasks.borrow().queue.is_empty();
        self.swap(open);
        result
    }

    fn turn_in(&self, open: &mut Open, done: Option<(u32, Result<Value, String>)>) -> Option<Eval> {
        let mut start = !std::mem::replace(&mut open.started, true);
        if !start {
            if let Some((number, result)) = done {
                let (caller, cancels) = {
                    let mut tasks = self.tasks.borrow_mut();
                    (tasks.callers.remove(&number), tasks.cancelling.remove(&number))
                };
                match (caller, result) {
                    (Some(task), result) => {
                        let mut tasks = self.tasks.borrow_mut();
                        tasks.results.insert(task, result);
                        tasks.can_cancel.remove(&number);
                        tasks.go_on(task);
                    }
                    (None, result) if let Some(task) = cancels => {
                        self.tasks.borrow_mut().results.insert(task, result);
                    }
                    // Who made it stopped.
                    (None, Ok(value)) => {
                        let lent = self
                            .tasks
                            .borrow_mut()
                            .orphans
                            .remove(&number)
                            .unwrap_or_default();
                        let used = self.give_back(lent, Ok(Value::Nil));
                        if let Err(flow) = used.and_then(|_| self.drop_value(value)) {
                            return Some(Err(flow));
                        }
                    }
                    (None, Err(message)) => return Some(self.fail(message)),
                }
            }
            let mut tasks = self.tasks.borrow_mut();
            // Other calls may have run.
            let looking = std::mem::take(&mut tasks.looking);
            tasks.queue.extend(looking);
            tasks.queue.push_back(OTHERS_TURN);
        }
        let mut given = None;
        loop {
            if !start {
                let next = self.tasks.borrow_mut().queue.pop_front();
                let Some(task) = next else {
                    return Some(self.fail(STUCK.into()));
                };
                if task == OTHERS_TURN {
                    let tasks = self.tasks.borrow();
                    let stuck = tasks.queue.is_empty()
                        && tasks.callers.is_empty()
                        && tasks.looking.is_empty()
                        && open.call.is_some();
                    drop(tasks);
                    return if stuck {
                        Some(self.fail(STUCK.into()))
                    } else {
                        given
                    };
                }
                self.switch(task);
            }
            if let Poll::Ready(value) = self.resume(open.call.as_mut()) {
                open.call = None;
                if value.is_err() || !self.tasks.borrow().goes_on() {
                    return Some(value);
                }
                // What it started runs on until all of that waits.
                given = Some(value);
            }
            if start {
                self.tasks.borrow_mut().queue.push_back(OTHERS_TURN);
                start = false;
            }
        }
    }

    /// Put the tasks of `open` in the interpreter, or take them out.
    fn swap(&self, open: &mut Open) {
        std::mem::swap(&mut *self.tasks.borrow_mut(), &mut open.tasks);
        open.saved.depth = self.depth.replace(open.saved.depth);
        open.saved.line = self.line.replace(open.saved.line);
    }

    /// Wait for the host's call number `call`, for its result: the other
    /// tasks run meanwhile. If this one stops, the call goes on, and still
    /// uses what is `lent` to it.
    async fn wait_host(&self, call: u32, lent: &[Value]) -> Eval {
        let task = {
            let mut tasks = self.tasks.borrow_mut();
            let task = tasks.current;
            tasks.callers.insert(call, task);
            task
        };
        let result = std::future::poll_fn(|_| {
            let mut tasks = self.tasks.borrow_mut();
            match tasks.results.remove(&task) {
                None if !tasks.stopping.contains(&task) => Poll::Pending,
                result => Poll::Ready(result),
            }
        })
        .await;
        match result {
            Some(Err(message)) => self.fail(message),
            Some(Ok(value)) if self.is_stopping() => {
                self.drop_value(value)?;
                Err(Flow::Stop)
            }
            Some(Ok(value)) => Ok(value),
            None => {
                let mut tasks = self.tasks.borrow_mut();
                if let Some(uses) = tasks.orphans.get_mut(&call) {
                    lent.iter().for_each(|value| uses.join(self.lend(value)));
                } else if tasks.cancelling.remove(&call).is_some()
                    && let Some(host) = &self.host
                {
                    host.cancel(call);
                }
                Err(Flow::Stop)
            }
        }
    }

    /// Make `task` the running one.
    fn switch(&self, task: usize) {
        let mut tasks = self.tasks.borrow_mut();
        if tasks.current == task {
            return;
        }
        let saved = Saved {
            depth: self.depth.get(),
            line: self.line.get(),
        };
        let current = tasks.current;
        // A task that ended keeps nothing.
        if current == 0 || tasks.parents.contains_key(&current) || tasks.works.contains_key(&current) {
            tasks.saved.insert(current, saved);
        }
        let next = tasks.saved.remove(&task).unwrap_or_default();
        self.depth.set(next.depth);
        self.line.set(next.line);
        tasks.current = task;
    }

    /// `yield_now()`: let the other tasks ready to run run first. It always
    /// suspends: in `at_once`, the next function starts.
    async fn yield_now(&self) -> Eval {
        let mut queued = false;
        std::future::poll_fn(|_| {
            if queued {
                return Poll::Ready(());
            }
            let mut tasks = self.tasks.borrow_mut();
            let current = tasks.current;
            tasks.queue.push_back(current);
            queued = true;
            Poll::Pending
        })
        .await;
        self.waited()?;
        Ok(Value::Nil)
    }

    /// `__look(is_first)`: wait until another task ran, which may have made
    /// true what this one looks for.
    async fn look(&self, is_first: bool) -> Eval {
        let mut waits = false;
        std::future::poll_fn(|_| {
            if waits {
                return Poll::Ready(());
            }
            let mut tasks = self.tasks.borrow_mut();
            let current = tasks.current;
            tasks.looking.push(current);
            tasks.looked |= !is_first;
            waits = true;
            Poll::Pending
        })
        .await;
        self.waited()?;
        Ok(Value::Nil)
    }

    /// `at_once(fs)`: call each of `fs` as a task of its own, in order,
    /// each until it is done or first suspends; then wait for them all.
    /// One that fails ends the rest, and its error is `at_once`'s.
    /// The list of what they gave holds resources if `owns`.
    async fn at_once(&self, fs: Vec<Value>, owns: bool) -> Eval {
        let parent = self.tasks.borrow().current;
        // Each starts where its parent is.
        let (depth, line) = (self.depth.get(), self.line.get());
        let mut kids: Vec<Kid> = Vec::with_capacity(fs.len());
        let mut left = 0;
        for f in fs {
            let id = {
                let mut tasks = self.tasks.borrow_mut();
                tasks.last += 1;
                let id = tasks.last;
                tasks.parents.insert(id, parent);
                let saved = Saved { depth, line };
                tasks.saved.insert(id, saved);
                id
            };
            self.switch(id);
            let mut call: Fut<'_, Eval> = Box::pin(async move { self.apply(&f, Vec::new(), 0).await });
            let mut kid = Kid {
                id,
                call: None,
                value: None,
            };
            match call.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
                Poll::Ready(Ok(value)) => {
                    self.end_task(id);
                    kid.value = Some(value);
                }
                Poll::Ready(Err(flow)) => {
                    kids.push(kid);
                    return Err(self.abandon_tasks(parent, &kids, flow));
                }
                Poll::Pending => {
                    kid.call = Some(call);
                    left += 1;
                }
            }
            kids.push(kid);
        }
        self.switch(parent);
        let waits = left > 0;
        if waits {
            let mut failed = None;
            let mut waiting = false;
            std::future::poll_fn(|cx| {
                let current = self.tasks.borrow().current;
                // The parent waits until the last of them is done, which
                // queues it.
                if !waiting {
                    waiting = true;
                    return Poll::Pending;
                }
                if current == parent {
                    return Poll::Ready(());
                }
                let tasks = self.tasks.borrow();
                let Some(kid) = kids
                    .iter_mut()
                    .find(|kid| kid.call.is_some() && tasks.within(current, kid.id))
                else {
                    unreachable!("task {current} runs under no task of this at_once");
                };
                drop(tasks);
                match kid.call.as_mut().expect("running").as_mut().poll(cx) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(result @ (Ok(_) | Err(Flow::Stop))) => {
                        kid.call = None;
                        kid.value = result.ok();
                        self.end_task(kid.id);
                        left -= 1;
                        if left == 0 {
                            self.tasks.borrow_mut().go_on(parent);
                        }
                        Poll::Pending
                    }
                    Poll::Ready(Err(flow)) => {
                        failed = Some(flow);
                        Poll::Ready(())
                    }
                }
            })
            .await;
            if let Some(flow) = failed {
                return Err(self.abandon_tasks(parent, &kids, flow));
            }
        }
        // Those that first_of or within stopped gave nothing: a None there.
        let none = || Value::Case("Option.None".into(), None);
        let results = Value::list_of(
            kids.into_iter()
                .map(|kid| kid.value.unwrap_or_else(none))
                .collect(),
            owns,
        );
        match self.is_stopping() {
            true if waits => Err(self.abandon(Flow::Stop, vec![results])),
            _ => Ok(results),
        }
    }

    /// A task `at_once` started has returned.
    fn end_task(&self, task: usize) {
        let mut tasks = self.tasks.borrow_mut();
        tasks.parents.remove(&task);
        tasks.saved.remove(&task);
        tasks.stopping.remove(&task);
        tasks.limits.remove(&task);
        if let Some(stops) = tasks.asked.remove(&task) {
            tasks.cleaned_up(task, &stops);
        }
    }

    /// One of `kids` failed with `flow`: end them all, and every task they
    /// started, and go back to `parent`, which fails with it.
    fn abandon_tasks(&self, parent: usize, kids: &[Kid], flow: Flow) -> Flow {
        let mut tasks = self.tasks.borrow_mut();
        let doomed: Vec<usize> = tasks
            .parents
            .keys()
            .copied()
            .filter(|&task| kids.iter().any(|kid| tasks.within(task, kid.id)))
            .collect();
        for task in &doomed {
            tasks.parents.remove(task);
            tasks.saved.remove(task);
        }
        tasks.queue.retain(|task| !doomed.contains(task));
        tasks.looking.retain(|task| !doomed.contains(task));
        drop(tasks);
        self.switch(parent);
        flow
    }
}

/// A task `at_once` started: its call while it runs, then its value.
struct Kid<'a> {
    id: usize,
    call: Option<Fut<'a, Eval>>,
    value: Option<Value>,
}

/// Whether `def` makes an Iter: its declared result is one.
pub fn makes_iter(def: &FnDef) -> bool {
    matches!(&def.ret, Some(crate::ast::TypeExpr::Named(name, _)) if &**name == "Iter")
}
