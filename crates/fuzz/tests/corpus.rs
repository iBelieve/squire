//! Each target takes every input of its corpus, and a few hundred made-up ones: the
//! same each time, so that nobody's change fails for what another left. New ones are
//! for the nightly run (.github/workflows/fuzz.yml).

use squire_fuzz::{Fuzzer, Target, inputs};

const INPUTS: usize = 300;

fn check(name: &str) {
    let target = Target::find(name).expect("a target");
    let program = target.program().unwrap();
    let mut fuzzer = Fuzzer::new(target, &program, 1);
    let corpus = inputs(target);
    assert!(!corpus.is_empty(), "{name} has inputs to begin with");
    for (path, input) in corpus {
        if let Err(found) = fuzzer.try_input(input) {
            panic!("{}: {}", path.display(), found.fault);
        }
    }
    for _ in 0..INPUTS {
        if let Err(found) = fuzzer.step() {
            panic!("{name}: {}, with {:?}", found.fault, found.input);
        }
    }
}

macro_rules! targets {
    ($($name:ident)*) => {
        $(#[test] fn $name() { check(stringify!($name)); })*

        #[test]
        fn every_target_has_a_test() {
            let tested = [$(stringify!($name)),*];
            assert_eq!(tested.as_slice(), squire_fuzz::TARGETS.map(|target| target.name));
        }
    };
}

targets! { dns http time x509 tls ssh netstack }
