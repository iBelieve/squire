//! `squire prove`: the contracts of Squire files, and which of them hold
//! whatever the program does (`lang/parser/prove.sq`).
//!
//! It prints a line for each contract, record or object whose rules are
//! checked: `proved` if compiled code leaves the check out, `checked` if it
//! is made as the program runs, `in part` if it is made for some of the calls
//! only, and `not called` for what a function that
//! nothing calls asks of its caller, as in a library on its own. Code that
//! only tests use is left out, as when the program is built. Only the
//! file's or package's own are listed, not those of the libraries it uses.
//! Then, for each kind of check that the language makes, that an index is in
//! its list and that a number fits, how many are proved, and a line for each
//! that is not.
//! With `--json`, one JSON object a line for each. A check that is not
//! proved is no error: it exits with 1 only if a file has errors.

use crate::Options;
use crate::test::STACK;
use lang::diag::json_str;
use lang::front::wire::{BuiltIn, Outcome, OutcomeInPart, Pos};
use lang::module::Header;
use lang::package::Source;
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
    let show = |at: Pos, what: &str, outcome: &str| {
        let (path, line) = source.place_line(at.line);
        match options.json {
            true => println!(
                "{{\"file\":{},\"line\":{line},\"check\":{},\"outcome\":\"{outcome}\"}}",
                json_str(path),
                json_str(what)
            ),
            false => println!("{outcome:<10} {path}:{line}: {what}"),
        }
    };
    let (mut proved, mut all) = (0, 0);
    for shown in proofs
        .contracts
        .iter()
        .filter(|shown| source.is_own(shown.at.line))
    {
        let mut what = shown.what.clone();
        let outcome = match shown.outcome {
            Outcome::Proved => "proved",
            Outcome::Checked => "checked",
            Outcome::InPart(OutcomeInPart { right, all }) => {
                what = format!("{what} ({right} of {all} calls)");
                "in part"
            }
            Outcome::NotCalled => "not called",
        };
        all += usize::from(!matches!(shown.outcome, Outcome::NotCalled));
        proved += usize::from(matches!(shown.outcome, Outcome::Proved));
        show(shown.at, &what, outcome);
    }
    let mut counts = vec![format!("{proved} of {all} contracts")];
    for (index, what, kind) in [
        (true, "the index is in the list", "indexes"),
        (false, "the number fits", "numbers"),
    ] {
        let of = proofs.built_in.iter();
        let own = of.filter(|one| one.is_index == index && source.is_own(one.at.line));
        let (right, wrong): (Vec<&BuiltIn>, Vec<_>) = own.partition(|one| one.is_proved);
        for one in &wrong {
            show(one.at, what, "checked");
        }
        counts.push(format!("{} of {} {kind}", right.len(), right.len() + wrong.len()));
    }
    if !options.json {
        println!("{file}: {} proved", counts.join(", "));
    }
    if let Some(mistake) = proofs.never.first() {
        let (path, line) = source.place_line(mistake.at.line);
        return Err(format!("{path}:{line}: {}", mistake.what));
    }
    Ok(())
}
