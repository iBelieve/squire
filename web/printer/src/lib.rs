//! The web REPL's printer: the core module inside a compiled Squire
//! program's component, as WebAssembly text (`wasmprinter`). Built like
//! the language component (`tools/build-web.sh`) and run in the browser.

wit_bindgen::generate!({
    path: "printer.wit",
    world: "web-printer",
});

use exports::squire::web::printer::Guest;
use wasmparser::{Parser, Payload};

struct Printer;

impl Guest for Printer {
    fn print(component: Vec<u8>) -> Result<String, String> {
        print(&component)
    }
}

export!(Printer);

/// The text of the first core module in `component`.
pub fn print(component: &[u8]) -> Result<String, String> {
    let module = core_module(component)?;
    let mut text = String::new();
    wasmprinter::Config::new()
        .print_offsets(false)
        .print(module, &mut wasmprinter::PrintFmtWrite(&mut text))
        .map_err(|e| format!("printing the module: {e:#}"))?;
    Ok(text)
}

/// The first core module in `component`, or `component` itself if it is a
/// core module.
fn core_module(component: &[u8]) -> Result<&[u8], String> {
    for payload in Parser::new(0).parse_all(component) {
        match payload.map_err(|e| format!("reading the component: {e}"))? {
            Payload::Version {
                encoding: wasmparser::Encoding::Module,
                ..
            } => return Ok(component),
            Payload::ModuleSection { unchecked_range, .. } => {
                return Ok(&component[unchecked_range.start as usize..unchecked_range.end as usize]);
            }
            _ => {}
        }
    }
    Err("the component holds no core module".into())
}

#[cfg(test)]
mod tests {
    use super::print;

    #[test]
    fn prints_the_module_inside_a_component_with_its_names() {
        let component = wat::parse_str(
            r#"(component
                (core module $m
                    (func $double (export "double") (param $x i64) (result i64)
                        local.get $x
                        i64.const 2
                        i64.mul)))"#,
        )
        .unwrap();
        let text = print(&component).unwrap();
        assert!(text.starts_with("(module"), "{text}");
        assert!(
            text.contains("(func $double (;0;) (type 0) (param $x i64) (result i64)"),
            "{text}"
        );
        assert!(text.contains("local.get $x"), "{text}");
    }

    #[test]
    fn prints_a_core_module_as_it_is() {
        let module = wat::parse_str("(module (func $f))").unwrap();
        assert!(print(&module).unwrap().contains("(func $f"));
    }

    #[test]
    fn refuses_what_is_not_webassembly() {
        assert!(print(b"not wasm").is_err());
        let empty = wat::parse_str("(component)").unwrap();
        assert_eq!(print(&empty).unwrap_err(), "the component holds no core module");
    }
}
