//! The logs of fakes: `Display.calls`, which a test reads to see what the code
//! asked of the interface that the fake stands in for.
//!
//! The log is a list of an enum with a case for each function, in the order
//! they were called. The functions of a resource have its name before theirs,
//! and the resource itself is a number, 1 for the first of its type that the
//! fake made:
//!
//! ```text
//! enum Egress.Call {
//!     Connect { host: Str, port: U16 },
//!     ConnectionWrite { connection: Int, data: Bytes },
//! }
//! ```
//!
//! What it cannot keep is left out: Streams, and what holds a resource or one. So
//! is the end of a resource, its `drop`.
//!
//! A fake has a log only if some code names it. The code made for the world's
//! imports then has the enum, and for each function one that puts a call in the
//! log (`Egress.__note_connect`). `lang/parser/fakes.sq` defines the variable,
//! and has the fake's functions call those as they start.

use crate::abi::AbiType;
use crate::module::{Descriptor, Func, FuncKind, faked_type, param_name, type_name};
use crate::package::{Faked, short_name};
use std::fmt::Write as _;

/// The log of a fake.
pub(crate) struct Log {
    /// The interface: `Egress`.
    pub of: String,
    /// The enum of its calls: `Egress.Call`.
    pub calls: String,
    noted: Vec<Call>,
    /// The resources that the fake numbers.
    numbered: Vec<String>,
}

/// How the calls of a function go in a log.
pub(crate) struct Call {
    /// The function: `Egress.connect`.
    name: String,
    case: String,
    fields: Vec<Field>,
    /// The function's parameters that they are made of, `self` last.
    pub given: Vec<String>,
}

/// A field of a call's case, whose type and value are code.
struct Field {
    name: String,
    ty: String,
    value: String,
}

impl Log {
    /// How calls of `func` go in it, if they do.
    pub fn call_of(&self, desc: &Descriptor, func: &Func) -> Option<&Call> {
        let name = desc.import_name(func);
        self.noted.iter().find(|call| call.name == name)
    }

    /// The enum, and the functions that put calls in the log and number the resources.
    pub fn code(&self, desc: &Descriptor) -> String {
        let mut out = String::new();
        let cases = self.noted.iter().map(|call| match &call.fields[..] {
            [] => call.case.clone(),
            fields => format!(
                "{} {{ {} }}",
                call.case,
                joined(fields, |f| format!("{}: {}", f.name, f.ty))
            ),
        });
        _ = writeln!(
            out,
            "enum {} {{ {} }}",
            self.calls,
            cases.collect::<Vec<_>>().join(", ")
        );
        for name in &self.numbered {
            let made = format!("__made_{}", name.replace('.', "_"));
            _ = writeln!(out, "var {made} = 0");
            _ = writeln!(out, "fn {name}.__next() -> Int {{ {made} += 1; {made} }}");
        }
        for call in &self.noted {
            let func = desc.imports.iter().find(|f| desc.import_name(f) == call.name);
            let func = func.expect("it is of an import");
            let params = call.given.iter().map(|given| {
                let at = func.names.iter().position(|name| name == given);
                let ty = &func.params[at.expect("it is a parameter")];
                format!("{given}__: {}", desc.squire_type(ty))
            });
            let params = params.collect::<Vec<_>>().join(", ");
            let case = match &call.fields[..] {
                [] => format!(".{}", call.case),
                fields => format!(
                    ".{} {{ {} }}",
                    call.case,
                    joined(fields, |f| format!("{}: {}", f.name, f.value))
                ),
            };
            let (of, short) = call.name.rsplit_once('.').expect("it is an interface's");
            _ = writeln!(
                out,
                "fn {of}.__note_{short}({params}) {{ {}.calls.push({case}) }}",
                self.of
            );
        }
        out
    }
}

fn joined(fields: &[Field], shown: impl Fn(&Field) -> String) -> String {
    fields.iter().map(shown).collect::<Vec<_>>().join(", ")
}

impl Call {
    /// The call of the function that puts it in the log, in the import itself, which the
    /// fake leaves out. That function's parameters have the import's names with `__` after
    /// them: it is no method, and one could hide a function it calls (`bytes`).
    pub fn note(&self) -> String {
        let (of, short) = self.name.rsplit_once('.').expect("it is an interface's");
        let given = self.given.iter().map(|name| format!("{name}__: {name}"));
        format!("{of}.__note_{short}({})", given.collect::<Vec<_>>().join(", "))
    }
}

/// Whether a fake can leave `func` out and do nothing when it is called: it has nothing to say
/// but that all went well.
pub(crate) fn can_be_left_out(func: &Func) -> bool {
    matches!(
        func.kind,
        FuncKind::Free | FuncKind::Method(_) | FuncKind::Static(_)
    ) && matches!(func.result, None | Some(AbiType::Result(None, _)))
}

/// `TcpConnection` as the name of a field: `tcp_connection`.
fn field_of_type(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_uppercase() && !out.is_empty() {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

impl Descriptor {
    /// The logs of those of `fakes` that have one.
    pub(crate) fn logs(&self, fakes: &[Faked]) -> Vec<Log> {
        fakes.iter().filter_map(|fake| self.log(fake, fakes)).collect()
    }

    fn log(&self, fake: &Faked, fakes: &[Faked]) -> Option<Log> {
        if !fake.is_read {
            return None;
        }
        let of_it = |f: &&Func| {
            (f.interface.as_deref()).is_some_and(|i| type_name(i) == *fake.name)
                && !matches!(f.kind, FuncKind::Link | FuncKind::Drop(_))
        };
        let imports = self.imports.iter().filter(of_it);
        let mut noted: Vec<Call> = Vec::new();
        for mut call in imports.filter_map(|func| self.noted(func, fakes)) {
            // `file-read` and the `read` of a resource `file` would be one case.
            while noted.iter().any(|other| other.case == call.case) {
                call.case.push('_');
            }
            noted.push(call);
        }
        if noted.is_empty() {
            return None;
        }
        // Unless the interface has a type of that name.
        let calls = format!("{}.Call", fake.name);
        let is_taken = self.types.iter().any(|t| t.name() == calls);
        let resources = fake.types.iter().filter(|t| t.is_resource);
        Some(Log {
            of: fake.name.to_string(),
            calls: if is_taken {
                format!("{}.FakeCall", fake.name)
            } else {
                calls
            },
            noted,
            numbered: resources.map(|t| t.name.to_string()).collect(),
        })
    }

    /// How calls of `func` go in the log of its fake: not if they need a resource that no fake
    /// makes.
    fn noted(&self, func: &Func, fakes: &[Faked]) -> Option<Call> {
        let resource = |t: &u32| self.types[*t as usize].name();
        // A fake has a number for each resource it makes only if it has a log itself.
        let is_numbered = |name: &str| {
            let mut logged = fakes.iter().filter(|f| f.is_read);
            logged.any(|f| f.types.iter().any(|t| t.is_resource && *t.name == *name))
        };
        let own = func.kind.resource().map(|t| short_name(resource(&t)));
        let mut call = Call {
            name: self.import_name(func),
            case: own.unwrap_or_default().to_string() + &type_name(&func.name),
            fields: Vec::new(),
            given: Vec::new(),
        };
        for (name, ty) in func.names.iter().zip(&func.params) {
            let (field, ty, value) = match ty {
                AbiType::Own(t) | AbiType::Borrow(t) => {
                    if !faked_type(fakes, resource(t)) {
                        return None;
                    }
                    if !is_numbered(resource(t)) {
                        continue;
                    }
                    let field = match &name[..] {
                        "self" => param_name(&field_of_type(short_name(resource(t)))),
                        _ => name.clone(),
                    };
                    let is_taken = field != *name && func.names.contains(&field);
                    let field = if is_taken { format!("this_{field}") } else { field };
                    (field, "Int".to_string(), format!("{name}__.__number"))
                }
                ty if self.holds(ty, &mut |t| {
                    matches!(t, AbiType::Own(_) | AbiType::Borrow(_) | AbiType::Stream(_))
                }) =>
                {
                    continue;
                }
                // What is lent has to be copied to be kept.
                AbiType::List(item) => {
                    let copy = if matches!(**item, AbiType::U8) {
                        "bytes"
                    } else {
                        "list"
                    };
                    (
                        name.clone(),
                        self.squire_type(ty).to_string(),
                        format!("{copy}({name}__)"),
                    )
                }
                ty => (
                    name.clone(),
                    self.squire_type(ty).to_string(),
                    format!("{name}__"),
                ),
            };
            call.fields.push(Field {
                name: field,
                ty,
                value,
            });
            call.given.push(name.clone());
        }
        // So that an error numbers the others as calls of it do.
        call.given.sort_by_key(|name| name == "self");
        Some(call)
    }
}
