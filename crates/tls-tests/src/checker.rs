//! The program that checks certificates (`program/main.sq`).

use crate::{compiled, host};
use std::sync::OnceLock;
use wasmtime::component::{Accessor, Component, HasSelf, Linker};
use wasmtime::{Engine, Store};

mod bindings {
    wasmtime::component::bindgen!({
        inline: "
            package squire:tls-tests;
            world checker {
                import squire:console/console@0.1.0;
                import squire:certificates/signatures@0.1.0;
                import squire:certificates/roots@0.1.0;
                export run: async func(args: list<string>) -> result<_, string>;
            }
        ",
        path: ["../../wit/console.wit", "../../wit/gen/squire-certificates.wit"],
        world: "squire:tls-tests/checker",
        exports: { default: async },
    });
}

#[derive(Default)]
struct Host {
    lines: Vec<String>,
}

host!(Host, bindings);

/// The program, running.
pub struct Checker {
    store: Store<Host>,
    program: bindings::Checker,
}

impl Checker {
    pub fn start() -> Checker {
        static PROGRAM: OnceLock<(Engine, Component)> = OnceLock::new();
        let (engine, component) = PROGRAM.get_or_init(|| compiled("crates/tls-tests/program"));
        let mut linker = Linker::new(engine);
        bindings::Checker::add_to_linker::<_, HasSelf<Host>>(&mut linker, |host| host).unwrap();
        let mut store = Store::new(engine, Host::default());
        // Nothing moves the engine's epoch on.
        store.set_epoch_deadline(1);
        let start = bindings::Checker::instantiate_async(&mut store, component, &linker);
        let program = futures::executor::block_on(start).unwrap();
        Checker { store, program }
    }

    /// What comes of the certificates `sent` by `host` at `now`, if `roots` are
    /// trusted: `good`, or why not. All are in DER.
    pub fn check(&mut self, host: &str, now: i64, roots: &[Vec<u8>], sent: &[Vec<u8>]) -> String {
        let hex = |der: &Vec<u8>| der.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        let mut args = vec![
            "program".to_string(),
            host.to_string(),
            now.to_string(),
            roots.len().to_string(),
        ];
        args.extend(roots.iter().chain(sent).map(hex));
        let program = &self.program;
        let run = async |store: &Accessor<Host>| program.call_run(store, args).await;
        let run = futures::executor::block_on(self.store.run_concurrent(run));
        if let Err(why) = run.unwrap().expect("the program trapped") {
            return why;
        }
        self.store.data_mut().lines.pop().expect("an answer")
    }
}
