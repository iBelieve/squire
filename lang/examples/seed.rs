//! `seed LEXER.SQ WIT OUT`: compile the lexer, for `tools/seed.sh`, which
//! puts this file in an earlier compiler's tree to run it there.

use std::path::Path;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [source, wit, out] = args.as_slice() else {
        return Err("usage: seed LEXER.SQ WIT OUT".into());
    };
    let source = std::fs::read_to_string(source)?;
    std::fs::write(out, lang::wit::component(source.as_str(), Path::new(wit))?)?;
    Ok(())
}
