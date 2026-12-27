//! Runs lib/crypto on the host, compiled as for the device ([`Program`]).

use squire_engine::Tier;
use std::path::Path;
use std::sync::OnceLock;
use wasmtime::component::{Accessor, Component, HasSelf, Linker};
use wasmtime::{Engine, Store};

mod bindings {
    wasmtime::component::bindgen!({
        path: "../../wit/console.wit",
        world: "squire:console/app",
        exports: { default: async },
    });
}

#[derive(Default)]
struct Host {
    lines: Vec<String>,
}

impl bindings::squire::console::console::Host for Host {
    fn print(&mut self, line: String) {
        self.lines.push(line);
    }
}

/// The program in `program/`, running.
pub struct Program {
    store: Store<Host>,
    app: bindings::App,
}

impl Program {
    pub fn start() -> Program {
        static PROGRAM: OnceLock<(Engine, Component)> = OnceLock::new();
        let (engine, component) = PROGRAM.get_or_init(|| {
            let here = Path::new(env!("CARGO_MANIFEST_DIR"));
            let source = lang::package::Source::load(&here.join("program")).unwrap();
            let wasm = lang::wit::component(source, &here.join("../../wit")).unwrap();
            let engine = Engine::new(&Tier::Optimized.config(None).unwrap()).unwrap();
            let component = Component::new(&engine, wasm).unwrap();
            (engine, component)
        });
        let mut linker = Linker::new(engine);
        bindings::App::add_to_linker::<_, HasSelf<Host>>(&mut linker, |host| host).unwrap();
        let mut store = Store::new(engine, Host::default());
        // Nothing moves the engine's epoch on.
        store.set_epoch_deadline(1);
        let start = bindings::App::instantiate_async(&mut store, component, &linker);
        let app = futures::executor::block_on(start).unwrap();
        Program { store, app }
    }

    /// The lines it prints for `args`.
    pub fn run(&mut self, args: &[&str]) -> Vec<String> {
        let args = ["program"].iter().chain(args).map(|arg| arg.to_string());
        let args: Vec<String> = args.collect();
        let app = &self.app;
        let run = async |store: &Accessor<Host>| app.call_run(store, args).await;
        let run = futures::executor::block_on(self.store.run_concurrent(run));
        run.unwrap().expect("the program trapped").unwrap();
        std::mem::take(&mut self.store.data_mut().lines)
    }
}
