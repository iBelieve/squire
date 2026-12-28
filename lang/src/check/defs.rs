//! The code of the functions that the inputs so far define.

use crate::ast::{Block, FnDef, ImplDef, StmtKind};
use std::collections::BTreeMap;
use std::rc::Rc;

/// The code of the functions defined so far.
#[derive(Debug, Clone, Default)]
pub struct Defs {
    /// Functions and methods, by their global names.
    fns: BTreeMap<Rc<str>, Rc<FnDef>>,
    /// Traits' default methods, by trait and method: `Show.show`.
    defaults: BTreeMap<Rc<str>, Rc<FnDef>>,
}

impl Defs {
    /// The function or method with this global name.
    pub fn function(&self, name: &str) -> Option<&Rc<FnDef>> {
        self.fns.get(name)
    }

    /// Add what `program` defines.
    pub fn add(&mut self, program: &Block) {
        // Traits first: an impl can come before its trait.
        for stmt in &program.stmts {
            if let StmtKind::Trait(def) = &stmt.kind {
                let of_trait = format!("{}.", def.name);
                self.defaults.retain(|name, _| !name.starts_with(&of_trait));
                for method in def.methods.iter().filter(|m| m.default) {
                    let name = method.def.name.clone().expect("a method has a name");
                    self.defaults.insert(name, method.def.clone());
                }
            }
        }
        for stmt in &program.stmts {
            match &stmt.kind {
                StmtKind::Fn(def) => {
                    if let Some(name) = &def.name {
                        self.fns.insert(name.clone(), def.clone());
                    }
                }
                StmtKind::Impl(def) => self.add_impl(def),
                _ => {}
            }
        }
    }

    fn add_impl(&mut self, def: &ImplDef) {
        // Those it leaves to the trait may have had code of their own.
        for name in self.defaults.keys() {
            if let Some((of, method)) = name.rsplit_once('.')
                && *of == *def.trait_name
            {
                self.fns.remove(&*format!("{}.{method}", def.target));
            }
        }
        for method in &def.methods {
            let name = method.name.clone().expect("a method has a name");
            self.fns.insert(name, method.clone());
        }
    }

    /// The code of the global function `name`: its own, or the default that
    /// its type's impl of `owner` left it.
    pub fn get(&self, name: &str, owner: Option<&Rc<str>>) -> Option<&Rc<FnDef>> {
        let default = || {
            let (_, method) = name.rsplit_once('.')?;
            self.defaults.get(&*format!("{}.{method}", owner?))
        };
        self.fns.get(name).or_else(default)
    }
}
