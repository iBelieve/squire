//! Makes the components of the test, in the component model's text format. All
//! have the same core module, which does what a script says: a list of steps of
//! [`STEP`] bytes, each a number of [`Component::steps`] and what to do it with.
//!
//! A component without a script behaves, and says with `count` whether anything
//! is left of what callers did with it. One with a script calls what it imports,
//! in any order and with whatever it has, and answers its own callers how it
//! likes.

use std::fmt::Write;

/// The interface that serves many calls at once, the one that serves a call at a
/// time, and the latter with its providers as values.
pub const ALL: &str = "test:made/all";
pub const PLAIN: &str = "test:made/plain";
pub const EACH: &str = "each";

/// How many bytes a step has: its number, three choices, and a number.
pub const STEP: usize = 6;
/// How many steps a call of an exported function does before it returns, and
/// again after that.
const PART: usize = 6;
/// The most bytes of a script.
pub const LONGEST: usize = 4096;

/// What a step that calls a function takes from what the component has. (Of
/// `each`, resources have the kind after that of `all`.)
#[derive(Clone, Copy, PartialEq)]
enum Take {
    Own,
    Lend,
    Things,
    Strings,
    Bytes,
    Buffer,
    LendBuffer,
    Stream,
}

#[derive(Clone, Copy, PartialEq)]
enum Give {
    Nothing = 0,
    Number = 1,
    Own = 2,
    Things = 3,
    Bytes = 4,
    ThingOrWhy = 5,
    BufferOrWhy = 6,
    StringsOrWhy = 7,
    Stream = 8,
    Bare = 9,
}

struct Function {
    name: &'static str,
    takes: &'static [Take],
    gives: Give,
    /// Whether [`PLAIN`] has it too.
    is_plain: bool,
    /// Whether it is async in [`ALL`].
    is_async: bool,
}

const fn function(name: &'static str, takes: &'static [Take], gives: Give) -> Function {
    Function {
        name,
        takes,
        gives,
        is_plain: true,
        is_async: true,
    }
}

const FUNCTIONS: [Function; 12] = [
    function("new", &[], Give::Own),
    Function {
        is_async: false,
        ..function("count", &[], Give::Number)
    },
    function("keep", &[Take::Own], Give::Nothing),
    function("lend", &[Take::Lend, Take::Lend], Give::Number),
    function("swap", &[Take::Things], Give::Things),
    function("mix", &[Take::Own, Take::Lend], Give::ThingOrWhy),
    function("pass", &[Take::Buffer, Take::LendBuffer], Give::BufferOrWhy),
    Function {
        is_async: false,
        ..function("bytes", &[Take::Bytes], Give::Bytes)
    },
    Function {
        is_plain: false,
        ..function("words", &[Take::Strings], Give::StringsOrWhy)
    },
    Function {
        is_plain: false,
        ..function("open", &[], Give::Stream)
    },
    Function {
        is_plain: false,
        ..function("bare", &[], Give::Bare)
    },
    Function {
        is_plain: false,
        ..function("take", &[Take::Stream], Give::Nothing)
    },
];

impl Take {
    fn ty(self) -> &'static str {
        match self {
            Take::Own => "(own $thing)",
            Take::Lend => "(borrow $thing)",
            Take::Things => "(list (own $thing))",
            Take::Strings => "(list string)",
            Take::Bytes => "(list u8)",
            Take::Buffer => "(own $buffer)",
            Take::LendBuffer => "(borrow $buffer)",
            Take::Stream => "(tuple (stream u8) (future (result (error string))))",
        }
    }

    /// How many numbers it is in a core function.
    fn numbers(self) -> usize {
        match self {
            Take::Things | Take::Strings | Take::Bytes | Take::Stream => 2,
            _ => 1,
        }
    }
}

impl Give {
    /// Its type, if it is not nothing.
    fn ty(self) -> Option<&'static str> {
        Some(match self {
            Give::Nothing => return None,
            Give::Number => "u32",
            Give::Own => "(own $thing)",
            Give::Things => "(list (own $thing))",
            Give::Bytes => "(list u8)",
            Give::ThingOrWhy => "(result (own $thing) (error string))",
            Give::BufferOrWhy => "(result (own $buffer) (error string))",
            Give::StringsOrWhy => "(result (list string) (error string))",
            Give::Stream => "(tuple (stream u8) (future (result (error string))))",
            Give::Bare => "(stream u8)",
        })
    }

    fn result(self) -> String {
        self.ty().map_or(String::new(), |ty| format!(" (result {ty})"))
    }

    /// How many numbers it is in a core function, or where it is in memory.
    fn numbers(self) -> usize {
        match self {
            Give::Nothing => 0,
            Give::Number | Give::Own | Give::Bare => 1,
            Give::Things | Give::Bytes | Give::Stream => 2,
            Give::ThingOrWhy | Give::BufferOrWhy | Give::StringsOrWhy => 3,
        }
    }

    /// Core code that puts the `count` numbers of the result at `$at` on the
    /// stack.
    fn load(self) -> &'static str {
        match self.numbers() {
            0 => "",
            1 => "(i32.load (local.get $at))",
            2 => "(i32.load (local.get $at)) (i32.load offset=4 (local.get $at))",
            _ => {
                "(i32.load8_u (local.get $at)) (i32.load offset=4 (local.get $at)) \
                 (i32.load offset=8 (local.get $at))"
            }
        }
    }
}

impl Function {
    /// Its type, with `first` before its parameters.
    fn ty(&self, is_async: bool, first: &str) -> String {
        let mut ty = String::from(if is_async { "async" } else { "" });
        ty.push_str(first);
        for (i, take) in self.takes.iter().enumerate() {
            write!(ty, r#" (param "p{i}" {})"#, take.ty()).unwrap();
        }
        ty.push_str(&self.gives.result());
        ty
    }
}

/// `count` parameters of a core function.
fn numbers(count: usize) -> String {
    match count {
        0 => String::new(),
        _ => format!(" (param{})", " i32".repeat(count)),
    }
}

/// Parts of the component that depend on which it is.
#[derive(Default)]
struct Component {
    /// The instances that it imports.
    instances: String,
    /// The core functions made of those, and of the component model's own.
    outside: String,
    /// The core module's imports of those, and what it is given for them.
    imports: String,
    given: String,
    /// Functions of the core module.
    inside: String,
    /// What it exports.
    exports: String,
    /// The names of the steps, in order, with the core code for each.
    steps: Vec<(String, String)>,
}

impl Component {
    /// Give the core module `definition`, a core function, as `name`.
    fn give(&mut self, name: &str, ty: &str, definition: &str) {
        writeln!(self.outside, "(core func ${name} {definition})").unwrap();
        writeln!(self.imports, r#"(import "" "{name}" (func ${name}{ty}))"#).unwrap();
        writeln!(self.given, r#"(export "{name}" (func ${name}))"#).unwrap();
    }

    fn step(&mut self, name: &str, code: &str) {
        self.steps.push((name.into(), code.into()));
    }

    /// Import `interface` as `$name`, and have a step for each way to call each
    /// of its functions. Its things are of the kind `kind`.
    fn import(&mut self, interface: &str, name: &str, kind: &str) {
        let is_all = interface == ALL;
        let is_each = interface == EACH;
        let mut ty = String::from(r#"(export "thing" (type $thing (sub resource)))"#);
        if is_each {
            ty.push_str(
                r#"
    (export "maker" (type $maker (sub resource)))
    (export "[static]maker.providers" (func (result (list (own $maker)))))
    (export "[method]maker.provider-name" (func (param "self" (borrow $maker)) (result string)))"#,
            );
        }
        ty.push_str("\n    (alias outer 1 $buffer (type $buffer))");
        let (method, first) = match is_each {
            true => ("[method]maker.", r#" (param "self" (borrow $maker))"#),
            false => ("", ""),
        };
        let functions = FUNCTIONS.iter().filter(|function| is_all || function.is_plain);
        for function in functions {
            let func = function.ty(is_all && function.is_async, first);
            write!(ty, "\n    (export \"{method}{}\" (func {func}))", function.name).unwrap();
            self.call(name, method, function, kind, is_all && function.is_async);
        }
        writeln!(
            self.instances,
            "(import \"{interface}\" (instance ${name}\n    {ty}))\n(alias export ${name} \"thing\" (type ${name}-thing))"
        )
        .unwrap();
        let drop = format!("{name}-drop");
        let thing = format!("(canon resource.drop ${name}-thing)");
        self.give(&drop, " (param i32)", &thing);
        self.step(
            &format!("{name}.drop"),
            &format!("(call $do-{drop} (call $take {kind} (local.get $a)))"),
        );
        writeln!(
            self.inside,
            "(func $do-{drop} (param i32) (if (local.get 0) (then (call ${drop} (local.get 0)))))"
        )
        .unwrap();
        if is_each {
            writeln!(self.instances, "(alias export ${name} \"maker\" (type $maker))").unwrap();
            self.give(
                "makers",
                " (param i32)",
                &format!(
                    "(canon lower (func ${name} \"[static]maker.providers\") (memory $mem) (realloc $realloc))"
                ),
            );
            self.give(
                "maker-name",
                " (param i32 i32)",
                &format!(
                    "(canon lower (func ${name} \"[method]maker.provider-name\") (memory $mem) (realloc $realloc))"
                ),
            );
            self.give("maker-drop", " (param i32)", "(canon resource.drop $maker)");
            self.step(
                "makers",
                "(call $makers (i32.const 0x5800)) (call $put-all (i32.const 10) (i32.const 0x5800))",
            );
            self.step(
                "maker-name",
                "(local.set $x (call $pick (i32.const 10) (local.get $a)))
                 (if (local.get $x) (then (call $maker-name (local.get $x) (call $place))))",
            );
            self.step(
                "maker-drop",
                "(local.set $x (call $take (i32.const 10) (local.get $a)))
                 (if (local.get $x) (then (call $maker-drop (local.get $x))))",
            );
        }
    }

    /// A step that calls `function` and waits, and another that does not wait.
    fn call(&mut self, instance: &str, method: &str, function: &Function, kind: &str, can_wait: bool) {
        let Function {
            name, takes, gives, ..
        } = function;
        let count = takes.iter().map(|take| take.numbers()).sum::<usize>() + usize::from(!method.is_empty());
        let target = format!("(func ${instance} \"{method}{name}\") (memory $mem) (realloc $realloc)");
        for waits in [true, false] {
            if !waits && !can_wait {
                continue;
            }
            let full = format!("{instance}.{name}{}", if waits { "" } else { ".async" });
            let in_memory = gives.numbers() > usize::from(waits);
            let ty = format!(
                "{}{}",
                numbers(count + usize::from(in_memory)),
                match (waits, gives.numbers()) {
                    (true, 1) | (false, _) => " (result i32)",
                    _ => "",
                }
            );
            let options = if waits { "" } else { " async" };
            self.give(&full, &ty, &format!("(canon lower {target}{options})"));
            // Get everything first: without some of it, there is no call.
            let mut code = String::new();
            let mut values = String::new();
            if !method.is_empty() {
                code.push_str("(local.set $m (call $pick (i32.const 10) (local.get $c)))\n");
                code.push_str("(if (i32.eqz (local.get $m)) (then (return)))\n");
                values.push_str("(local.get $m) ");
            }
            for (i, take) in takes.iter().enumerate() {
                let choice = ["$a", "$b"][i];
                let one = match take {
                    Take::Own => format!("(call $take {kind} (local.get {choice}))"),
                    Take::Lend => format!("(call $pick {kind} (local.get {choice}))"),
                    Take::Buffer => format!("(call $take (i32.const 2) (local.get {choice}))"),
                    Take::LendBuffer => format!("(call $pick (i32.const 2) (local.get {choice}))"),
                    _ => String::new(),
                };
                if !one.is_empty() {
                    write!(
                        code,
                        "(local.set $p{i} {one})\n(if (i32.eqz (local.get $p{i})) (then (return)))\n"
                    )
                    .unwrap();
                    write!(values, "(local.get $p{i}) ").unwrap();
                    continue;
                }
                match take {
                    Take::Things => writeln!(code, "(call $gather {kind} (local.get $a))").unwrap(),
                    Take::Strings => writeln!(code, "(call $say (local.get $a) (local.get $n))").unwrap(),
                    Take::Bytes => {
                        writeln!(code, "(call $some-bytes (local.get $a) (local.get $n))").unwrap()
                    }
                    _ => {
                        code.push_str(
                            "(local.set $p0 (call $take-idle (i32.const 3) (local.get $a)))
                             (local.set $p1 (call $take-idle (i32.const 5) (local.get $b)))
                             (if (i32.eqz (local.get $p0)) (then (return)))
                             (if (i32.eqz (local.get $p1)) (then (return)))\n",
                        );
                        values.push_str("(local.get $p0) (local.get $p1) ");
                        continue;
                    }
                }
                values.push_str("(global.get $ptr) (global.get $len) ");
            }
            code.push_str("(local.set $at (call $place))\n");
            if in_memory {
                values.push_str("(local.get $at)");
            }
            let shape = *gives as usize;
            let call = format!("(call ${full} {values})");
            let done = format!("(call $got (i32.const {shape}) {kind} (local.get $at))");
            match (waits, gives.numbers()) {
                (true, 0) => code.push_str(&call),
                (true, 1) => write!(code, "(i32.store (local.get $at) {call})\n{done}").unwrap(),
                (true, _) => write!(code, "{call}\n{done}").unwrap(),
                (false, _) => write!(
                    code,
                    "(call $started {call} (i32.const {shape}) {kind} (local.get $at))"
                )
                .unwrap(),
            }
            writeln!(
                self.inside,
                "(func $do-{full} (param $a i32) (param $b i32) (param $c i32) (param $n i32)
                 (local $m i32) (local $p0 i32) (local $p1 i32) (local $at i32)
                 {code})"
            )
            .unwrap();
            self.step(
                &full,
                &format!("(call $do-{full} (local.get $a) (local.get $b) (local.get $c) (local.get $n))"),
            );
        }
    }

    /// Export `interface`.
    fn export(&mut self, interface: &str) {
        let is_all = interface == ALL;
        let mut inner = String::from(
            r#"(import "thing" (type $thing (sub resource)))
    (import "buffer" (type $buffer (sub resource)))"#,
        );
        let mut exports = String::from(r#"(export $out "thing" (type $thing))"#);
        let mut with = String::from(r#"(with "thing" (type $mine)) (with "buffer" (type $buffer))"#);
        for function in FUNCTIONS.iter().filter(|function| is_all || function.is_plain) {
            let name = function.name;
            let is_async = is_all && function.is_async;
            let ty = function.ty(is_async, "");
            let mine = ty.replace("$thing", "$mine");
            write!(inner, "\n    (import \"{name}\" (func ${name} {ty}))").unwrap();
            write!(
                exports,
                "\n    (export \"{name}\" (func ${name}) (func {}))",
                ty.replace("$thing", "$out")
            )
            .unwrap();
            write!(with, "\n    (with \"{name}\" (func $my-{name}))").unwrap();
            let options = if is_async { " async" } else { "" };
            writeln!(
                self.exports,
                "(func $my-{name} {mine}
    (canon lift (core func $i \"my-{name}\") (memory $mem) (realloc $realloc){options}))"
            )
            .unwrap();
            self.serve(function, is_async);
        }
        writeln!(
            self.exports,
            "(component $api\n    {inner}\n    {exports})
  (instance $api (instantiate $api {with}))
  (export \"{interface}\" (instance $api))"
        )
        .unwrap();
    }

    /// The core module's side of an exported function.
    fn serve(&mut self, function: &Function, is_async: bool) {
        let Function {
            name, takes, gives, ..
        } = function;
        let params: String = (0..takes.iter().map(|take| take.numbers()).sum())
            .map(|i| format!(" (param $v{i} i32)"))
            .collect();
        let mut code = String::new();
        let mut at = 0;
        for take in *takes {
            let value = format!("(local.get $v{at})");
            let next = format!("(local.get $v{})", at + 1);
            match take {
                Take::Own => writeln!(code, "(call $put (i32.const 8) {value})").unwrap(),
                // (The thing's number: it is this component's.)
                Take::Lend | Take::Strings | Take::Bytes => {}
                Take::Things => {
                    writeln!(code, "(call $put-list (i32.const 8) {value} {next})").unwrap();
                }
                Take::Buffer => writeln!(code, "(call $put (i32.const 2) {value})").unwrap(),
                Take::LendBuffer => writeln!(
                    code,
                    "(call $fill {value} (i32.const 1)) (call $drop-buffer {value})"
                )
                .unwrap(),
                Take::Stream => writeln!(
                    code,
                    "(if (call $wild) (then
                       (call $put (i32.const 3) {value}) (call $put (i32.const 5) {next})))"
                )
                .unwrap(),
            }
            at += take.numbers();
        }
        let returns = format!("return-{name}");
        if is_async {
            let ty = gives.result().replace("$thing", "$mine");
            self.give(
                &returns,
                &numbers(gives.numbers()),
                &format!("(canon task.return{ty} (memory $mem))"),
            );
        }
        // What it returns, at `$at`.
        let len = if at > 1 {
            "(local.get $v1)"
        } else {
            "(i32.const 0)"
        };
        let first = if at > 0 {
            "(local.get $v0)"
        } else {
            "(i32.const 0)"
        };
        let make = match gives {
            Give::Nothing if matches!(takes, [Take::Own]) => "(call $drop-mine)".into(),
            Give::Nothing => String::new(),
            Give::Number if *name == "count" => "(i32.store (local.get $at) (call $left))".into(),
            Give::Number => "(i32.store (local.get $at) (i32.const 2))".into(),
            Give::Own if *name == "new" => "(i32.store (local.get $at) (call $make))".into(),
            Give::Own => "(i32.store (local.get $at) (call $a-thing))".into(),
            Give::Things => format!("(call $give-things (local.get $at) {len})"),
            Give::Bytes => format!(
                "(i32.store (local.get $at) {first}) (i32.store offset=4 (local.get $at) (call $size {len}))"
            ),
            Give::StringsOrWhy => format!(
                "(if (i32.eqz (call $says-why (local.get $at))) (then
                   (i32.store offset=4 (local.get $at) {first})
                   (i32.store offset=8 (local.get $at) (call $size {len}))))"
            ),
            Give::ThingOrWhy => "(if (i32.eqz (call $says-why (local.get $at))) (then
                   (i32.store offset=4 (local.get $at) (call $a-thing)))
                 (else (call $drop-mine)))"
                .into(),
            Give::BufferOrWhy => "(if (i32.eqz (call $says-why (local.get $at))) (then
                   (i32.store offset=4 (local.get $at) (call $a-buffer))))"
                .into(),
            Give::Stream | Give::Bare => format!(
                "(local.set $w (call $open (local.get $at) (i32.const {})))",
                usize::from(*gives == Give::Stream)
            ),
        };
        let load = gives.load();
        // What it does once it returned.
        let after = match name {
            &"open" | &"bare" => "(if (i32.eqz (call $wild)) (then (call $write-all (local.get $w))))",
            &"take" => "(if (i32.eqz (call $wild)) (then (call $read-all (local.get $v0) (local.get $v1))))",
            _ => "",
        };
        let busy = |by: &str| format!("(global.set $busy (i32.{by} (global.get $busy) (i32.const 1000)))");
        let locals = "(local $at i32) (local $w i64) (local $mode i32)";
        // (Nobody but the test asks for it, of one without a script.)
        let part = if *name == "count" { "" } else { "(call $part)" };
        let body = match is_async {
            true => format!(
                "{} {code} {part}
                 (local.set $mode (global.get $mode))
                 (if (i32.eq (local.get $mode) (i32.const 1)) (then
                   (global.set $mode (i32.const 0)) (call $never)))
                 (if (i32.eq (local.get $mode) (i32.const 2)) (then (return)))
                 (local.set $at (call $place)) {make}
                 (global.set $mode (i32.const 0))
                 (call ${returns} {load})
                 (if (i32.eq (local.get $mode) (i32.const 3)) (then (call ${returns} {load})))
                 {after} {part} {}",
                busy("add"),
                busy("sub"),
            ),
            false => {
                let gives = match gives.numbers() {
                    0 => "",
                    1 => "(i32.load (local.get $at))",
                    _ => "(local.get $at)",
                };
                format!(
                    "{code} {part} (local.set $at (call $place)) {make}
                 (global.set $mode (i32.const 0)) {gives}"
                )
            }
        };
        let result = match !is_async && gives.numbers() > 0 {
            true => " (result i32)",
            false => "",
        };
        writeln!(
            self.inside,
            "(func (export \"my-{name}\"){params}{result} {locals}\n{body})"
        )
        .unwrap();
    }
}

/// The steps that need no import but the component model's own functions.
const STEPS: [(&str, &str); 38] = [
    ("nothing", ""),
    (
        // The next step, many times.
        "again",
        "(if (global.get $again) (then (return)))
         (global.set $again (local.get $n))
         (block $done (loop $next
           (br_if $done (i32.eqz (global.get $again)))
           (call $step (i32.add (local.get $at) (i32.const STEP)))
           (global.set $again (i32.sub (global.get $again) (i32.const 1)))
           (br $next)))",
    ),
    (
        "stream",
        "(local.set $w (call $stream-new))
         (call $put (i32.const 3) (i32.wrap_i64 (local.get $w)))
         (call $put (i32.const 4) (call $second (local.get $w)))",
    ),
    (
        "write",
        "(local.set $x (call $idle (i32.const 4) (local.get $a)))
         (if (local.get $x) (then (call $note (call $write (local.get $x) (i32.const 0x10000) (local.get $n)))))",
    ),
    (
        "write.async",
        "(local.set $x (call $idle (i32.const 4) (local.get $a)))
         (if (local.get $x) (then (call $begun (i32.const 4) (local.get $x) (call $write-async (local.get $x) (i32.const 0x10000) (local.get $n)))))",
    ),
    (
        "read",
        "(local.set $x (call $idle (i32.const 3) (local.get $a)))
         (if (local.get $x) (then (call $note (call $read (local.get $x) (i32.const 0x20000) (local.get $n)))))",
    ),
    (
        "read.async",
        "(local.set $x (call $idle (i32.const 3) (local.get $a)))
         (if (local.get $x) (then (call $begun (i32.const 3) (local.get $x) (call $read-async (local.get $x) (i32.const 0x20000) (local.get $n)))))",
    ),
    (
        "cancel-read",
        "(local.set $x (call $busy (i32.const 3) (local.get $a)))
         (if (local.get $x) (then (call $settle (i32.const 3) (local.get $x)) (call $note (call $cancel-read (local.get $x)))))",
    ),
    (
        "cancel-write",
        "(local.set $x (call $busy (i32.const 4) (local.get $a)))
         (if (local.get $x) (then (call $settle (i32.const 4) (local.get $x)) (call $note (call $cancel-write (local.get $x)))))",
    ),
    (
        "drop-reader",
        "(local.set $x (call $take-idle (i32.const 3) (local.get $a)))
         (if (local.get $x) (then (call $drop-reader (local.get $x))))",
    ),
    (
        "drop-writer",
        "(local.set $x (call $take-idle (i32.const 4) (local.get $a)))
         (if (local.get $x) (then (call $drop-writer (local.get $x))))",
    ),
    (
        "future",
        "(local.set $w (call $future-new))
         (call $put (i32.const 5) (i32.wrap_i64 (local.get $w)))
         (call $put (i32.const 6) (call $second (local.get $w)))",
    ),
    (
        "end",
        "(local.set $x (call $idle (i32.const 6) (local.get $a)))
         (if (local.get $x) (then (call $note (call $write-end (local.get $x) (call $ending (local.get $b) (local.get $n))))))",
    ),
    (
        "end.async",
        "(local.set $x (call $idle (i32.const 6) (local.get $a)))
         (if (local.get $x) (then
           (call $begun (i32.const 6) (local.get $x) (call $write-end-async (local.get $x) (call $ending (local.get $b) (local.get $n))))))",
    ),
    (
        "read-end",
        "(local.set $x (call $take-idle (i32.const 5) (local.get $a)))
         (if (local.get $x) (then
           (call $note (call $read-end (local.get $x) (call $place)))
           (call $drop-end-reader (local.get $x))))",
    ),
    (
        "read-end.async",
        "(local.set $x (call $idle (i32.const 5) (local.get $a)))
         (if (local.get $x) (then (call $begun (i32.const 5) (local.get $x) (call $read-end-async (local.get $x) (call $place)))))",
    ),
    (
        "drop-end-reader",
        "(local.set $x (call $take-idle (i32.const 5) (local.get $a)))
         (if (local.get $x) (then (call $drop-end-reader (local.get $x))))",
    ),
    (
        "drop-end-writer",
        "(local.set $x (call $take-idle (i32.const 6) (local.get $a)))
         (if (local.get $x) (then (call $drop-end-writer (local.get $x))))",
    ),
    ("cancel", "(call $cancel-call (local.get $a) (i32.const 0))"),
    ("cancel.async", "(call $cancel-call (local.get $a) (i32.const 1))"),
    (
        "join",
        "(local.set $x (call $pick (i32.const 7) (local.get $a)))
         (if (local.get $x) (then (call $join (local.get $x) (call $the-set))))",
    ),
    (
        "join-reader",
        "(local.set $x (call $pick (i32.const 3) (local.get $a)))
         (if (local.get $x) (then (call $join (local.get $x) (call $the-set))))",
    ),
    ("wait", "(call $event (call $set-wait (call $the-set) (i32.const 0x5900)))"),
    ("poll", "(call $event (call $set-poll (call $the-set) (i32.const 0x5900)))"),
    ("yield", "(drop (call $yield))"),
    ("trap", "unreachable"),
    ("mode", "(global.set $mode (i32.rem_u (local.get $n) (i32.const 8)))"),
    (
        "hold-calls",
        "(global.set $held (i32.add (global.get $held) (i32.const 1))) (call $hold)",
    ),
    (
        "take-calls",
        "(if (i32.or (global.get $held) (i32.ge_u (local.get $a) (i32.const 252))) (then
           (global.set $held (i32.sub (global.get $held) (i32.const 1))) (call $unhold)))",
    ),
    (
        "buffer",
        "(call $put (i32.const 2) (call $make-buffer (i32.add (local.get $n) (i32.const 16))))",
    ),
    (
        "fill",
        "(local.set $x (call $pick (i32.const 2) (local.get $a)))
         (if (local.get $x) (then (call $fill (local.get $x) (select (local.get $n) (i32.and (local.get $n) (i32.const 15))
             (i32.ge_u (local.get $b) (i32.const 250))))))",
    ),
    (
        "drop-buffer",
        "(local.set $x (call $take (i32.const 2) (local.get $a)))
         (if (local.get $x) (then (call $drop-buffer (local.get $x))))",
    ),
    ("thing", "(call $put (i32.const 8) (call $make))"),
    (
        "drop-thing",
        "(local.set $x (call $take (i32.const 8) (local.get $a)))
         (if (local.get $x) (then (call $drop-thing (local.get $x))))",
    ),
    (
        "cancelled",
        "(if (i32.eq (local.get $a) (i32.const 1)) (then (call $task-cancel)))",
    ),
    (
        "expect",
        "(if (i32.ne (global.get $last) (local.get $n)) (then unreachable))",
    ),
    ("clear", "(global.set $last (i32.const -1))"),
    (
        "drop-set",
        "(if (global.get $set) (then (call $set-drop (global.get $set)) (global.set $set (i32.const 0))))",
    ),
];

/// The core functions of the component model, and of the kernel's shared
/// memory.
const GIVEN: [(&str, &str, &str); 33] = [
    ("stream-new", " (result i64)", "(canon stream.new $bytes)"),
    (
        "write",
        " (param i32 i32 i32) (result i32)",
        "(canon stream.write $bytes (memory $mem))",
    ),
    (
        "write-async",
        " (param i32 i32 i32) (result i32)",
        "(canon stream.write $bytes async (memory $mem))",
    ),
    (
        "read",
        " (param i32 i32 i32) (result i32)",
        "(canon stream.read $bytes (memory $mem))",
    ),
    (
        "read-async",
        " (param i32 i32 i32) (result i32)",
        "(canon stream.read $bytes async (memory $mem))",
    ),
    (
        "cancel-read",
        " (param i32) (result i32)",
        "(canon stream.cancel-read $bytes)",
    ),
    (
        "cancel-write",
        " (param i32) (result i32)",
        "(canon stream.cancel-write $bytes)",
    ),
    (
        "drop-reader",
        " (param i32)",
        "(canon stream.drop-readable $bytes)",
    ),
    (
        "drop-writer",
        " (param i32)",
        "(canon stream.drop-writable $bytes)",
    ),
    ("future-new", " (result i64)", "(canon future.new $end)"),
    (
        "write-end",
        " (param i32 i32) (result i32)",
        "(canon future.write $end (memory $mem) (realloc $realloc))",
    ),
    (
        "write-end-async",
        " (param i32 i32) (result i32)",
        "(canon future.write $end async (memory $mem) (realloc $realloc))",
    ),
    (
        "read-end",
        " (param i32 i32) (result i32)",
        "(canon future.read $end (memory $mem) (realloc $realloc))",
    ),
    (
        "read-end-async",
        " (param i32 i32) (result i32)",
        "(canon future.read $end async (memory $mem) (realloc $realloc))",
    ),
    (
        "drop-end-reader",
        " (param i32)",
        "(canon future.drop-readable $end)",
    ),
    (
        "drop-end-writer",
        " (param i32)",
        "(canon future.drop-writable $end)",
    ),
    (
        "subtask-cancel",
        " (param i32) (result i32)",
        "(canon subtask.cancel)",
    ),
    (
        "subtask-cancel-async",
        " (param i32) (result i32)",
        "(canon subtask.cancel async)",
    ),
    ("subtask-drop", " (param i32)", "(canon subtask.drop)"),
    ("set-new", " (result i32)", "(canon waitable-set.new)"),
    (
        "set-wait",
        " (param i32 i32) (result i32)",
        "(canon waitable-set.wait (memory $mem))",
    ),
    (
        "set-poll",
        " (param i32 i32) (result i32)",
        "(canon waitable-set.poll (memory $mem))",
    ),
    ("set-drop", " (param i32)", "(canon waitable-set.drop)"),
    ("join", " (param i32 i32)", "(canon waitable.join)"),
    ("yield", " (result i32)", "(canon thread.yield)"),
    ("hold", "", "(canon backpressure.inc)"),
    ("unhold", "", "(canon backpressure.dec)"),
    ("task-cancel", "", "(canon task.cancel)"),
    (
        "make-buffer",
        " (param i32) (result i32)",
        "(canon lower (func $memory \"make\"))",
    ),
    (
        "fill",
        " (param i32 i32)",
        "(canon lower (func $memory \"fill\"))",
    ),
    ("drop-buffer", " (param i32)", "(canon resource.drop $buffer)"),
    (
        "thing-new",
        " (param i32) (result i32)",
        "(canon resource.new $mine)",
    ),
    ("drop-thing", " (param i32)", "(canon resource.drop $mine)"),
];

/// The core module's functions that every component has. What a component has is
/// in tables of 64, by kind: things of `all` (0), things of `each` (1), buffers
/// (2), readable and writable ends of streams (3, 4) and of futures (5, 6), calls
/// under way (7), its own things (8), and providers (10).
const COMMON: &str = r#"
    (global $script (mut i32) (i32.const 0))
    (global $next (mut i32) (i32.const 0))
    (global $mode (mut i32) (i32.const 0))
    (global $last (mut i32) (i32.const -1))
    (global $ptr (mut i32) (i32.const 0))
    (global $len (mut i32) (i32.const 0))
    (global $set (mut i32) (i32.const 0))
    (global $made (mut i32) (i32.const 0))
    (global $again (mut i32) (i32.const 0))
    (global $held (mut i32) (i32.const 0))
    (global $busy (mut i32) (i32.const 0))
    (global $places (mut i32) (i32.const 0))
    (func $second (param i64) (result i32)
      (i32.wrap_i64 (i64.shr_u (local.get 0) (i64.const 32))))
    (func $wild (result i32) (i32.ne (global.get $script) (i32.const 0)))
    ;; Room for a result, for a while.
    (func $place (result i32)
      (global.set $places (i32.and (i32.add (global.get $places) (i32.const 1)) (i32.const 63)))
      (i32.add (i32.const 0x4000) (i32.shl (global.get $places) (i32.const 5))))
    (func $slot (param $kind i32) (param $x i32) (result i32)
      (i32.add (i32.const 0x1000) (i32.add (i32.shl (local.get $kind) (i32.const 8))
        (i32.shl (i32.and (local.get $x) (i32.const 63)) (i32.const 2)))))
    ;; Where one of the kind is, from the `x`th on, or 0.
    (func $find (param $kind i32) (param $x i32) (result i32) (local $i i32) (local $at i32)
      (loop $next
        (local.set $at (call $slot (local.get $kind) (i32.add (local.get $x) (local.get $i))))
        (if (i32.load (local.get $at)) (then (return (local.get $at))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $next (i32.lt_u (local.get $i) (i32.const 64))))
      (i32.const 0))
    ;; Each has a mark (0x2000 bytes on) while something is under way with it.
    (func $marked (param $kind i32) (param $x i32) (param $mark i32) (result i32) (local $i i32) (local $at i32)
      (if (i32.ge_u (local.get $x) (i32.const 252)) (then
        (return (call $pick (local.get $kind) (local.get $x)))))
      (loop $next
        (local.set $at (call $slot (local.get $kind) (i32.add (local.get $x) (local.get $i))))
        (if (i32.and (i32.ne (i32.load (local.get $at)) (i32.const 0))
            (i32.eq (i32.load offset=0x2000 (local.get $at)) (local.get $mark))) (then
          (return (i32.load (local.get $at)))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $next (i32.lt_u (local.get $i) (i32.const 64))))
      (i32.const 0))
    (func $idle (param i32 i32) (result i32) (call $marked (local.get 0) (local.get 1) (i32.const 0)))
    (func $busy (param i32 i32) (result i32) (call $marked (local.get 0) (local.get 1) (i32.const 1)))
    (func $take-idle (param $kind i32) (param $x i32) (result i32) (local $handle i32) (local $at i32)
      (local.set $handle (call $idle (local.get $kind) (local.get $x)))
      (if (local.get $handle) (then
        (local.set $at (call $where (local.get $kind) (local.get $handle)))
        (if (local.get $at) (then (i32.store (local.get $at) (i32.const 0))))))
      (local.get $handle))
    ;; Where the handle is noted, or 0.
    (func $where (param $kind i32) (param $handle i32) (result i32) (local $i i32) (local $at i32)
      (loop $next
        (local.set $at (call $slot (local.get $kind) (local.get $i)))
        (if (i32.eq (i32.load (local.get $at)) (local.get $handle)) (then (return (local.get $at))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $next (i32.lt_u (local.get $i) (i32.const 64))))
      (i32.const 0))
    ;; A read or a write that does not wait gave this.
    (func $begun (param $kind i32) (param $handle i32) (param $result i32) (local $at i32)
      (call $note (local.get $result))
      (local.set $at (call $where (local.get $kind) (local.get $handle)))
      (if (local.get $at) (then
        (i32.store offset=0x2000 (local.get $at) (i32.eq (local.get $result) (i32.const -1))))))
    (func $settle (param $kind i32) (param $handle i32) (local $at i32)
      (local.set $at (call $where (local.get $kind) (local.get $handle)))
      (if (local.get $at) (then (i32.store offset=0x2000 (local.get $at) (i32.const 0)))))
    (func $put (param $kind i32) (param $handle i32) (local $i i32) (local $at i32)
      (loop $next
        (local.set $at (call $slot (local.get $kind) (local.get $i)))
        (if (i32.eqz (i32.load (local.get $at))) (then
          (i32.store (local.get $at) (local.get $handle))
          (i32.store offset=0x2000 (local.get $at) (i32.const 0)) (return)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $next (i32.lt_u (local.get $i) (i32.const 64)))))
    (func $put-list (param $kind i32) (param $at i32) (param $count i32)
      (if (i32.gt_u (local.get $count) (i32.const 64)) (then (local.set $count (i32.const 64))))
      (block $done (loop $next
        (br_if $done (i32.eqz (local.get $count)))
        (call $put (local.get $kind) (i32.load (local.get $at)))
        (local.set $at (i32.add (local.get $at) (i32.const 4)))
        (local.set $count (i32.sub (local.get $count) (i32.const 1)))
        (br $next))))
    (func $put-all (param $kind i32) (param $at i32)
      (call $put-list (local.get $kind) (i32.load (local.get $at)) (i32.load offset=4 (local.get $at))))
    ;; A handle of the kind, or 0. From 252 on, `x` stands for any handle.
    (func $pick (param $kind i32) (param $x i32) (result i32)
      (if (i32.ge_u (local.get $x) (i32.const 252)) (then
        (return (i32.sub (local.get $x) (i32.const 251)))))
      (local.set $x (call $find (local.get $kind) (local.get $x)))
      (if (result i32) (local.get $x) (then (i32.load (local.get $x))) (else (i32.const 0))))
    (func $take (param $kind i32) (param $x i32) (result i32) (local $handle i32)
      (local.set $handle (call $pick (local.get $kind) (local.get $x)))
      (if (i32.ge_u (local.get $x) (i32.const 252)) (then (return (local.get $handle))))
      (if (local.get $handle) (then
        (i32.store (call $find (local.get $kind) (local.get $x)) (i32.const 0))))
      (local.get $handle))
    ;; Up to seven of the kind in a list, or as many as nobody has.
    (func $gather (param $kind i32) (param $x i32) (local $at i32) (local $handle i32)
      (global.set $ptr (call $place))
      (global.set $len (i32.const 0))
      (if (i32.eq (local.get $x) (i32.const 255)) (then
        (global.set $len (i32.const 0x4000001)) (return)))
      (block $done (loop $next
        (br_if $done (i32.ge_u (global.get $len) (i32.and (local.get $x) (i32.const 7))))
        (local.set $handle (call $take (local.get $kind) (i32.const 0)))
        (br_if $done (i32.eqz (local.get $handle)))
        (i32.store (i32.add (global.get $ptr) (i32.shl (global.get $len) (i32.const 2))) (local.get $handle))
        (global.set $len (i32.add (global.get $len) (i32.const 1)))
        (br $next))))
    ;; A few strings, or thousands that are all the same bytes.
    (func $say (param $x i32) (param $n i32) (local $i i32) (local $size i32)
      (global.set $ptr (i32.const 0x6000))
      (global.set $len (i32.and (local.get $n) (i32.const 15)))
      (local.set $size (i32.shr_u (local.get $n) (i32.const 4)))
      (if (i32.ge_u (local.get $x) (i32.const 250)) (then
        (global.set $len (i32.and (local.get $n) (i32.const 4095)))
        (local.set $size (i32.const 0x20000))))
      (if (i32.eq (local.get $x) (i32.const 255)) (then (local.set $size (i32.const -8))))
      (block $done (loop $next
        (br_if $done (i32.ge_u (local.get $i) (global.get $len)))
        (i32.store (i32.add (i32.const 0x6000) (i32.shl (local.get $i) (i32.const 3))) (i32.const 0x10000))
        (i32.store (i32.add (i32.const 0x6004) (i32.shl (local.get $i) (i32.const 3))) (local.get $size))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next))))
    (func $some-bytes (param $x i32) (param $n i32)
      (global.set $ptr (i32.const 0x10000))
      (global.set $len (local.get $n))
      (if (i32.ge_u (local.get $x) (i32.const 250)) (then
        (global.set $len (i32.shl (local.get $n) (i32.const 8))))))
    ;; The value of a future: how a stream ended.
    (func $ending (param $x i32) (param $n i32) (result i32) (local $at i32)
      (local.set $at (call $place))
      (i32.store (local.get $at) (i32.and (local.get $x) (i32.const 1)))
      (i32.store offset=4 (local.get $at) (i32.const 0x10000))
      (i32.store offset=8 (local.get $at) (local.get $n))
      (local.get $at))
    (func $note (param i32) (global.set $last (local.get 0)))
    ;; A call gave what is at `at`, of the shape `Give`.
    (func $got (param $shape i32) (param $kind i32) (param $at i32)
      (if (i32.eq (local.get $shape) (i32.const 1)) (then (call $note (i32.load (local.get $at)))))
      (if (i32.eq (local.get $shape) (i32.const 2)) (then
        (call $note (i32.const 100)) (call $put (local.get $kind) (i32.load (local.get $at)))))
      (if (i32.eq (local.get $shape) (i32.const 3)) (then
        (call $note (i32.add (i32.const 200) (i32.load offset=4 (local.get $at))))
        (call $put-all (local.get $kind) (local.get $at))))
      (if (i32.eq (local.get $shape) (i32.const 4)) (then
        (call $note (i32.load offset=4 (local.get $at)))))
      (if (i32.and (i32.ge_u (local.get $shape) (i32.const 5)) (i32.le_u (local.get $shape) (i32.const 7))) (then
        (call $note (i32.add (i32.const 300) (i32.load8_u (local.get $at))))
        (if (i32.eqz (i32.load8_u (local.get $at))) (then
          (if (i32.eq (local.get $shape) (i32.const 5)) (then
            (call $put (local.get $kind) (i32.load offset=4 (local.get $at)))))
          (if (i32.eq (local.get $shape) (i32.const 6)) (then
            (call $put (i32.const 2) (i32.load offset=4 (local.get $at)))))))))
      (if (i32.ge_u (local.get $shape) (i32.const 8)) (then
        (call $put (i32.const 3) (i32.load (local.get $at)))))
      (if (i32.eq (local.get $shape) (i32.const 8)) (then
        (call $put (i32.const 5) (i32.load offset=4 (local.get $at))))))
    ;; A call has this status (state | subtask << 4).
    (func $started (param $status i32) (param $shape i32) (param $kind i32) (param $at i32) (local $slot i32)
      (if (i32.eq (i32.and (local.get $status) (i32.const 15)) (i32.const 2)) (then
        (call $got (local.get $shape) (local.get $kind) (local.get $at)) (return)))
      (local.set $status (i32.shr_u (local.get $status) (i32.const 4)))
      (call $put (i32.const 7) (local.get $status))
      (local.set $slot (call $where (i32.const 7) (local.get $status)))
      (if (local.get $slot) (then
        (i32.store offset=0x1000 (local.get $slot) (local.get $at))
        (i32.store offset=0x1100 (local.get $slot)
          (i32.or (local.get $shape) (i32.shl (local.get $kind) (i32.const 8)))))))
    ;; The call at `slot` is over, in this state.
    (func $over (param $slot i32) (param $state i32)
      (call $subtask-drop (i32.load (local.get $slot)))
      (i32.store (local.get $slot) (i32.const 0))
      (if (i32.eq (local.get $state) (i32.const 2)) (then
        (call $got
          (i32.and (i32.load offset=0x1100 (local.get $slot)) (i32.const 255))
          (i32.shr_u (i32.load offset=0x1100 (local.get $slot)) (i32.const 8))
          (i32.load offset=0x1000 (local.get $slot))))))
    (func $cancel-call (param $x i32) (param $async i32) (local $slot i32) (local $state i32) (local $handle i32)
      (local.set $slot (call $find (i32.const 7) (local.get $x)))
      (if (i32.eqz (local.get $slot)) (then (return)))
      (local.set $handle (i32.load (local.get $slot)))
      (if (local.get $async)
        (then (local.set $state (call $subtask-cancel-async (local.get $handle))))
        (else (local.set $state (call $subtask-cancel (local.get $handle)))))
      (if (i32.lt_u (i32.sub (local.get $state) (i32.const 2)) (i32.const 3)) (then
        (call $over (local.get $slot) (local.get $state)))))
    (func $the-set (result i32)
      (if (i32.eqz (global.get $set)) (then (global.set $set (call $set-new))))
      (global.get $set))
    (func $event (param $kind i32) (local $slot i32)
      ;; Of a stream (2, 3) or a future (4, 5): it is no longer under way.
      (if (i32.lt_u (i32.sub (local.get $kind) (i32.const 2)) (i32.const 4)) (then
        (call $settle (i32.add (local.get $kind) (i32.const 1)) (i32.load (i32.const 0x5900)))))
      (if (i32.ne (local.get $kind) (i32.const 1)) (then (return)))
      (local.set $slot (call $where (i32.const 7) (i32.load (i32.const 0x5900))))
      (if (i32.eqz (local.get $slot)) (then (return)))
      (if (i32.ge_u (i32.load (i32.const 0x5904)) (i32.const 2)) (then
        (call $over (local.get $slot) (i32.load (i32.const 0x5904))))))
    (func $never (loop $again (drop (call $set-wait (call $set-new) (i32.const 0x5900))) (br $again)))
    ;; How many of its things are left, and a thousand for each call.
    (func $left (result i32)
      (i32.add (i32.sub (global.get $made) (call $gone)) (global.get $busy)))
    (func $make (result i32)
      (global.set $made (i32.add (global.get $made) (i32.const 1)))
      (call $thing-new (i32.const 7)))
    ;; One that it was given, or a new one. In the mode 4, any handle.
    (func $a-thing (result i32) (local $thing i32)
      (if (i32.eq (global.get $mode) (i32.const 4)) (then (return (i32.const 3))))
      (local.set $thing (call $take (i32.const 8) (i32.const 0)))
      (if (result i32) (local.get $thing) (then (local.get $thing)) (else (call $make))))
    (func $drop-mine (local $thing i32)
      (local.set $thing (call $take (i32.const 8) (i32.const 0)))
      (if (local.get $thing) (then (call $drop-thing (local.get $thing)))))
    (func $a-buffer (result i32) (local $buffer i32)
      (if (i32.eq (global.get $mode) (i32.const 4)) (then (return (i32.const 3))))
      (local.set $buffer (call $take (i32.const 2) (i32.const 0)))
      (if (result i32) (local.get $buffer) (then (local.get $buffer))
        (else (call $make-buffer (i32.const 10)))))
    (func $give-things (param $at i32) (param $count i32) (local $i i32) (local $list i32)
      (local.set $list (call $place))
      (if (i32.gt_u (local.get $count) (i32.const 8)) (then (local.set $count (i32.const 8))))
      (i32.store (local.get $at) (local.get $list))
      (i32.store offset=4 (local.get $at) (call $size (local.get $count)))
      (block $done (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $count)))
        (i32.store (i32.add (local.get $list) (i32.shl (local.get $i) (i32.const 2))) (call $a-thing))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next))))
    ;; The size of a list that it returns. In the mode 5, one that it has not.
    (func $size (param i32) (result i32)
      (if (result i32) (i32.eq (global.get $mode) (i32.const 5))
        (then (i32.const 0x4000001)) (else (local.get 0))))
    ;; In the mode 6, return an error.
    (func $says-why (param $at i32) (result i32) (local $why i32)
      (local.set $why (i32.eq (global.get $mode) (i32.const 6)))
      (i32.store (local.get $at) (local.get $why))
      (i32.store offset=4 (local.get $at) (i32.const 0x10000))
      (i32.store offset=8 (local.get $at) (i32.const 1000))
      (local.get $why))
    ;; Put a stream's readable end at `at`, and a future's if it has one. Gives
    ;; the writable ends.
    (func $open (param $at i32) (param $future i32) (result i64)
      (local $s i64) (local $f i64) (local $x i32)
      (if (i32.and (call $wild) (i32.eq (global.get $mode) (i32.const 7))) (then
        ;; Pass on what it has.
        (local.set $x (call $take-idle (i32.const 3) (i32.const 0)))
        (if (local.get $x) (then
          (i32.store (local.get $at) (local.get $x))
          (if (i32.eqz (local.get $future)) (then (return (i64.const 0))))
          (local.set $x (call $take-idle (i32.const 5) (i32.const 0)))
          (if (local.get $x) (then
            (i32.store offset=4 (local.get $at) (local.get $x))
            (return (i64.const 0))))))))
      (local.set $s (call $stream-new))
      (i32.store (local.get $at) (i32.wrap_i64 (local.get $s)))
      (if (local.get $future) (then
        (local.set $f (call $future-new))
        (i32.store offset=4 (local.get $at) (i32.wrap_i64 (local.get $f)))))
      (if (call $wild) (then
        (call $put (i32.const 4) (call $second (local.get $s)))
        (if (local.get $future) (then (call $put (i32.const 6) (call $second (local.get $f)))))))
      (i64.or (i64.shr_u (local.get $s) (i64.const 32))
        (i64.and (local.get $f) (i64.const 0xffffffff00000000))))
    ;; A thousand bytes, then the end. (These two wait, maybe for longer than
    ;; there is room at a `$place`.)
    (func $write-all (param $ends i64) (local $left i32) (local $r i32) (local $s i32) (local $f i32)
      (local.set $s (i32.wrap_i64 (local.get $ends)))
      (local.set $f (call $second (local.get $ends)))
      (local.set $left (i32.const 1000))
      (block $done (loop $next
        (br_if $done (i32.eqz (local.get $left)))
        (local.set $r (call $write (local.get $s) (i32.const 0x10000) (local.get $left)))
        (local.set $left (i32.sub (local.get $left) (i32.shr_u (local.get $r) (i32.const 4))))
        (br_if $next (i32.eqz (i32.and (local.get $r) (i32.const 15))))))
      (call $drop-writer (local.get $s))
      (if (local.get $f) (then
        (drop (call $write-end (local.get $f) (i32.const 0x5A00)))
        (call $drop-end-writer (local.get $f)))))
    (func $read-all (param $s i32) (param $f i32) (local $r i32)
      (loop $next
        (local.set $r (call $read (local.get $s) (i32.const 0x20000) (i32.const 300)))
        (br_if $next (i32.eqz (i32.and (local.get $r) (i32.const 15)))))
      (call $drop-reader (local.get $s))
      (drop (call $read-end (local.get $f) (i32.const 0x5A20)))
      (call $drop-end-reader (local.get $f)))
    ;; The next few steps of the script.
    (func $part (local $i i32)
      (if (i32.eqz (global.get $script)) (then (return)))
      (block $done (loop $next
        (br_if $done (i32.ge_u (local.get $i) (i32.const PART)))
        (if (i32.ge_u (global.get $next) (global.get $script)) (then (global.set $next (i32.const 0))))
        (global.set $next (i32.add (global.get $next) (i32.const STEP)))
        (call $step (i32.sub (i32.add (i32.const 0x30000) (global.get $next)) (i32.const STEP)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next))))
    (func (export "load") (param $at i32) (param $len i32)
      (memory.copy (i32.const 0x30000) (local.get $at) (local.get $len))
      (global.set $script (local.get $len)))
    (func (export "run") (local $at i32)
      (block $done (loop $next
        (br_if $done (i32.ge_u (local.get $at) (global.get $script)))
        (call $step (i32.add (i32.const 0x30000) (local.get $at)))
        (local.set $at (i32.add (local.get $at) (i32.const STEP)))
        (br $next))))
"#;

/// The component that imports `imports` and exports `exports`, and the names of
/// its steps, in the order of their numbers.
pub fn component(imports: &[&str], exports: Option<&str>) -> (String, Vec<String>) {
    let mut made = Component::default();
    for (name, ty, definition) in GIVEN {
        made.give(name, ty, definition);
    }
    for (name, code) in STEPS {
        made.step(name, code);
    }
    for &interface in imports {
        let (name, kind) = match interface {
            ALL => ("all", "(i32.const 0)"),
            _ => ("each", "(i32.const 1)"),
        };
        made.import(interface, name, kind);
    }
    if let Some(interface) = exports {
        made.export(interface);
    }
    let Component {
        instances,
        outside,
        imports,
        given,
        inside,
        exports,
        steps,
    } = made;
    let mut run = String::new();
    for (number, (_, code)) in steps.iter().enumerate() {
        if !code.is_empty() {
            writeln!(
                run,
                "(if (i32.eq (local.get $code) (i32.const {number})) (then {code} (return)))"
            )
            .unwrap();
        }
    }
    let text = format!(
        r#"(component
  (import "squire:shared/memory@0.1.0" (instance $memory
    (export "shared-buffer" (type $buffer (sub resource)))
    (export "make" (func (param "size" u32) (result (own $buffer))))
    (export "fill" (func (param "buffer" (borrow $buffer)) (param "end" u32)))))
  (alias export $memory "shared-buffer" (type $buffer))
  {instances}
  (type $bytes (stream u8))
  (type $end (future (result (error string))))
  (core module $libc
    (memory (export "mem") 32)
    (global $free (mut i32) (i32.const 0x40000))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) (local $at i32)
      (if (i32.gt_u (local.get 3) (i32.const 0x3000000)) (then unreachable))
      (local.set $at (i32.and (i32.add (global.get $free) (i32.const 7)) (i32.const -8)))
      (global.set $free (i32.add (local.get $at) (local.get 3)))
      (if (i32.gt_u (global.get $free) (i32.const 0x1f0000)) (then
        (local.set $at (i32.const 0x40000))
        (global.set $free (i32.add (local.get $at) (local.get 3)))))
      (block $fits (loop $more
        (br_if $fits (i32.le_u (global.get $free) (i32.mul (memory.size) (i32.const 0x10000))))
        (if (i32.eq (memory.grow (i32.const 64)) (i32.const -1)) (then unreachable))
        (br $more)))
      (local.get $at)))
  (core instance $libc (instantiate $libc))
  (alias core export $libc "mem" (core memory $mem))
  (alias core export $libc "realloc" (core func $realloc))
  (core module $things
    (global $gone (mut i32) (i32.const 0))
    (func (export "gone") (result i32) (global.get $gone))
    (func (export "drop") (param i32) (global.set $gone (i32.add (global.get $gone) (i32.const 1)))))
  (core instance $things (instantiate $things))
  (type $mine (resource (rep i32) (dtor (core func $things "drop"))))
  {outside}
  (alias core export $things "gone" (core func $gone))
  (core module $m
    (import "" "mem" (memory 1))
    (import "" "gone" (func $gone (result i32)))
    {imports}
    {COMMON}
    {inside}
    (func $step (param $at i32)
      (local $code i32) (local $a i32) (local $b i32) (local $c i32) (local $n i32)
      (local $x i32) (local $w i64)
      (local.set $code (i32.load8_u (local.get $at)))
      (local.set $a (i32.load8_u offset=1 (local.get $at)))
      (local.set $b (i32.load8_u offset=2 (local.get $at)))
      (local.set $c (i32.load8_u offset=3 (local.get $at)))
      (local.set $n (i32.load16_u offset=4 (local.get $at)))
      {run}))
  (core instance $i (instantiate $m (with "" (instance
    (export "mem" (memory $mem))
    (export "gone" (func $gone))
    {given}))))
  (func (export "load") (param "script" (list u8))
    (canon lift (core func $i "load") (memory $mem) (realloc $realloc)))
  (func (export "run") async (canon lift (core func $i "run")))
  {exports})
"#
    );
    let text = text
        .replace("(i32.const PART)", &format!("(i32.const {PART})"))
        .replace("(i32.const STEP)", &format!("(i32.const {STEP})"));
    (text, steps.into_iter().map(|(name, _)| name).collect())
}
