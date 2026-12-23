//! `squire prove`: the contracts of Squire files, and which of them hold
//! whatever the program does ([`lang::prove`]).
//!
//! It prints a line for each contract, record or object whose rules are
//! checked: `proved` if compiled code leaves the check out, `checked` if it
//! is made as the program runs, and `not called` for what a function that
//! nothing calls asks of its caller, as in a library on its own. Code that
//! only tests use is left out, as when the program is built. Only the
//! file's or package's own are listed, not those of the libraries it uses.
//! With `--json`, one JSON object a line for each. A check that is not
//! proved is no error: it exits with 1 only if a file has errors.

use crate::Options;
use crate::test::STACK;
use lang::diag::json_str;
use lang::module::Header;
use lang::package::Source;
use lang::prove::Outcome;
use std::path::Path;
use std::process::ExitCode;

pub fn run(options: Options) -> ExitCode {
    let prove = move || {
        let mut status = ExitCode::SUCCESS;
        for file in &options.files {
            if let Err(e) = prove_file(file, &options) {
                eprintln!("{file}: {e}");
                status = ExitCode::from(1);
            }
        }
        status
    };
    let thread = std::thread::Builder::new().stack_size(STACK).spawn(prove);
    thread.expect("a thread").join().expect("no panic")
}

fn prove_file(file: &str, options: &Options) -> Result<(), String> {
    let source = Source::load(Path::new(file))?;
    let proofs = match source.header()? {
        Header::Program => lang::testing::proofs(&source)?,
        _ => lang::wit::proofs(&source, &options.wit)?,
    };
    let own = proofs.all().iter().filter(|shown| source.is_own(shown.at.line));
    let (mut proved, mut all) = (0, 0);
    for shown in own {
        let (path, line) = source.place_line(shown.at.line);
        let outcome = match shown.outcome {
            Outcome::Proved => "proved",
            Outcome::Checked => "checked",
            Outcome::NotCalled => "not called",
        };
        all += usize::from(shown.outcome != Outcome::NotCalled);
        proved += usize::from(shown.outcome == Outcome::Proved);
        if options.json {
            println!(
                "{{\"file\":{},\"line\":{line},\"contract\":{},\"outcome\":\"{outcome}\"}}",
                json_str(path),
                json_str(&shown.what)
            );
        } else {
            println!("{outcome:<10} {path}:{line}: {}", shown.what);
        }
    }
    if !options.json {
        println!("{file}: {proved} of {all} proved");
    }
    if let Some((at, what)) = proofs.never().first() {
        let (path, line) = source.place_line(at.line);
        return Err(format!("{path}:{line}: {what}"));
    }
    Ok(())
}
