//! The first program Squire runs: a WebAssembly component in the
//! `squire:console/app` world (`wit/console.wit`).
//!
//! It greets whoever its arguments name, through the console's `print`
//! import. Its arguments come from the kernel command line, after `--`.
//!
//! Cargo builds it as a core module for `wasm32-unknown-unknown`, with the
//! world's type information embedded by `wit-bindgen`. `tools/mkimage` turns
//! that into a component (no code generation, just packaging), and the kernel
//! compiles the component on the device.

// `run` is async in WIT; hello never waits, so it implements it as a plain
// function.
wit_bindgen::generate!({ path: "../../wit/console.wit", world: "app", sync: ["export:run"] });

use squire::console::console::print;

struct Hello;

impl Guest for Hello {
    fn run(args: Vec<String>) -> Result<(), String> {
        print("hello from a WebAssembly component!");
        print(&format!("hello, {}!", greetee(&args)));
        print(&format!("fib(90) = {}", fib(90)));
        Ok(())
    }
}

export!(Hello);

/// Who to greet: the arguments after the program's name, or the world.
fn greetee(args: &[String]) -> String {
    match args.get(1..) {
        Some(rest) if !rest.is_empty() => rest.join(" "),
        _ => "world".into(),
    }
}

fn fib(n: u32) -> u64 {
    let (mut a, mut b) = (0u64, 1u64);
    for _ in 0..n {
        (a, b) = (b, a + b);
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fib() {
        assert_eq!(super::fib(0), 0);
        assert_eq!(super::fib(10), 55);
        assert_eq!(super::fib(90), 2_880_067_194_370_816_120);
    }

    #[test]
    fn greets_the_arguments_after_the_name() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(greetee(&args(&[])), "world");
        assert_eq!(greetee(&args(&["hello"])), "world");
        assert_eq!(greetee(&args(&["hello", "Squire"])), "Squire");
        assert_eq!(greetee(&args(&["hello", "dear", "Squire"])), "dear Squire");
    }
}
