//! `Settings.from_sqd(text)`: a data file ([`crate::data`]) as a record, in
//! a program.
//!
//! Every record that is data has the function: one whose fields are numbers,
//! strings, characters, Bools, Options, lists, enums and other such records,
//! or any of these with its line, `Located<Str>`. It gives a `Result<Settings, Str>`, whose error says what is wrong with
//! the file, and on which line.
//!
//! Nothing is there for it at run time but Squire code. For each record a
//! program calls `from_sqd` on, `lang/parser/data_files.sq` adds that function to
//! the program, and one that reads each type it holds, all in terms of `sqd.sq`,
//! which it adds too. A program that has no such call gets none of it.

/// What the functions made for it call.
pub const READER: &str = include_str!("sqd.sq");

/// The first line of the code added, past all those of the program.
pub const LINE: u32 = 1 << 29;

#[cfg(test)]
mod tests {
    use crate::data::{Schema, Value};
    use crate::package::Source;
    use crate::testing::Suite;

    const TYPES: &str = "
        enum Level { Low, High }
        enum From { Kernel, Device(Str), Area { width: U8, at: List<Int> }, Size(Size), Maybe(Option<Int>) }
        record Size { width: U8, height: U8 = 2 }
        record Skip { deep: Bool = false, name: Str }
        record Rule { pattern: Str }
        record Tree { name: Str, tree: List<Tree> = [] }
        record Settings {
            folder: Str = \"/\"
            level: Level = .Low
            from: From = .Device(\"a\")
            area: From = .Area { width: 1, at: [2] }
            size: Size = Size { width: 1 }
            ratio: Float = -0.5
            letter: Char = 'x'
            byte: U8 = ','
            whole: Int = 0
            small: S8 = 0
            big: U64 = 0
            note: Option<Str> = Some(\"none\")
            ports: List<List<Int>> = [[1]]
            skip: List<Skip> = []
            host: List<Str> = []
            rule: List<Rule> = []
            tree: List<Tree> = []
            schema: List<Str> = []
        }";

    /// What a test that prints `Settings.from_sqd(text)` prints for each of
    /// `texts`.
    fn in_squire(texts: &[&str]) -> Vec<String> {
        let quoted: Vec<String> = texts
            .iter()
            .map(|text| format!("{text:?}").replace('{', "{{").replace('}', "}}"))
            .collect();
        let source = format!(
            "{TYPES}
            test \"read\" {{
                for text in [{}] {{
                    match Settings.from_sqd(text) {{
                        Ok(settings) => print(\"{{settings}}\"),
                        Err(why) => print(why),
                    }}
                }}
            }}",
            quoted.join(", ")
        );
        let suite = Suite::of_program(&Source::from(source)).unwrap();
        let ran = suite.interpret(0);
        assert_eq!(ran.failure, None);
        ran.printed
    }

    fn shown(value: &Value, ty: &str) -> String {
        match value {
            Value::Bool(b) => b.to_string(),
            Value::Int(n) => n.to_string(),
            Value::Float(x) => format!("{x:?}"),
            Value::Char(c) => format!("{c:?}"),
            Value::Str(text) => format!("{text:?}"),
            Value::Case(name, None) => name.to_string(),
            Value::Case(name, Some(held)) => match &held.node {
                fields @ Value::Record(_) if &**name == "Area" => shown(fields, name),
                held => format!("{name}({})", shown(held, "Size")),
            },
            Value::Option(None) => "None".into(),
            Value::Option(Some(held)) => format!("Some({})", shown(held, "")),
            Value::List(items) => {
                let items: Vec<String> = items.iter().map(|i| shown(i, ty)).collect();
                format!("[{}]", items.join(", "))
            }
            Value::Record(fields) => {
                let fields: Vec<String> = fields
                    .iter()
                    .map(|(field, value)| {
                        let ty = field[..1].to_uppercase() + &field[1..];
                        format!("{field}: {}", shown(value, &ty))
                    })
                    .collect();
                format!("{ty} {{ {} }}", fields.join(", "))
            }
        }
    }

    /// A program reads a file as the tools do, and refuses it for a reason
    /// they give too.
    #[test]
    fn programs_read_what_the_tools_do() {
        let files = [
            "ratio: 100000000000000000000.0",
            "ports: []",
            "from: .Area { width: 2, at: [] }",
            "ports: []\nports [3]",
            "",
            "// Only a comment.",
            "folder: \"/a {{b}} \\n\\\"\\u{e9}\\\\\" // c\nlevel: .High\n\nsize: {\n  width: 3, height: 4\n}\n",
            "ratio: 1.5\nletter: '\\''\nbyte: 'a'",
            "ratio: -1_0.2_5\nletter: 'é'\nbyte: 0xff\nwhole: -0b1_01\nsmall: -128\nbig: 18446744073709551615",
            "whole: -9223372036854775808",
            "whole: 9223372036854775807\nsmall: 127\nbig: 0o17",
            "note: None\nskip \"*.tmp\"\nhost example\nskip \"*.o\" { deep: true }\nhost \"b.c\"\nrule { pattern: \"x\" }",
            "ports [\n  1,\n  -2,\n]\nports []\nnote: \"hi\"",
            "from: .Kernel, area: .Device(\"x\")",
            "from: .Area {\n width: 2\n at 1\n at 2\n}\narea: .Size({ width: 1 })",
            "from: .Maybe(None)\narea: .Maybe( 3 )",
            "tree a { tree b { tree c, tree d }, tree e }",
            "folder: r\"\\d{4}\\\" // c\nnote: r#\"say \"é\"\"#\nskip r\"*.tmp\" { deep: true }",
            "folder: r##\"\"#\"##\nskip r\nskip r { deep: true }",
            "skip use\nskip match { deep: true, }",
            "schema acme:backup/Settings",
            "schema acme:backup/Settings // the \"x\"",
            "schema \"x:y\"\nschema r\"x:y\"",
            "schema r#\"x://y\"#",
            // What is wrong.
            "level: Medium",
            "level: .Medium",
            "level: .High(1)",
            "from: .Device",
            "from: .Kernel { }",
            "from: .Device(1)",
            "from: .Area { width: 1 }",
            "from: .Area { width: 1, at 1, far: 2 }",
            "from: .Size { width: 1 }",
            "from: .Device(\"a\"",
            "size: { width: 256 }",
            "small: -129",
            "whole: 9223372036854775808",
            "big: -1",
            "byte: 'é'",
            "size: { width: 1, depth: 1 }",
            "size: 1",
            "skip",
            "skip { deep: true }",
            "skip a { deep: 1 }",
            "skip a { name: \"b\" }",
            "host: \"x\"",
            "folder \"/a\"",
            "ratio: 1",
            "folder: \"\"\nfolder: \"\"",
            "host a { b: 1 }",
            "host",
            "note: hi",
            "color: 1",
            "rule \"x\"",
            "ports 1",
            "ports [1, \"a\"]",
            "folder: \"a{1 + 1}\"",
            "folder: \"a",
            "folder: \"\\q\"",
            "folder: r\"a\nnote: \"b\"",
            "folder: r#\"a\"",
            "folder: r#a",
            "r\"a\"",
            "folder: r \"a\"",
            "folder: f()",
            "folder:\n",
            "folder: -\"a\"",
            "size: { width: 1",
            "ports [1 2]",
            "1: 2",
            "letter: ''",
            "whole: 1.",
            "whole: 0x",
            "whole: 99999999999999999999",
        ];
        let block = crate::parser::parse(TYPES).unwrap();
        let schema = Schema::new("acme:backup/Settings", "Settings", &block).unwrap();
        let printed = in_squire(&files);
        assert_eq!(printed.len(), files.len());
        for (file, printed) in files.iter().zip(printed) {
            match crate::data::read(file, &schema) {
                Ok(value) => assert_eq!(printed, shown(&value, "Settings"), "{file}"),
                Err(errors) => {
                    let place = printed.split(": ").next().unwrap();
                    let mut lines = errors.iter().map(|e| format!("line {}", e.line));
                    assert!(
                        lines.any(|line| line == place),
                        "{file}: {printed}, not {errors:?}"
                    );
                    // Those about the file's own words, not its values, are
                    // told in fewer words.
                    let same = errors
                        .iter()
                        .any(|e| printed == format!("line {}: {}", e.line, e.message));
                    let syntax = errors[0].kind == crate::diag::Kind::Syntax;
                    let rule = printed.contains("can follow `rule`");
                    assert!(same || syntax || rule, "{file}: {printed}, not {errors:?}");
                }
            }
        }
    }

    /// What a test prints that runs `body` with the data files `texts` as
    /// `text`, each in turn.
    fn run_on(texts: &[&str], body: &str) -> Vec<String> {
        let quoted: Vec<String> = texts
            .iter()
            .map(|text| format!("{text:?}").replace('{', "{{").replace('}', "}}"))
            .collect();
        let source = format!(
            "{TYPES}\ntest \"run\" {{ for text in [{}] {{ {body} }} }}",
            quoted.join(", ")
        );
        let run = move || {
            let suite = Suite::of_program(&Source::from(source)).unwrap();
            let ran = suite.interpret(0);
            assert_eq!(ran.failure, None);
            ran.printed
        };
        let thread = std::thread::Builder::new().stack_size(256 << 20);
        thread.spawn(run).unwrap().join().unwrap()
    }

    /// What `to_sqd` writes, `from_sqd` reads as the same record.
    #[test]
    fn what_to_sqd_writes_reads_back() {
        let files = [
            "",
            "folder: \"/a {{b}} \\n\\t\\r\\0\\\"\\u{e9}\\u{1}\\\\\"\nlevel: .High\nsize: { width: 3, height: 4 }",
            "ratio: 1.5\nletter: '\\''\nbyte: 'a'",
            "ratio: 3.0\nletter: '\\n'\nwhole: -9223372036854775808\nsmall: -128\nbig: 18446744073709551615",
            "note: None\nskip \"*.tmp\"\nhost example\nskip \"*.o\" { deep: true }\nrule { pattern: \"x\" }",
            "ports [1, -2]\nports []\nnote: \"hi\"",
            "from: .Kernel, area: .Device(\"x\")",
            "from: .Area {\n width: 2\n at 1\n at 2\n}\narea: .Size({ width: 1 })",
            "from: .Maybe(None)\narea: .Maybe(3)",
            "tree a { tree b { tree c, tree d }, tree e }",
            "ports: []\nfrom: .Area { width: 2, at: [] }",
            "ratio: 100000000000000000000.0",
            "ratio: 0.0000001",
            "ratio: -0.00000012345",
            "ratio: 1234567.5",
        ];
        let body = "let Ok(read) = Settings.from_sqd(text) else { print(Settings.from_sqd(text)); continue }; let written = to_sqd(read); print(Settings.from_sqd(written) == Ok(read)); print(written.replace(from: \"\\n\", to: \" / \"))";
        let printed = run_on(&files, body);
        assert_eq!(printed.len(), 2 * files.len(), "{printed:#?}");
        for (file, both) in files.iter().zip(printed.chunks(2)) {
            assert_eq!(both[0], "true", "{file}: {}", both[1]);
        }
        assert!(
            printed[3].starts_with("folder: \"/a {{b}} \\n\\t\\r\\0\\\"é\\u{1}\\\\\" / level: .High / "),
            "{}",
            printed[3]
        );
        assert!(printed[7].contains(" / ratio: 3.0 / "), "{}", printed[7]);
        assert!(printed[21].contains(" / ports: [] / "), "{}", printed[21]);
        assert!(
            printed[21].contains("from: .Area { width: 2, at: [] }"),
            "{}",
            printed[21]
        );
        assert!(
            printed[23].contains("ratio: 100000000000000000000.0"),
            "{}",
            printed[23]
        );
        assert!(printed[25].contains("ratio: 0.0000001 /"), "{}", printed[25]);
        assert!(printed[27].contains("ratio: -0.00000012345 /"), "{}", printed[27]);
        assert!(
            printed[9].contains(" / note: None / ")
                && printed[9].contains(" / skip { deep: true, name: \"*.o\" }"),
            "{}",
            printed[9]
        );
    }

    #[test]
    fn a_field_can_be_called_schema() {
        for file in ["schema \"x:y\"", "schema r\"x:y\"", "schema r#\"x:y\"#"] {
            let printed = in_squire(&[file]).remove(0);
            assert!(printed.ends_with("schema: [\"x:y\"] }"), "{file}: {printed}");
        }
    }

    #[test]
    fn a_file_that_nests_too_deeply_is_refused() {
        let deep = ["ports ".to_string() + &"[".repeat(500), "tree a {".repeat(500)];
        for printed in in_squire(&[&deep[0], &deep[1]]) {
            assert_eq!(printed, "line 1: this is nested too deeply");
        }
    }

    #[test]
    fn only_records_of_data_have_it() {
        let error = |code: &str| match Suite::of_program(&Source::from(code)) {
            Ok(_) => panic!("{code} is fine"),
            Err(e) => e,
        };
        for (types, why) in [
            ("enum T { A }", "a data file holds a record, which T is not"),
            ("record T { a: fn() -> Int }", "a function is not data"),
            ("record T { a: (Int, Int) }", "a tuple is not data"),
            ("record T { a: Map<Str, Int> }", "a Map is not data"),
            ("record T { a: U }\nclass U { b: Int }", "a U is not data"),
            ("record T { a: Located<fn() -> Int> }", "a function is not data"),
            (
                "record U<A> { a: A }\nrecord T { a: U<Int> }",
                "U has type parameters",
            ),
        ] {
            let found = error(&format!("{types}\nfn f(s: Str) {{ let _ = T.from_sqd(s) }}"));
            assert!(found.contains(why), "{types}: {found}");
        }
        // One of its own is what is called.
        let own = "record T { a: Int }\nfn T.from_sqd(_text: Str) -> Int { 1 }\ntest \"t\" { assert_eq(T.from_sqd(\"\"), 1) }";
        let suite = Suite::of_program(&Source::from(own)).unwrap();
        assert_eq!(suite.interpret(0).failure, None);
    }

    /// Runs the tests of `code`, interpreted.
    fn passes(code: &str) {
        let suite = Suite::of_program(&Source::from(code)).unwrap_or_else(|e| panic!("{code}: {e}"));
        assert_eq!(suite.interpret(0).failure, None, "{code}");
        // What is added is not the program's to test.
        let scored = suite.risks();
        assert!(scored.iter().all(|risk| risk.at.line < super::LINE), "{code}");
    }

    #[test]
    fn a_type_can_have_little_in_it() {
        passes(
            "enum One { Only }
            enum Held { Only(Int) }
            enum Named { Only { n: Int } }
            record Empty {}
            record T { one: One, held: Held, named: Named, empty: Empty }
            test \"t\" {
                let read = T.from_sqd(\"one: .Only\\nheld: .Only(2)\\nnamed: .Only {{ n: 3 }}\\nempty: {{}}\")?
                assert_eq(read, T { one: .Only, held: .Only(2), named: .Only { n: 3 }, empty: Empty {} })
                assert(Empty.from_sqd(\"\") is Ok(_), \"it is empty\")
            }",
        );
    }

    /// The same as the tools say (`a_file_s_values_keep_their_types_rules`).
    #[test]
    fn what_breaks_a_where_is_an_error() {
        passes(
            r#"type Port = U16 where self != 0
            type Host = Str where self.contains(".")
            type Double = Int where self * 2 > self
            record Span { lo: Int, hi: Int = 9 } where lo + 1 <= hi
            enum On { All, One(Port), Some_ { spans: List<Span>, at: Port } }
            record T {
                port: Port = 80, host: List<Host> = [], double: Option<Double> = None
                span: List<Span> = [], on: On = .All, where_: Option<Located<Span>> = None
            } where span.len() < 3
            test "read" {
                let whole = "port: 1\nhost \"a.b\"\nhost \"c.d\"\ndouble: 3\nspan {{ lo: 1 }}\non: .Some_ {{ spans {{ lo: 2, hi: 3 }}, at: 4 }}\nwhere_: {{ lo: 0 }}"
                let read = T.from_sqd(whole)?
                assert_eq(read, T {
                    port: 1, host: ["a.b", "c.d"], double: Some(Double(3)), span: [Span { lo: 1 }]
                    on: .Some_ { spans: [Span { lo: 2, hi: 3 }], at: 4 }
                    where_: Some(Located { line: 7, value: Span { lo: 0 } })
                })
                assert_eq(T.from_sqd(to_sqd(read)).map(fn(again) { again.span }), Ok(read.span))
                for (text, why) in [
                    ("\nport: 0", "line 2: this is not so: Port needs self != 0"),
                    ("port: 65536", "line 1: 65536 does not fit in a U16"),
                    ("host \"a.b\"\nhost c", "line 2: this is not so: Host needs self.contains(\".\")"),
                    ("double: -1", "line 1: this is not so: Double needs self * 2 > self"),
                    ("double: 9223372036854775807", "line 1: this is not so: Double needs self * 2 > self"),
                    ("span {{ lo: 1 }}\nspan {{\nlo: 9 }}", "line 2: this is not so: Span needs lo + 1 <= hi"),
                    ("span {{ lo: 9223372036854775807 }}", "line 1: this is not so: Span needs lo + 1 <= hi"),
                    ("on: .One(0)", "line 1: this is not so: Port needs self != 0"),
                    ("on: .Some_ {{ spans {{ lo: 3, hi: 3 }}, at: 4 }}", "line 1: this is not so: Span needs lo + 1 <= hi"),
                    ("port: 1\nwhere_: {{ lo: 10 }}", "line 2: this is not so: Span needs lo + 1 <= hi"),
                    ("span {{ lo: 1 }}\nspan {{ lo: 1 }}\nspan {{ lo: 1 }}", "line 1: this is not so: T needs span.len() < 3"),
                ] {
                    assert_eq(T.from_sqd(text).map(fn(_) { 0 }), Err(why))
                }
            }"#,
        );
    }

    #[test]
    fn a_value_can_come_with_its_line() {
        let types = "record Host { name: Str, port: Option<Located<Int>> = None }
            record T {
                host: List<Located<Host>>
                tag: List<Located<Str>>
                sizes: Located<List<Int>>
                level: Located<Int> = Located { line: 0, value: 4 }
            }";
        let file = "tag a\nhost b {\n  port: 3\n}\n\ntag \"c\"\nhost d\nsizes: [\n1]";
        let quoted = format!("{file:?}").replace('{', "{{").replace('}', "}}");
        passes(&format!(
            "{types}
            test \"t\" {{
                let read = T.from_sqd({quoted})?
                assert_eq(read.host, [
                    Located {{ line: 2, value: Host {{ name: \"b\", port: Some(Located {{ line: 3, value: 3 }}) }} }},
                    Located {{ line: 7, value: Host {{ name: \"d\" }} }},
                ])
                assert_eq(read.tag, [Located {{ line: 1, value: \"a\" }}, Located {{ line: 6, value: \"c\" }}])
                assert_eq(read.sizes, Located {{ line: 8, value: [1] }})
                assert_eq(read.level, Located {{ line: 0, value: 4 }})
                assert_eq(T.from_sqd(\"tag 1\").map(fn(_) {{ 0 }}), Err(\"line 1: this T needs the field host\"))
            }}"
        ));
        // The tools read the same, without a record for the line.
        let block = crate::parser::parse(types).unwrap();
        let schema = Schema::new("", "T", &block).unwrap();
        let read = crate::data::read(file, &schema).unwrap();
        assert_eq!(
            shown(&read.node, "T"),
            "T { host: [Host { name: \"b\", port: Some(3) }, Host { name: \"d\", port: None }], \
             tag: [\"a\", \"c\"], sizes: [1], level: 4 }"
        );
        let errors = crate::data::read("host a { port: \"x\" }\nsizes: []", &schema).unwrap_err();
        assert_eq!(errors[0].message, "port should be an Int, like 12, not a string");
    }

    #[test]
    fn a_program_can_have_names_that_the_reader_has() {
        passes(
            "record SqdValue { a: Int }
            enum SqdNode { Bool, Name }
            const MAX = 1
            fn read_sqd(x: Int) -> Int { x }
            fn sqd_int(x: Int) -> Int { x + MAX }
            test \"t\" {
                assert_eq(SqdValue.from_sqd(\"a: 2\"), Ok(SqdValue { a: read_sqd(sqd_int(1)) }))
                assert_eq(SqdNode.Bool == .Name, false)
            }",
        );
    }

    #[test]
    fn a_global_can_be_read_from_a_file() {
        passes(
            "record T { a: List<Int> = [] }
            let CONFIG = T.from_sqd(\"a 1\\na 2\")
            test \"t\" { assert_eq(CONFIG, Ok(T { a: [1, 2] })) }",
        );
    }
}
