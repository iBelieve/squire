//! Looks for inputs that Squire's code does not take well:
//!
//! ```text
//! squire-fuzz [TARGET...] [--seconds N] [--seed N]   look, 60 seconds each
//! squire-fuzz TARGET --input FILE                    try one input
//! ```
//!
//! It ends with an error if it finds one, which it writes to `target/fuzz/`. Once
//! that is fixed, the file belongs in `crates/fuzz/corpus/TARGET/`.

use squire_fuzz::{Found, Fuzzer, TARGETS, Target, inputs, smallest};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long to make an input smaller that has a fault.
const SHRINKING: Duration = Duration::from_secs(60);

struct Options {
    targets: Vec<&'static Target>,
    seconds: u64,
    seed: u64,
    input: Option<PathBuf>,
}

fn options() -> Result<Options, String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let mut options = Options {
        targets: Vec::new(),
        seconds: 60,
        seed: now.map_or(0, |time| time.as_secs()),
        input: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--seconds" => options.seconds = number(&value()?)?,
            "--seed" => options.seed = number(&value()?)?,
            "--input" => options.input = Some(value()?.into()),
            name => options.targets.push(Target::find(name).ok_or_else(|| {
                let names: Vec<&str> = TARGETS.iter().map(|target| target.name).collect();
                format!("no target {name}: there are {}", names.join(", "))
            })?),
        }
    }
    if options.targets.is_empty() {
        options.targets.extend(&TARGETS);
    }
    Ok(options)
}

fn number(text: &str) -> Result<u64, String> {
    text.parse().map_err(|_| format!("{text} is not a number"))
}

/// Try the input in `path`.
fn try_one(target: &Target, path: &Path) -> Result<(), String> {
    let input = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let run = target.program()?.run(&input);
    println!("{}: {} steps for {} bytes", target.name, run.steps, input.len());
    run.fault.map_or(Ok(()), |fault| Err(fault.to_string()))
}

/// Look for faults of `target`.
fn look(target: &Target, options: &Options) -> Result<(), String> {
    let program = target.program()?;
    let mut fuzzer = Fuzzer::new(target, &program, options.seed);
    let start = Instant::now();
    let time = Duration::from_secs(options.seconds);
    let mut found = inputs(target)
        .into_iter()
        .try_for_each(|(_, input)| fuzzer.try_input(input));
    while found.is_ok() && start.elapsed() < time {
        found = fuzzer.step();
    }
    println!(
        "{}: {} inputs in {} s (seed {}), {} of them new, {} places, at most {} steps a byte",
        target.name,
        fuzzer.runs,
        start.elapsed().as_secs(),
        options.seed,
        fuzzer.inputs.len(),
        fuzzer.places(),
        fuzzer.costliest,
    );
    let Err(found) = found else { return Ok(()) };
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fuzz");
    let path = folder.join(format!("{}-{}", target.name, options.seed));
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let keep = |found: &Found| std::fs::write(&path, &found.input).map_err(|e| e.to_string());
    // First as it is, in case that something ends this before it is smaller.
    keep(&found)?;
    println!(
        "{}: {}, with the input in {}",
        target.name,
        found.fault,
        path.display()
    );
    let found = smallest(&program, found, SHRINKING);
    keep(&found)?;
    Err(format!("the input has {} bytes now", found.input.len()))
}

fn main() -> ExitCode {
    let options = match options() {
        Ok(options) => options,
        Err(why) => {
            eprintln!("{why}");
            return ExitCode::FAILURE;
        }
    };
    let mut code = ExitCode::SUCCESS;
    for target in &options.targets {
        let result = match &options.input {
            Some(path) => try_one(target, path),
            None => look(target, &options),
        };
        if let Err(why) = result {
            println!("{}: {why}", target.name);
            code = ExitCode::FAILURE;
        }
    }
    code
}
