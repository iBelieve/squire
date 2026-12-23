//! `seed PARSER WIT OUT`: compile the package in the folder PARSER, for
//! `tools/seed.sh`, which puts this file in an earlier compiler's tree to run
//! it there.

use lang::package::Source;
use std::path::Path;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [parser, wit, out] = args.as_slice() else {
        return Err("usage: seed PARSER WIT OUT".into());
    };
    let source = Source::load(Path::new(parser))?;
    std::fs::write(out, lang::wit::component(&source, Path::new(wit))?)?;
    Ok(())
}
