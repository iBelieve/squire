//! Packages: a Squire program in more than one file.
//!
//! A package is a folder with a manifest, the data file `package.sqd`
//! ([`crate::data`]; its schema is `lang/schemas/package.sq`):
//!
//! ```text
//! // What the package is, and the libraries it uses.
//! package: "squire:fetch@0.1.0"
//!
//! library http { path: "../../lib/http" }
//! rust "paint"
//! ```
//!
//! Its files and folders are its modules, and the tree on disk is the
//! module tree: `commands/ls.sq` is the module `commands/ls`, with no line
//! anywhere that says so. The root is `main.sq`, which is what a file on
//! its own would be (an app, a world's file or, with `provide` blocks, a
//! service), and the whole package builds to one component. A library's
//! root is `lib.sq`; it builds to nothing by itself, but is compiled into
//! each package that uses it.
//!
//! A `rust` line names the folder of a Rust crate that serves an interface
//! the package uses (`use squire:paint/Paint`), with `wit-bindgen`, and
//! imports nothing, but for `squire:shared/memory` if the package lends it
//! buffers. The image build joins the two into one component
//! (`tools/mkimage/src/squire.rs`); nothing in the package's code says so,
//! and without the line, the interface is an import like any other.
//!
//! A module's names are its own. What it marks `pub`, the other files of
//! the package can use, by its path from the package's root:
//!
//! ```text
//! use @/commands/ls/run as ls
//! use @/url/{Url, encode} // the list can go on over more lines
//! use http/get               // of the library http: what its lib.sq has
//! ```
//!
//! The last part is always an item, never a module, so every name in a
//! file is one it defines, one a `use` line of its own names, or built in.
//! An enum brings its cases along. Of a library, only the root file's
//! `pub` items can be used, which can include a module's (`pub use
//! @/url/Url`), so `lib.sq` is all there is to read to know what a library
//! offers. Nothing can use `main.sq`, or a library's root from within it:
//! the root uses the modules. Modules can use each other in any order, in
//! circles too, and in a module, a function can use a `let` further down.
//!
//! A `use` line at the top of a `provide` or `interface` block takes a
//! module's or a library's records and enums into the block's contract
//! ([`crate::export`]). Such a type is the interface's, as if the block
//! defined it: `Syntax.Problem` in the root's code outside it.
//!
//! Only the root has top-level code that runs. A module's `let`s and
//! `var`s are set before the root's code, those of the modules it uses
//! first. A `use` line naming a WIT interface (`use squire:net/Egress`)
//! goes in each file that calls it or names its types
//! (`Egress.Connection`), and the package's component imports them all; a
//! library has none, so using one never gives a program a new way out: it
//! works with what its caller passes it.
//!
//! The tests of `url.sq` can be in `url_test.sq` beside it, and those of the
//! root in `main_test.sq` or `lib_test.sq`. That file goes on from the other:
//! it has every name that one has, private or not, those of its `use` lines
//! too, and no line has to say so. A `setup_test.sq` with no `setup.sq` holds
//! what the tests of several files share. Only another such file can use what
//! is in one, and nothing in them is a part of what the package builds to: they
//! are read to run or to check the tests. So the functions that tests share go
//! there, and in a package or a component a function elsewhere that only tests
//! call is an error, as one that nothing calls is (`lang/parser/unused.sq`). A
//! file on its own has its tests beside it in the same way. A library's are left
//! out of what uses it.
//!
//! [`Source`] is a file, or a package's files. [`Source::read`] makes one
//! program of them, which `lang/parser/package.sq` does: each file is parsed
//! by itself, each of its names is replaced by the one thing it means
//! (`url/Url`, `squire:http/get`; the root's keep theirs), and all of it
//! becomes one block, which the checker, the interpreter and the compiler
//! take as they take any other. So there is one implementation of modules,
//! and neither engine knows of them.
//! Lines are numbered through all the files, the root's first;
//! [`Source::locate`] and [`Source::place`] say which file's line one is.

use crate::ast::Block;
use crate::check::Checker;
use crate::data::Schema;
use crate::diag::{DATA_FILE, Diagnostic, Kind};
use crate::front::wire::{Api, Fix};
use crate::front::{self, Encoded, Problem, Refusal};
use crate::lexer::Pos;
use crate::module::{Header, Package};
use crate::parser::{Asks, Outline, ProgramKind};
use std::collections::{BTreeMap, HashSet};
use std::ops::RangeInclusive;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

/// The manifest's name, in a package's folder.
pub const MANIFEST: &str = "package.sqd";
/// The root file of a package that builds to a component.
pub const MAIN: &str = "main";
/// The root file of a library.
pub const LIB: &str = "lib";

/// What the name of a file of tests ends with, before `.sq`.
pub const TEST: &str = "_test";

fn is_test(file: &File) -> bool {
    file.package == 0 && file.path.ends_with("_test.sq")
}

/// A name's own part, without the module it is in: `Url` for
/// `squire:http/Url`, as a value of the type shows when it is printed.
pub fn own_name(name: &str) -> &str {
    name.rsplit_once('/').map_or(name, |(_, own)| own)
}

/// The name that a type has in its own interface: `Dimensions` for
/// `Display.Dimensions`.
pub fn short_name(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(_, short)| short)
}

/// What a package's manifest says.
#[derive(Debug, Clone, PartialEq)]
pub struct Manifest {
    pub package: Package,
    /// Each library's name in this package, its folder (from this
    /// package's) and where the manifest names it.
    pub libraries: Vec<(String, String, Pos)>,
    /// The folder of each Rust crate joined with the package, from the
    /// package's, and where the manifest names it.
    pub crates: Vec<(String, Pos)>,
}

impl Manifest {
    /// What the manifest `text` says, or everything wrong with it.
    pub fn parse(text: &str) -> Result<Manifest, Vec<Diagnostic>> {
        let schema = Schema::of_file(MANIFEST).expect("the system knows it");
        let file = crate::data::read(text, &schema)?;
        let mut errors = Vec::new();
        let mut wrong = |pos, why: String| errors.push(manifest_error(pos, why));
        let named = file.field("package");
        let package = crate::module::parse_package(named.str(), named.pos.line as usize)
            .map_err(|why| {
                wrong(
                    named.pos,
                    format!("{why}: this is a name and a version, like \"squire:fetch@0.1.0\""),
                )
            })
            .ok();
        let mut libraries: Vec<(String, String, Pos)> = Vec::new();
        for library in file.field("library").list() {
            let (name, path) = (library.field("name").str(), library.field("path").str());
            if !module_name(name) {
                wrong(
                    library.pos,
                    format!(
                        "`{name}` cannot name a library: use lines write it as a module, so lowercase words joined by _"
                    ),
                );
            }
            if path.is_empty() || path.starts_with('/') {
                wrong(
                    library.field("path").pos,
                    "a library is a folder, by its path from this one, like \"../../lib/http\"".into(),
                );
            }
            if libraries.iter().any(|(l, ..)| l == name) {
                wrong(library.pos, format!("there are two libraries named {name}"));
            }
            libraries.push((name.into(), path.into(), library.pos));
        }
        let mut crates: Vec<(String, Pos)> = Vec::new();
        for folder in file.field("rust").list() {
            let path = folder.str();
            if path.is_empty() || path.starts_with('/') {
                wrong(
                    folder.pos,
                    "a Rust crate is a folder, by its path from this one, like \"paint\"".into(),
                );
            }
            if crates.iter().any(|(known, _)| known == path) {
                wrong(folder.pos, format!("the crate {path} is there twice"));
            }
            crates.push((path.into(), folder.pos));
        }
        match package {
            Some(package) if errors.is_empty() => Ok(Manifest {
                package,
                libraries,
                crates,
            }),
            _ => Err(errors),
        }
    }
}

fn manifest_error(pos: Pos, why: String) -> Diagnostic {
    Diagnostic::coded(Kind::Type, DATA_FILE, pos, why)
}

/// Whether `name` can name a module: a file or a folder.
pub(crate) fn module_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// A file of a [`Source`].
#[derive(Debug, Clone, PartialEq)]
struct File {
    /// Where it is, as the person knows it.
    path: String,
    /// Which of [`Source::packages`] it is in.
    package: usize,
    /// Its path in the module tree, `commands/ls`; empty for the root.
    module: String,
    text: String,
    /// How many lines `text` has.
    lines: usize,
}

impl File {
    fn new(path: String, package: usize, module: String, text: String) -> File {
        let lines = text.lines().count();
        File {
            path,
            package,
            module,
            text,
            lines,
        }
    }
}

/// A package of a [`Source`]: the program's own, or a library.
#[derive(Debug, Clone, PartialEq)]
struct Member {
    manifest: Manifest,
    /// Which package each of its libraries is.
    libraries: BTreeMap<String, usize>,
}

/// A Squire file, or the files of a package and of the libraries it uses.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    /// The root file first.
    files: Vec<File>,
    /// The files of tests, `url_test.sq`, unless they are the last of `files`:
    /// if it is read to run its tests.
    tests: Vec<File>,
    /// The program's own package first; none for a file on its own.
    packages: Vec<Member>,
    /// Whether the package is a library.
    library: bool,
    /// Whether it is read to run its tests: with its fakes, which nothing
    /// else has ([`Source::for_tests`]).
    testing: bool,
    parsed: Parsed,
}

/// The outline of a [`Source`], once something asked: the same for any with
/// these files.
#[derive(Debug, Clone, Default)]
struct Parsed(Arc<OnceLock<Result<Encoded, Problem>>>);

impl PartialEq for Parsed {
    fn eq(&self, _: &Parsed) -> bool {
        true
    }
}

impl Default for Source {
    fn default() -> Source {
        Source::from("")
    }
}

impl From<&str> for Source {
    /// A file on its own.
    fn from(text: &str) -> Source {
        Source {
            files: vec![File::new(String::new(), 0, String::new(), text.into())],
            tests: Vec::new(),
            packages: Vec::new(),
            library: false,
            testing: false,
            parsed: Parsed::default(),
        }
    }
}

impl From<String> for Source {
    fn from(text: String) -> Source {
        Source::from(text.as_str())
    }
}

impl From<&String> for Source {
    fn from(text: &String) -> Source {
        Source::from(text.as_str())
    }
}

impl From<&Source> for Source {
    fn from(source: &Source) -> Source {
        source.clone()
    }
}

/// A [`Source`]'s code, as one program.
pub struct Read {
    pub header: Header,
    /// Every file's text, the root first: the text the lines of its code are
    /// lines of.
    pub text: String,
    /// What a package file defines and serves.
    pub exports: Option<crate::export::Exports>,
    pub faked: AllFaked,
}

/// The fakes of a program.
#[derive(Default)]
pub struct AllFaked {
    /// Those whose code is there: it was read for its tests.
    pub fakes: Vec<Faked>,
    /// Whether the files have fakes, whatever it was read for.
    pub has_fakes: bool,
    /// What the root's `pub use` lines pass on, in their order: the name of
    /// each there, and its name in `block`.
    pub passed_on: Vec<(Rc<str>, Rc<str>)>,
}

/// A fake whose code is in a program's.
pub struct Faked {
    /// The interface, as the program calls it.
    pub name: Rc<str>,
    pub pos: Pos,
    /// All of it.
    pub lines: RangeInclusive<u32>,
    /// Its functions (`Egress.connect`), and where they are.
    pub fns: Vec<(Rc<str>, Pos)>,
    /// The types it defines, but for those of its own, which have the names
    /// of what its file defines.
    pub types: Vec<FakedType>,
    /// Whether it has a function `available() -> Bool`.
    pub says_available: bool,
    /// Whether some code reads the log of its calls, `Egress.calls`.
    pub is_read: bool,
}

/// Why a [`Source`] is not a program: an error in its syntax, or every one in
/// how its modules fit together.
#[derive(Debug)]
pub struct Wrong(Vec<Diagnostic>);

impl Wrong {
    /// The first error, as a message.
    pub fn message(self) -> String {
        self.0[0].text()
    }

    pub fn diagnostics(self) -> Vec<Diagnostic> {
        self.0
    }
}

impl From<Vec<Problem>> for Wrong {
    fn from(all: Vec<Problem>) -> Wrong {
        Wrong(all.into_iter().map(Diagnostic::from).collect())
    }
}

impl From<Problem> for Wrong {
    fn from(problem: Problem) -> Wrong {
        Wrong(vec![problem.into()])
    }
}

impl From<Problem> for Diagnostic {
    fn from(problem: Problem) -> Diagnostic {
        let kind = match problem.is_syntax {
            true => Kind::Syntax,
            false => Kind::Type,
        };
        Diagnostic::new(kind, problem.pos, problem.message)
    }
}

/// What the parser says code that may wait for a time limit mentions of it
/// (`lang/parser/parser.sq`).
pub const LIMITS: &str = "limits";

impl Source {
    /// The same files, to read as their tests run: with the files of tests,
    /// and a `fake` in place of the interface it names. (For anything else
    /// the fakes are left out, and with them the tests, which may use them.)
    pub fn for_tests(&self) -> Source {
        Source {
            files: self.all().cloned().collect(),
            tests: Vec::new(),
            testing: true,
            // The outline is one of other files, if there are tests.
            parsed: match self.tests.is_empty() {
                true => self.parsed.clone(),
                false => Parsed::default(),
            },
            ..self.clone()
        }
    }

    /// Whether it has files of tests that it is not read with.
    pub fn leaves_out_tests(&self) -> bool {
        !self.tests.is_empty()
    }

    /// Its files, and those of its tests.
    fn all(&self) -> impl Iterator<Item = &File> {
        self.files.iter().chain(&self.tests)
    }

    /// The file number `i` of them.
    fn file(&self, i: usize) -> &File {
        self.all().nth(i).expect("a file")
    }

    /// Whether a line is in a file of tests.
    pub fn is_in_tests(&self, line: u32) -> bool {
        self.line(line)
            .is_some_and(|(i, _)| i >= self.files.len() || is_test(self.file(i)))
    }

    pub fn is_for_tests(&self) -> bool {
        self.testing
    }

    /// Whether it is a package that is a library.
    pub fn is_library(&self) -> bool {
        self.library
    }

    /// The package's manifest, if it is one.
    pub fn manifest(&self) -> Option<&Manifest> {
        Some(&self.packages.first()?.manifest)
    }

    /// The path of each of the program's own files, the root's first.
    pub fn own_files(&self) -> impl Iterator<Item = &str> {
        let own = self.files.iter().filter(|file| file.package == 0);
        own.map(|file| file.path.as_str())
    }

    /// The root file's path, if it was read from disk.
    pub fn path(&self) -> &str {
        &self.files[0].path
    }

    /// The first line of each file, in the numbering through all of them,
    /// less one.
    fn bases(&self) -> Vec<usize> {
        let mut base = 0;
        self.all()
            .map(|file| {
                let this = base;
                // One more, so that a file's end is a line of its own.
                base += file.lines + 1;
                this
            })
            .collect()
    }

    /// What reads the files that its `const`s embed ([`crate::comptime`]),
    /// each from the folder of the file the const is in.
    pub fn embed(&self) -> Rc<crate::comptime::Embed> {
        let starts = self.all().zip(self.bases());
        let starts = starts.map(|(file, base)| (base as u32 + 1, file.path.clone()));
        crate::comptime::files_embed(starts.collect())
    }

    /// The file a line is in, and its line there.
    fn line(&self, line: u32) -> Option<(usize, u32)> {
        let bases = self.bases();
        let file = bases.iter().rposition(|&b| b < line as usize)?;
        Some((file, line - bases[file] as u32))
    }

    /// The files, as the Squire part of the compiler takes them.
    fn sources(&self) -> front::Sources<'_> {
        let files = self.files.iter().zip(self.bases());
        let packages = self.packages.iter();
        front::Sources {
            files: files
                .map(|(file, base)| front::SourceFile {
                    path: &file.path,
                    package: file.package,
                    module: &file.module,
                    line: base as u32 + 1,
                    text: &file.text,
                })
                .collect(),
            packages: packages
                .map(|member| {
                    let libraries = member.libraries.iter();
                    front::SourcePackage {
                        name: &member.manifest.package.name,
                        libraries: libraries
                            .map(|(name, &package)| (name.as_str(), package))
                            .collect(),
                    }
                })
                .collect(),
            library: self.library,
        }
    }

    /// What the program is, apart from its code.
    fn outline(&self) -> Result<Outline, Wrong> {
        let outlined = self.parsed.0.get_or_init(|| front::outline(&self.sources()));
        let outline = outlined.as_ref().map_err(Clone::clone)?.reader("").outline();
        let taken = outline.files.iter().flat_map(|file| &file.taken);
        match taken
            .into_iter()
            .find(|(_, name)| crate::builtins::is_taken(name))
        {
            Some((pos, name)) => Err(Problem {
                pos: *pos,
                message: format!("{name} is built in: pick another name"),
                is_syntax: true,
            }
            .into()),
            None => Ok(outline),
        }
    }

    /// What it is: what the root file's first lines say, with a package's
    /// name from its manifest, and every interface its files use.
    pub fn header(&self) -> Result<Header, String> {
        Ok(self.header_of(self.outline().map_err(Wrong::message)?))
    }

    fn header_of(&self, outline: Outline) -> Header {
        match outline.kind {
            ProgramKind::Program => Header::Program,
            ProgramKind::World(world) => Header::World(world),
            ProgramKind::Serves => {
                let manifest = self.packages.first().map(|p| p.manifest.package.clone());
                let package = manifest.or(outline.package);
                Header::Package(package.expect("one that serves has a name"), outline.uses)
            }
            ProgramKind::Uses => Header::Uses(outline.uses),
        }
    }

    /// What each of the program's own files, not a library's, uses and calls,
    /// for the check of its `use` lines.
    pub fn calls(&self) -> Result<Vec<Asks>, String> {
        let files = self.outline().map_err(Wrong::message)?.files;
        let own = files.into_iter().zip(&self.files);
        Ok(own
            .filter(|(_, file)| file.package == 0)
            .map(|(asks, _)| asks)
            .collect())
    }

    /// Whether any code here, a library's or a test's too, may wait for a
    /// time limit.
    pub fn has_limits(&self) -> Result<bool, String> {
        let files = &self.outline().map_err(Wrong::message)?.files;
        let mut mentions = files.iter().flat_map(|file| &file.mentions);
        Ok(mentions.any(|one| *one.name == *LIMITS))
    }

    /// Whether the program's code (not its tests') calls `print`, which
    /// needs the console.
    pub fn prints(&self) -> Result<bool, String> {
        Ok(self.outline().map_err(Wrong::message)?.prints)
    }

    /// The files as one program, not checked. `world` names what the program's
    /// imports define (types and interfaces), once that is known: a library cannot
    /// name them.
    pub fn read(&self, world: &HashSet<String>) -> Result<(Read, Block), Wrong> {
        let outline = self.outline()?;
        let sources = self.sources();
        let world: Vec<&str> = world.iter().map(String::as_str).collect();
        let given = front::program(&sources, &world, self.testing).map_err(Wrong::from)?;
        let texts: Vec<&str> = sources.files.iter().map(|file| file.text).collect();
        let program = given.reader("").program(&texts);
        Ok((self.read_as(outline, program.faked), program.block))
    }

    /// The files as one program, for `checker` to check next ([`Source::check`]).
    pub fn read_for(&self, checker: &mut Checker, world: &HashSet<String>) -> Result<Read, Wrong> {
        let outline = self.outline()?;
        let world: Vec<&str> = world.iter().map(String::as_str).collect();
        let faked = checker
            .read(&self.sources(), &world, self.testing)
            .map_err(Wrong::from)?;
        Ok(self.read_as(outline, faked))
    }

    /// Check the program that `checker` read last, which this is: for all that is
    /// wrong with it, or only the first thing found.
    pub fn check(
        &self,
        checker: &mut Checker,
        world: Option<&front::World>,
        all: bool,
    ) -> Result<crate::check::Checked, Refusal> {
        let texts: Vec<&str> = self.texts().collect();
        checker.files(&texts, world, all)
    }

    /// What the files are besides their code.
    fn read_as(&self, mut outline: Outline, faked: AllFaked) -> Read {
        let mut text = String::new();
        // Of the line that the text ends in.
        let mut line = 1;
        for file in &self.sources().files {
            while line < file.line {
                text.push('\n');
                line += 1;
            }
            text.push_str(file.text);
            line += file.text.matches('\n').count() as u32;
        }
        let exports = std::mem::take(&mut outline.exports);
        let header = self.header_of(outline);
        Read {
            exports: matches!(header, Header::Package(..)).then_some(exports),
            header,
            text,
            faked,
        }
    }

    /// Whether a line is in the program's own package, not a library's, nor
    /// in what [`crate::sqd`] adds.
    pub fn is_own(&self, line: u32) -> bool {
        line < crate::sqd::LINE
            && self
                .line(line)
                .is_some_and(|(file, _)| self.file(file).package == 0)
    }

    /// Where a line is, as the person knows it: a file and a line of it.
    /// For a file on its own, its path and the same line.
    pub fn place_line(&self, line: u32) -> (&str, u32) {
        match self.line(line) {
            Some((file, line)) => (&self.file(file).path, line),
            None => (&self.files[0].path, line),
        }
    }

    /// An error, with the file it is in and its line there.
    pub fn place(&self, d: &Diagnostic) -> (&str, Diagnostic) {
        let (path, line) = self.place_line(d.line);
        let placed = Diagnostic {
            line,
            message: self.relined(&self.hinted(&d.message), path),
            ..d.clone()
        };
        (path, placed)
    }

    /// The text of each of its files.
    pub fn texts(&self) -> impl Iterator<Item = &str> {
        self.files.iter().map(|file| file.text.as_str())
    }

    /// The fix for an error, if it has one, in the lines of its file: only in
    /// the program's own package, as a library is fixed as itself.
    pub fn fix(&self, d: &Diagnostic) -> Option<Fix> {
        let (file, _) = self
            .line(d.line)
            .filter(|(file, _)| d.kind == Kind::Type && self.file(*file).package == 0)?;
        let d = self.place(d).1;
        front::fix(d.code, &d.message, Pos::new(d.line, d.col), &self.file(file).text)
    }

    /// What it offers other code (`lang/parser/api.sq`), or only its file `module`, by its
    /// path. With the `checker` that checked it, functions say what they do.
    pub fn api(&self, module: Option<&str>, checker: Option<&Checker>) -> Result<Api, Wrong> {
        self.outline()?;
        let package = self.manifest().map(|manifest| manifest.package.to_string());
        let found = match checker {
            Some(checker) => checker.api(module, package.as_deref()),
            None => front::api_of(&self.sources(), module, package.as_deref()),
        };
        found.map_err(Wrong::from)
    }

    /// An error that came as text (`type error: line 120: ...`), with the
    /// file and its line there (`type error: lib/http/url.sq:3: ...`) if it
    /// is in a package.
    pub fn locate(&self, message: String) -> String {
        if self.packages.is_empty() {
            return message;
        }
        let message = self.hinted(&message);
        let (kind, rest) = ["syntax error: ", "type error: "]
            .iter()
            .find_map(|kind| Some((*kind, message.strip_prefix(kind)?)))
            .unwrap_or(("", message.as_str()));
        let numbered = rest
            .strip_prefix("line ")
            .and_then(|r| r.split_once(": "))
            .and_then(|(n, message)| Some((n.parse().ok()?, message)));
        match numbered {
            Some((line, message)) => {
                let (path, line) = self.place_line(line);
                format!("{kind}{path}:{line}: {}", self.relined(message, path))
            }
            None => format!("{kind}{}", self.relined(rest, "")),
        }
    }

    /// `message`, about the file `path`, with each line it names ("line
    /// 120", "lines 120-125") as a line of the file it is in.
    fn relined(&self, message: &str, path: &str) -> String {
        if self.packages.is_empty() {
            return message.into();
        }
        let mut out = String::new();
        let mut rest = message;
        while let Some(at) = rest.find("line") {
            let word = rest[..at]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric());
            let after = &rest[at + 4..];
            let after = after.strip_prefix('s').unwrap_or(after);
            let digits = |s: &str| s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
            let first = after.strip_prefix(' ').unwrap_or("");
            let n = digits(first);
            let Some(line) = first[..n].parse::<u32>().ok().filter(|_| word) else {
                out.push_str(&rest[..at + 4]);
                rest = &rest[at + 4..];
                continue;
            };
            let (file, local) = self.place_line(line);
            out.push_str(&rest[..rest.len() - first.len()]);
            out.push_str(&local.to_string());
            rest = &first[n..];
            if let Some(end) = rest.strip_prefix('-')
                && let m = digits(end)
                && let Ok(last) = end[..m].parse::<u32>()
            {
                out.push_str(&format!("-{}", self.place_line(last).1));
                rest = &end[m..];
            }
            if file != path {
                out.push_str(&format!(" of {file}"));
            }
        }
        out + rest
    }

    /// `message`, and if it says that a name is not there which a module
    /// has, the `use` line that brings it.
    fn hinted(&self, message: &str) -> String {
        let missing = ["unknown type ", "no function named "]
            .iter()
            .find_map(|p| Some(message.split_once(p)?.1))
            .map(|rest| rest.split([' ', '(', ':']).next().unwrap_or_default())
            .or_else(|| {
                let before = message.split_once(" is not defined")?.0;
                before.rsplit(' ').next()
            });
        let Some(name) = missing.filter(|_| !self.packages.is_empty()) else {
            return message.into();
        };
        let Ok(outline) = self.outline() else {
            return message.into();
        };
        let modules = self.files.iter().zip(&outline.files);
        let mut found: Vec<String> = modules
            .filter(|(file, _)| file.package == 0 && !file.module.is_empty())
            .filter(|(_, asks)| asks.defined.iter().any(|d| d.public && *d.name == *name))
            .map(|(file, _)| format!("`use @/{}/{name}`", file.module))
            .collect();
        found.sort();
        match found.is_empty() {
            true => message.into(),
            false => format!("{message}; to use a module's, add {}", found.join(" or ")),
        }
    }
}

/// A type of an interface's, as its fake defines it.
pub struct FakedType {
    pub name: Rc<str>,
    pub pos: Pos,
    pub is_resource: bool,
}

/// Reading packages from disk, for the host tools and the tests.
#[cfg(not(target_arch = "wasm32"))]
mod load {
    use super::*;
    use std::fs;
    use std::path::{Component, Path, PathBuf};

    /// `folder/path`, without the `..`s that only undo a folder's name.
    fn join(folder: &Path, path: &str) -> PathBuf {
        let mut out = PathBuf::new();
        for part in folder.join(path).components() {
            match part {
                Component::CurDir => {}
                Component::ParentDir
                    if matches!(out.components().next_back(), Some(Component::Normal(_))) =>
                {
                    out.pop();
                }
                part => out.push(part),
            }
        }
        out
    }

    fn read(path: &Path) -> Result<String, String> {
        fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))
    }

    /// What is in the folder `dir`, by name, without what is hidden.
    fn entries(dir: &Path) -> Result<Vec<(String, PathBuf)>, String> {
        let failed = |e: std::io::Error| format!("reading {}: {e}", dir.display());
        let mut found = Vec::new();
        for entry in fs::read_dir(dir).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with('.') {
                found.push((name, entry.path()));
            }
        }
        found.sort();
        Ok(found)
    }

    /// Whether `dir` is a package's folder.
    fn is_package(dir: &Path) -> bool {
        dir.join(MANIFEST).is_file()
    }

    /// The package's folder the Squire file `path` is in, if it is in one.
    fn package_of(path: &Path) -> Option<PathBuf> {
        let folder = |path: &Path| {
            let mut above = path.ancestors().skip(1);
            let found = above.find(|dir| is_package(dir))?;
            // The folder of `main.sq` is this one.
            Some(match found.as_os_str().is_empty() {
                true => PathBuf::from("."),
                false => found.to_path_buf(),
            })
        };
        folder(path).or_else(|| folder(&std::path::absolute(path).ok()?))
    }

    /// The file `name_test.sq` beside `name.sq`.
    fn tests_beside(path: &Path) -> Option<PathBuf> {
        let name = path.file_name()?.to_str()?.strip_suffix(".sq")?;
        Some(path.with_file_name(format!("{name}{TEST}.sq")))
    }

    /// The file `name.sq` that `name_test.sq` has the tests of, if there is
    /// one.
    fn tested(path: &Path) -> Option<PathBuf> {
        let name = path.file_name()?.to_str()?.strip_suffix(".sq")?;
        let of = path.with_file_name(format!("{}.sq", name.strip_suffix(TEST)?));
        of.is_file().then_some(of)
    }

    /// The Squire programs in `dir` and the folders in it: files on their
    /// own (each with its tests), and the folders of packages. `skip` says
    /// which paths to leave out.
    pub fn sources(dir: &Path, skip: &dyn Fn(&Path) -> bool) -> Result<Vec<PathBuf>, String> {
        if is_package(dir) {
            return Ok(vec![dir.to_path_buf()]);
        }
        let mut found = Vec::new();
        for (name, path) in entries(dir)? {
            if skip(&path) {
                continue;
            }
            if path.is_dir() {
                found.extend(sources(&path, skip)?);
            } else if name.ends_with(".sq") && tested(&path).is_none() {
                found.push(path);
            }
        }
        Ok(found)
    }

    /// The files of a package's folder `dir`, at `module` in its tree.
    fn modules(dir: &Path, module: &str, out: &mut Vec<(String, PathBuf)>) -> Result<(), String> {
        for (name, path) in entries(dir)? {
            let folder = path.is_dir();
            // A folder with a manifest is a package of its own.
            if folder && is_package(&path) {
                continue;
            }
            let Some(own) = (if folder {
                Some(name.as_str())
            } else {
                name.strip_suffix(".sq")
            }) else {
                continue;
            };
            let full = match module {
                "" => own.to_string(),
                module => format!("{module}/{own}"),
            };
            let before = out.len();
            match folder {
                true => modules(&path, &full, out)?,
                false => out.push((full, path.clone())),
            }
            let root = module.is_empty() && !folder;
            if out.len() > before && !(module_name(own) && (root || (own != MAIN && own != LIB))) {
                return Err(format!(
                    "{} cannot be a module's: use lines write it, so its name is lowercase words joined by _, and not main or lib",
                    path.display()
                ));
            }
        }
        Ok(())
    }

    /// Where a package's files are, as they are read.
    #[derive(Default)]
    struct Loader {
        files: Vec<File>,
        /// Those of the program's own package that are for tests.
        tests: Vec<File>,
        packages: Vec<Member>,
        /// Each package's folder, its full path.
        folders: Vec<PathBuf>,
        /// Those whose libraries are being read, outermost first.
        open: Vec<usize>,
    }

    impl Loader {
        /// Read the package in `dir`, and the libraries it uses; which one
        /// it is, and whether it is a library.
        fn package(&mut self, dir: &Path) -> Result<(usize, bool), String> {
            let index = self.packages.len();
            let manifest_path = dir.join(MANIFEST);
            let shown = manifest_path.display().to_string();
            let manifest = Manifest::parse(&read(&manifest_path)?).map_err(|errors| {
                let errors: Vec<String> = errors.iter().map(|e| e.show(&shown)).collect();
                errors.join("\n")
            })?;
            let mut found = Vec::new();
            modules(dir, "", &mut found)?;
            let root = |name: &str| found.iter().position(|(module, _)| module == name);
            let (root, library) = match (root(MAIN), root(LIB)) {
                (Some(main), None) => (main, false),
                (None, Some(lib)) => (lib, true),
                (None, None) => {
                    return Err(format!(
                        "{} has no root: a package has a main.sq (a component), or a lib.sq (a library)",
                        dir.display()
                    ));
                }
                (Some(_), Some(_)) => {
                    return Err(format!(
                        "{} has both a main.sq and a lib.sq: a package is a component or a library, so put the library in a folder of its own",
                        dir.display()
                    ));
                }
            };
            let main = found.remove(root);
            if let Some(other) = self
                .packages
                .iter()
                .position(|p| p.manifest.package.name == manifest.package.name)
            {
                return Err(format!(
                    "{} and {} are both {}: give one of them another name",
                    self.folders[other].display(),
                    dir.display(),
                    manifest.package.name
                ));
            }
            for (module, path) in std::iter::once((String::new(), main.1)).chain(found) {
                let is_test = module.ends_with(TEST);
                // A library's tests run with the library.
                if is_test && index > 0 {
                    continue;
                }
                let file = File::new(path.display().to_string(), index, module, read(&path)?);
                match is_test {
                    true => self.tests.push(file),
                    false => self.files.push(file),
                }
            }
            self.folders.push(full(dir)?);
            self.packages.push(Member {
                manifest: manifest.clone(),
                libraries: BTreeMap::new(),
            });
            for (path, pos) in &manifest.crates {
                let folder = join(dir, path);
                let wrong = match library {
                    true => {
                        "a library brings no Rust crate: one serves an interface, and a library uses none"
                            .into()
                    }
                    false if !folder.join("Cargo.toml").is_file() => {
                        format!(
                            "there is no Rust crate in {}: it has no Cargo.toml",
                            folder.display()
                        )
                    }
                    false => continue,
                };
                return Err(manifest_error(*pos, wrong).show(&shown));
            }
            self.open.push(index);
            for (name, path, pos) in &manifest.libraries {
                let at = |why: String| Err(manifest_error(*pos, why).show(&shown));
                let folder = join(dir, path);
                if !is_package(&folder) {
                    return at(format!(
                        "there is no library in {}: a library is a folder with a package.sqd",
                        folder.display()
                    ));
                }
                let whole = full(&folder)?;
                let library = match self.folders.iter().position(|f| *f == whole) {
                    Some(known) if self.open.contains(&known) => {
                        return at(format!(
                            "{name} uses this package in turn, and libraries cannot go in circles: move what both need to a third"
                        ));
                    }
                    Some(known) => known,
                    None => match self.package(&folder)? {
                        (library, true) => library,
                        (_, false) => {
                            return at(format!(
                                "{} is no library: its root is main.sq, not lib.sq",
                                folder.display()
                            ));
                        }
                    },
                };
                self.packages[index].libraries.insert(name.clone(), library);
            }
            self.open.pop();
            Ok((index, library))
        }
    }

    fn full(dir: &Path) -> Result<PathBuf, String> {
        fs::canonicalize(dir).map_err(|e| format!("reading {}: {e}", dir.display()))
    }

    impl Source {
        /// The Squire file or the package's folder at `path`. A file that
        /// is in a package is read as the package.
        pub fn load(path: &Path) -> Result<Source, String> {
            let folder = match path.is_dir() {
                true if is_package(path) => Some(path.to_path_buf()),
                true => {
                    return Err(format!(
                        "{} is a folder, but no package: one has a package.sqd, with a line like `package: \"squire:fetch@0.1.0\"`",
                        path.display()
                    ));
                }
                false => package_of(path),
            };
            let Some(folder) = folder else {
                // The tests of a file on its own are read with it.
                let of = tested(path);
                let path = of.as_deref().unwrap_or(path);
                let mut source = Source::from(read(path)?);
                source.files[0].path = path.display().to_string();
                if let Some(tests) = tests_beside(path).filter(|tests| tests.is_file()) {
                    let file = File::new(tests.display().to_string(), 0, String::new(), read(&tests)?);
                    source.tests.push(file);
                }
                return Ok(source);
            };
            let mut loader = Loader::default();
            let (_, library) = loader.package(&folder)?;
            Ok(Source {
                files: loader.files,
                tests: loader.tests,
                packages: loader.packages,
                library,
                testing: false,
                parsed: Parsed::default(),
            })
        }

        /// The package in the folder `dir` whose files are these, by name:
        /// its manifest, `main.sq` and the modules beside it. It has no
        /// libraries.
        pub(crate) fn of_files(dir: &str, files: &[(&str, &str)]) -> Result<Source, String> {
            let mut of_package = Vec::new();
            let mut manifest = None;
            for (name, text) in files {
                let path = format!("{dir}/{name}");
                let Some(module) = name.strip_suffix(".sq") else {
                    let read = Manifest::parse(text);
                    manifest = Some(read.map_err(|errors| errors[0].show(&path))?);
                    continue;
                };
                let file = |module: &str| File::new(path, 0, module.into(), text.to_string());
                match module == MAIN {
                    true => of_package.insert(0, file("")),
                    false => of_package.push(file(module)),
                }
            }
            Ok(Source {
                files: of_package,
                tests: Vec::new(),
                packages: vec![Member {
                    manifest: manifest.ok_or_else(|| format!("{dir} has no {MANIFEST}"))?,
                    libraries: BTreeMap::new(),
                }],
                library: false,
                testing: false,
                parsed: Parsed::default(),
            })
        }

        /// The folder of each Rust crate that is joined with the package.
        pub fn crates(&self) -> Vec<PathBuf> {
            let Some(package) = self.packages.first() else {
                return Vec::new();
            };
            let dir = Path::new(&self.files[0].path).parent().unwrap_or(Path::new(""));
            let crates = package.manifest.crates.iter();
            crates.map(|(path, _)| join(dir, path)).collect()
        }

        /// Every file it was read from (its Rust crates' are Cargo's to know).
        pub fn paths(&self) -> Vec<PathBuf> {
            let folders = self.files.iter().filter(|f| f.module.is_empty());
            let manifests = folders
                .filter(|_| !self.packages.is_empty())
                .map(|f| Path::new(&f.path).with_file_name(MANIFEST));
            let files = self.files.iter().map(|f| PathBuf::from(&f.path));
            files.chain(manifests).collect()
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use load::sources;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A folder of files, gone when dropped.
    struct Folder(PathBuf);

    impl Drop for Folder {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn folder(files: &[(&str, &str)]) -> Folder {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("squire-package-{}-{n}", std::process::id()));
        for (path, text) in files {
            let path = dir.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        Folder(dir)
    }

    /// The error of reading the package `p` of these files.
    fn refused(files: &[(&str, &str)]) -> String {
        let dir = folder(files);
        let err = Source::load(&dir.0.join("p")).expect_err("it is refused");
        err.replace(&format!("{}/", dir.0.display()), "")
    }

    const P: (&str, &str) = (
        "p/package.sqd",
        "package: \"test:p@0.1.0\"\nlibrary geo { path: \"../geo\" }\n",
    );
    const GEO: (&str, &str) = ("geo/package.sqd", "package: \"test:geo@0.1.0\"\n");

    /// Every error in the package `p` of `files`, with a manifest and the
    /// library `geo` if `files` has one, as `squire check` shows them; each
    /// must have a code of its own.
    fn errors(files: &[(&str, &str)]) -> Vec<String> {
        let mut all = files.to_vec();
        if files.iter().any(|(p, _)| p.starts_with("geo/")) {
            all.extend([P, GEO]);
        } else {
            all.push(("p/package.sqd", "package: \"test:p@0.1.0\"\n"));
        }
        let dir = folder(&all);
        let source = Source::load(&dir.0.join("p")).unwrap();
        let wit = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../wit"));
        let found = match source.header() {
            Ok(Header::Program) => crate::diag::check_program(&source),
            _ => crate::wit::diagnostics(&source, &wit).unwrap(),
        };
        let shown: Vec<String> = found
            .iter()
            .map(|d| {
                assert_ne!(d.code, "type", "no code for {}", d.message);
                let (path, d) = source.place(d);
                let path = path.strip_prefix(&format!("{}/", dir.0.display())).unwrap();
                format!("{path}:{}:{}: {}", d.line, d.col, d.message)
                    .replace(&format!("{}/", dir.0.display()), "")
            })
            .collect();
        // Building it stops at one of them, at the same place.
        if let Err(e) = crate::wit::component(&source, &wit)
            && !source.is_library()
        {
            let e = e.replace(&format!("{}/", dir.0.display()), "");
            let place = |d: &String| d.splitn(3, ':').take(2).collect::<Vec<_>>().join(":");
            assert!(
                shown.iter().any(|d| e.contains(&place(d))),
                "{e} is not in {shown:#?}"
            );
        }
        shown
    }

    const RUN: &str = "fn run(_args: List<Str>) -> Result<Nil, Str> { Ok(nil) }\n";

    /// The error of a package with this main.sq (with a `run`) and module
    /// a.sq.
    fn one(main: &str, a: &str) -> String {
        let main = format!("{main}\n{RUN}");
        let found = errors(&[("p/main.sq", &main), ("p/a.sq", a)]);
        assert_eq!(found.len(), 1, "{found:#?}");
        found[0].clone()
    }

    #[test]
    fn manifests_say_what_is_wrong() {
        let text = "// A comment.\npackage: \"a:b@1.2.3\"\nlibrary x { path: \"../y\" }\n";
        let m = Manifest::parse(text).unwrap();
        assert_eq!(m.package.to_string(), "a:b@1.2.3");
        assert_eq!(
            m.libraries,
            [("x".into(), "../y".into(), Pos { line: 3, col: 1 })]
        );

        let wrong = |text: &str| {
            let errors = Manifest::parse(text).unwrap_err();
            let errors: Vec<String> = errors.iter().map(|e| e.show("m")).collect();
            errors.join("\n")
        };
        assert!(wrong("").contains("this Package needs the field package"));
        assert!(wrong("package: \"a:b\"").contains("m:1:10: type error[data-file]: `a:b` has no version"));
        let libraries = |lines: &str| wrong(&format!("package: \"a:b@0.1.0\"\n{lines}"));
        assert!(libraries("library Http { path: \"../h\" }").contains("cannot name a library"));
        assert!(libraries("library http { path: \"/h\" }").contains("a library is a folder, by its path"));
        let twice = libraries("library a { path: \"x\" }\nlibrary a { path: \"y\" }");
        assert!(
            twice.contains("m:3:1: type error[data-file]: there are two libraries named a"),
            "{twice}"
        );
    }

    #[test]
    fn rust_crates_are_folders_with_a_cargo_toml() {
        let m = ("p/package.sqd", "package: \"test:p@0.1.0\"\nrust \"paint\"\n");
        let cargo = ("p/paint/Cargo.toml", "");
        let dir = folder(&[m, cargo, ("p/main.sq", "")]);
        let crates = Source::load(&dir.0.join("p")).unwrap().crates();
        assert_eq!(crates, [dir.0.join("p/paint")]);
        let err = refused(&[m, ("p/main.sq", "")]);
        assert!(
            err.contains("p/package.sqd:2:6: type error[data-file]: there is no Rust crate in p/paint"),
            "{err}"
        );
        assert!(refused(&[m, cargo, ("p/lib.sq", "")]).contains("a library brings no Rust crate"));
        for (lines, why) in [
            ("rust \"/paint\"", "by its path"),
            ("rust \"a\"\nrust \"a\"", "is there twice"),
        ] {
            let errors = Manifest::parse(&format!("package: \"test:p@0.1.0\"\n{lines}\n"));
            assert!(errors.unwrap_err()[0].message.contains(why), "{lines}");
        }
    }

    #[test]
    fn folders_that_are_no_package_say_why() {
        assert!(refused(&[("p/a.sq", "")]).contains("is a folder, but no package"));
        let m = ("p/package.sqd", "package: \"test:p@0.1.0\"\n");
        assert!(refused(&[m, ("p/a.sq", "")]).contains("p has no root"));
        assert!(refused(&[m, ("p/main.sq", ""), ("p/lib.sq", "")]).contains("both a main.sq and a lib.sq"));
        for bad in ["p/Big.sq", "p/a-b/c.sq", "p/a/main.sq", "p/2d.sq"] {
            let err = refused(&[m, ("p/main.sq", ""), (bad, "")]);
            assert!(err.contains("cannot be a module's"), "{bad}: {err}");
        }
        // Files of other kinds, and folders with none of Squire's, are not
        // its business.
        let fine = folder(&[
            m,
            ("p/main.sq", ""),
            ("p/READ-ME.md", ""),
            ("p/Test-Data/x.txt", ""),
            ("p/.git/a.sq", ""),
        ]);
        assert_eq!(Source::load(&fine.0.join("p")).unwrap().files.len(), 1);
    }

    #[test]
    fn libraries_are_folders_with_a_lib() {
        let (main, lib) = (("p/main.sq", ""), ("geo/lib.sq", ""));
        assert!(
            refused(&[P, main])
                .contains("p/package.sqd:2:1: type error[data-file]: there is no library in geo")
        );
        assert!(refused(&[P, main, GEO, ("geo/main.sq", "")]).contains("geo is no library"));
        let same = ("geo/package.sqd", "package: \"test:p@0.2.0\"\n");
        assert!(refused(&[P, main, same, lib]).contains("p and geo are both test:p"));
        let back = (
            "geo/package.sqd",
            "package: \"test:geo@0.1.0\"\nlibrary more { path: \"../more\" }\n",
        );
        let more = (
            "more/package.sqd",
            "package: \"test:more@0.1.0\"\nlibrary geo { path: \"../geo\" }\n",
        );
        let circle = refused(&[P, main, back, lib, more, ("more/lib.sq", "")]);
        assert!(
            circle.contains("more/package.sqd:2:1: type error[data-file]: geo uses this package in turn"),
            "{circle}"
        );
    }

    /// One library that two others use is one: its types are the same type.
    #[test]
    fn a_library_used_twice_is_one() {
        let dir = folder(&[
            (
                "p/package.sqd",
                "package: \"test:p@0.1.0\"\nlibrary near { path: \"../near\" }\nlibrary geo { path: \"../x/../geo\" }\n",
            ),
            ("x/y", ""),
            GEO,
            (
                "p/main.sq",
                "use geo/Point\nuse near/dist\nfn run(_args: List<Str>) -> Result<Nil, Str> {\n    print(dist(Point { x: 1 }))\n    Ok(nil)\n}\n",
            ),
            ("geo/lib.sq", "pub record Point { x: Int }"),
            (
                "near/lib.sq",
                "use geo/Point\npub fn dist(p: Point) -> Int { p.x }",
            ),
            (
                "near/package.sqd",
                "package: \"test:near@0.1.0\"\nlibrary geo { path: \"../geo\" }\n",
            ),
        ]);
        let source = Source::load(&dir.0.join("p")).unwrap();
        assert_eq!(source.packages.len(), 3);
        let wit = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../wit"));
        crate::wit::component(&source, &wit).unwrap();
        // A file of it is read as the package, and so is one of a folder.
        assert_eq!(Source::load(&dir.0.join("p/main.sq")).unwrap(), source);
        assert_eq!(source.paths().len(), 6);
        // The programs in a folder: packages by their folders.
        let found = sources(&dir.0, &|p| p.ends_with("near")).unwrap();
        assert_eq!(found, [dir.0.join("geo"), dir.0.join("p")]);
    }

    /// A module's function with a comptime type parameter makes values of the
    /// root's own types, also of one named as its parameter is.
    #[test]
    fn comptime_functions_make_other_files_types() {
        let a = "pub fn made<comptime T>(n: U16) -> Option<T> {\n\
                 \x20   print(T.name)\n\
                 \x20   match T.kind { .Refined(_) => T.from(n), .Record => Some(T.make(f, n)), _ => None }\n\
                 }\n";
        let main = "use @/a/made\ntype Port = U16 where self != 0\nrecord T { n: U16 }\n\
                    let port: Option<Port> = made(80)\nlet t: Option<T> = made(1)\nprint(port, t)\n";
        let found = errors(&[("p/main.sq", &format!("{main}{RUN}")), ("p/a.sq", a)]);
        assert_eq!(found, Vec::<String>::new());

        // A plain type parameter has no functions, and does not stand for the root's type.
        let a = "pub fn made<T>(x: T) -> Bool {\n    let _ = x\n    T.from(0) is None\n}\n";
        let main = "use @/a/made\ntype T = U16 where self != 0\nlet t: T = 1\nprint(made(\"s\"), t)\n";
        let found = errors(&[("p/main.sq", &format!("{main}{RUN}")), ("p/a.sq", a)]);
        assert!(found[0].contains("T is in p/main.sq, the root"), "{found:?}");
    }

    /// A file calls a function of every type only if a `use` line gives it, and a line for one
    /// that it calls is used.
    #[test]
    fn functions_of_every_type_need_a_use_line() {
        let a = "pub fn T.about<comptime T>(self) -> Str { T.name }\n\
                 pub fn T.made<comptime T>(n: Int) -> Str { \"{T.name}{n}\" }\n";
        let b = "pub fn b() -> Str { 1.about() }\n";
        let main = "use @/a/{about, made as make}\n\
                    print(1.about(), List<Int>.make(2))\n";
        let found = errors(&[("p/main.sq", &format!("{main}{RUN}")), ("p/a.sq", a)]);
        assert_eq!(found, Vec::<String>::new());
        let main = format!("use @/b/b\n{main}print(b())\n{RUN}");
        let found = errors(&[("p/main.sq", &main), ("p/a.sq", a), ("p/b.sq", b)]);
        assert!(found[0].contains("Int has no method about"), "{found:?}");
        // Nor does one in the root reach the modules.
        let main = format!(
            "use @/b/b\nfn T.about<comptime T>(self) -> Str {{ T.name }}\nprint(b(), 1.about())\n{RUN}"
        );
        let found = errors(&[("p/main.sq", &main), ("p/b.sq", b)]);
        assert!(found[0].contains("Int has no method about"), "{found:?}");
        // In a module: from an arm for a kind, from code with no copy, and with a type that only
        // the call names.
        let a = "pub fn T.about<comptime T>(self) -> Str { T.name }\n\
                 pub fn T.schema<comptime T>() -> Str { T.name }\n\
                 fn T.helper<comptime T>(self) -> Str { \"map\" }\n\
                 pub fn T.deep<comptime T>(self) -> Str { match T.kind { .Str => \"text\", .Map(_, _) => self.helper(), _ => self.about() } }\n";
        let main = "use @/a/{deep, schema}\nrecord Point { x: Int }\nprint(5.deep(), List<Point>.schema())\n";
        let found = errors(&[("p/main.sq", &format!("{main}{RUN}")), ("p/a.sq", a)]);
        assert_eq!(found, Vec::<String>::new());
        // One that only another name is called of is not used.
        let main = format!("use @/a/{{about, schema}}\nprint(1.about())\n{RUN}");
        let found = errors(&[("p/main.sq", &main), ("p/a.sq", a)]);
        assert!(
            found[0].contains("takes schema from @/a but never uses it"),
            "{found:?}"
        );
    }

    /// A type's rules go with it to the files that use it.
    #[test]
    fn types_with_rules_are_used_from_other_files() {
        let a = "pub type Port = U16 where self != 0\n\
                 pub fn Port.is_low(self) -> Bool { self < 1024 }\n\
                 pub record Span { lo: Int, hi: Int } where lo <= hi\n\
                 pub class Count { var n: Int, invariant n > 0 }\n\
                 pub fn Count.add(self) { self.n += 1 }\n\
                 type Mine = Int where self > 0\n\
                 pub fn mine(n: Int) -> Bool { Mine.from(n) == None }\n";
        let main = "use @/a/{Count, Port, Span, mine}\nconst p: Port = 80\nprint(mine(1), p.is_low(), Port(1), Port.from(0), Span { lo: 1, hi: 2 })\nlet c = Count { n: 1 }\nc.add()\n";
        let found = errors(&[("p/main.sq", &format!("{main}{RUN}")), ("p/a.sq", a)]);
        assert!(found.is_empty(), "{found:#?}");
        assert_eq!(
            one("use @/a/Port\nconst p: Port = 0\nprint(p)", a),
            "p/main.sq:2:17: 0 is not a value of Port: Port needs self != 0"
        );
        assert_eq!(one("print(Mine(1))", a), "p/main.sq:1:7: no function named Mine");
    }

    #[test]
    fn what_a_file_keeps_to_itself_no_other_can_use() {
        let a = "fn f() -> Int { 1 }\npub fn g() -> Int { f() }\n";
        assert_eq!(
            one("use @/a/f\nprint(f())", a),
            "p/main.sq:1:1: f is private to p/a.sq: mark it pub there to use it here"
        );
        assert_eq!(
            one("use @/a/h", a),
            "p/main.sq:1:1: p/a.sq has no item h; it offers g"
        );
        assert_eq!(
            one("use @/a/h", ""),
            "p/main.sq:1:1: p/a.sq has no item h: nothing in it is pub"
        );
        assert_eq!(one("print(f())", a), "p/main.sq:1:7: no function named f");
        assert_eq!(
            one("print(g())", a),
            "p/main.sq:1:7: no function named g; to use a module's, add `use @/a/g`"
        );
        // Its own type is no interface, though another file's code may use one
        // with that name.
        for uses in [
            "pub fn go() { if available Clock { print(1) } }",
            "pub fn go() requires available Clock { print(1) }",
        ] {
            let found = one(
                "use @/a/go\ngo()",
                &format!("record Clock {{ n: Int }}\n{uses}\n"),
            );
            assert!(found.contains("a/Clock is not one"), "{found}");
        }
        // A private method.
        let point = "pub record P { x: Int }\npub fn P.of(x: Int) -> P { P { x: x } }\nfn P.sq(self) -> Int { self.x * self.x }\npub fn P.norm(self) -> Int { self.sq() }\nfn P.zero() -> P { P { x: 0 } }\n";
        assert_eq!(
            one("use @/a/P\nprint(P.of(3).norm(), P.of(3).sq())", point),
            "p/main.sq:2:31: a/P.sq is private to the file it is in: mark it pub there to call it here"
        );
        assert_eq!(
            one("use @/a/P\nprint(P.zero(), P.of(3).norm())", point),
            "p/main.sq:2:9: a/P.zero is private to the file it is in: mark it pub there to call it here"
        );
        let class =
            "pub class C { n: Int }\nfn C.new() -> C { C { n: 1 } }\npub fn make() -> C { C.new() }\n";
        assert!(one("use @/a/C\nlet _ = C.new()", class).contains("a/C.new is private to"));
        // A pub item shows only what others can name.
        assert_eq!(
            errors(&[
                ("p/main.sq", &format!("use @/a/C\nprint(C(2).double())\n{RUN}")),
                (
                    "p/a.sq",
                    "enum Q { Z(Int) }\npub class C { q: Q }\npub fn C.new(n: Int) -> C { C { q: .Z(n) } }\npub fn C.double(self) -> Int { match self.q { .Z(n) => n * 2 } }"
                )
            ]),
            Vec::<String>::new()
        );
        assert_eq!(
            one(
                "use @/a/f\nprint(f())",
                "record Q { x: Int }\npub fn f() -> List<Q> { [] }"
            ),
            "p/a.sq:2:1: f is pub, but Q in it is private to this file: mark Q pub too"
        );
    }

    #[test]
    fn use_lines_that_name_nothing() {
        let a = "pub fn f() -> Int { 1 }\npub enum E { A, B(Int) }\n";
        let wrong = [
            (
                "use @/b/f",
                "p/main.sq:1:1: there is no module @/b (a use line gives the whole path from the package's folder, then an item); there is @/a",
            ),
            (
                "use a/f",
                "p/main.sq:1:1: there is no library a; the package's own module is @/a, like `use @/a/f`",
            ),
            (
                "use c/f",
                "p/main.sq:1:1: there is no library c; the manifest names none, and the package's own modules start with @/",
            ),
            (
                "use @/main/f",
                "p/main.sq:1:1: no file can use main.sq: it is the root, which uses the others, so move what they share to a module",
            ),
            (
                "use @/a/f",
                "p/main.sq:1:1: the file takes f from @/a but never uses it: take it out of the use line",
            ),
            (
                "use @/a/A",
                "p/main.sq:1:1: A is a case of E: use E, which brings its cases along",
            ),
            (
                "use @/a/f\nfn f() -> Int { 2 }\nprint(f())",
                "p/main.sq:1:1: f is already a name in this file: give this one another, like `use @/a/f as other_f`",
            ),
            (
                "pub use @/a/f",
                "p/main.sq:1:1: only a library's lib.sq passes on names with pub use: use the module that defines it",
            ),
            (
                "pub fn f() -> Int { 2 }",
                "p/main.sq:1:1: pub marks what other files can use, and none can use this one's",
            ),
            (
                "package test:q@0.1.0",
                "p/main.sq:1:1: the package's name is in its manifest, package.sqd: take this line out",
            ),
        ];
        for (main, want) in wrong {
            let got = one(main, a);
            assert!(got.starts_with(want), "{main}: {got}");
        }
        assert_eq!(one("use @/a/{f", a), "p/main.sq:2:4: expected , or }, found run");
        for (main, want) in [
            ("use f", "`f` has no item, only a module"),
            ("use @/f", "`@/f` names no module"),
            ("use @/a/f as F", "F cannot stand for f"),
            ("use @/a/f as str", "str is built in: pick another name"),
            ("use @/A/f", "`A` is not a module's name"),
            ("use @/a/{f, 2x}", "`2x` is not an item's name"),
        ] {
            let got = one(main, a);
            assert!(
                got.starts_with("p/main.sq:1:1: ") && got.contains(want),
                "{main}: {got}"
            );
        }
        // Alone, a file has no modules, and nothing to be pub for.
        for (text, want) in [
            (
                "use @/a/f\nprint(f())",
                "names an item of a module only in a package",
            ),
            ("pub fn f() -> Int { 1 }", "pub marks what other files can use"),
        ] {
            let found = crate::diag::check_program(text);
            assert!(found.len() == 1 && found[0].message.contains(want), "{found:?}");
        }
    }

    #[test]
    fn modules_only_define_things() {
        let a = |code: &str| {
            one(
                "use @/a/f\nprint(f())",
                &format!("pub fn f() -> Int {{ 1 }}\n{code}"),
            )
        };
        assert!(a("print(1)").starts_with("p/a.sq:2:1: a module's top level only defines things"));
        assert!(a("provide X {\n}").starts_with("p/a.sq:2:1: what a package provides is in its main.sq"));
        assert!(
            a("fn g() -> Int { helper() }\npub fn h() -> Int { g() }").ends_with("no function named helper")
        );
        assert_eq!(
            a("pub fn h() -> Int { run }"),
            "p/a.sq:2:21: run is in p/main.sq, the root, which no other file can use: move it to a module"
        );
        // Two modules' enums can share cases.
        let main = format!(
            "use @/a/E\nuse @/b/F\nprint(E.On, F.On, E.On == .Off, E.name(), F.name())\nprint(On)\n{RUN}"
        );
        let module =
            |e: &str| format!("pub enum {e} {{ On, Off }}\npub fn {e}.name() -> Str {{ \"{e}\" }}\n");
        let files = |main: &str| {
            errors(&[
                ("p/main.sq", main),
                ("p/a.sq", &module("E")),
                ("p/b.sq", &module("F")),
            ])
        };
        assert_eq!(files(&main.replace("print(On)", "")), Vec::<String>::new());
        assert_eq!(
            files(&main),
            ["p/main.sq:4:7: On is not defined: the case of E is .On, or E.On where nothing says its type"]
        );
    }

    /// The root's names are the program's own: every program of the
    /// language's tests is the same as a package's main.sq.
    #[test]
    fn a_root_reads_as_the_file_on_its_own_does() {
        let programs = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/programs"));
        let mut seen = 0;
        for path in sources(&programs, &|_| false).unwrap() {
            let text = fs::read_to_string(&path).unwrap();
            for text in text.split("\n---\n") {
                let dir = folder(&[
                    ("p/package.sqd", "package: \"test:p@0.1.0\"\n"),
                    ("p/main.sq", text),
                ]);
                let source = Source::load(&dir.0.join("p")).unwrap();
                let (_, block) = source
                    .read(&HashSet::new())
                    .unwrap_or_else(|e| panic!("{}: {}", path.display(), e.message()));
                let alone = crate::parser::parse(text).unwrap();
                assert_eq!(format!("{block:?}"), format!("{alone:?}"), "{}", path.display());
                seen += 1;
            }
        }
        assert!(seen > 100, "{seen}");
    }

    /// A case can have a type's name, as in a file on its own, and the
    /// enums of two files each their own cases.
    #[test]
    fn cases_and_types_have_names_of_their_own() {
        let json = "pub enum Json { Str(Str), Int(Int), All(List<Json>) }\npub fn Json.size(self) -> Int { match self { .Str(s) => s.byte_len(), .Int(n) => n, .All(xs) => xs.len() } }\npub fn name(s: Str) -> Str { s }\n";
        let main = format!(
            "use @/a/{{Json, name}}\nlet s: Str = name(\"x\")\nprint(s, Json.Str(\"abc\").size(), Json.Int(2).size(), Json.All([]).size())\n{RUN}"
        );
        assert_eq!(
            errors(&[("p/main.sq", &main), ("p/a.sq", json)]),
            Vec::<String>::new()
        );
        // In the root, they are nothing to the modules.
        let main = format!(
            "use @/a/f\nenum Mine {{ Str(Str) }}\nmatch Mine.Str(f(\"x\")) {{ .Str(s) => print(s) }}\n{RUN}"
        );
        assert_eq!(
            errors(&[("p/main.sq", &main), ("p/a.sq", "pub fn f(s: Str) -> Str { s }")]),
            Vec::<String>::new()
        );
        // The prelude's names are taken in a module too, but a case can have
        // one of its cases'.
        assert_eq!(
            errors(&[
                (
                    "p/main.sq",
                    &format!("use @/a/{{L, f}}\nprint(L.None, f(L.None))\n{RUN}")
                ),
                (
                    "p/a.sq",
                    "pub enum L { None, High }\npub fn f(l: L) -> Option<Int> { match l { .None => None, .High => Some(1) } }"
                ),
            ]),
            Vec::<String>::new()
        );
        for (def, says) in [
            ("record Map { x: Int }", "a/Map is built in: pick another name"),
            ("enum Option { A }", "a/Option is built in: pick another name"),
            ("record None { x: Int }", "None is Option.None: pick another name"),
            (
                "trait Hash { fn h(self) -> Int }",
                "a/Hash is built in: pick another name",
            ),
        ] {
            let found = one(
                "use @/a/f\nprint(f())",
                &format!("pub fn f() -> Int {{ 1 }}\n{def}"),
            );
            assert!(found.ends_with(says), "{found}");
        }
        // Two items of one name, whatever else has it.
        let main = format!("use @/a/E\nuse @/b/On\nuse @/c/On\nprint(On.new(), E.new())\n{RUN}");
        let on = "pub record On { x: Int }\npub fn On.new() -> On { On { x: 1 } }\n";
        let found = errors(&[
            ("p/main.sq", &main),
            ("p/a.sq", "pub enum E { On, Off }\npub fn E.new() -> E { .On }\n"),
            ("p/b.sq", on),
            ("p/c.sq", on),
        ]);
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(
            found[0].starts_with("p/main.sq:3:1: On is already a name in this file"),
            "{found:#?}"
        );
        // A type and a case of another file's enum are two things.
        let main = format!(
            "use @/a/E\nuse @/b/On\nconst on = On {{ x: 1 }}\nmatch (E.On {{ x: 2 }}, on) {{ (.On {{ x }}, On {{ x: y }}) => print(x, y), _ => {{}} }}\n{RUN}"
        );
        assert_eq!(
            errors(&[
                ("p/main.sq", &main),
                ("p/a.sq", "pub enum E { On { x: Int }, Off }"),
                ("p/b.sq", "pub record On { x: Int }"),
            ]),
            Vec::<String>::new()
        );
        // A let or a for that takes a record apart uses its name, in a
        // module's top level too.
        let main = format!(
            "use @/a/{{sum, x}}\nuse @/b/On as Lit\nlet Lit {{ x: here }} = Lit.new()\nfor Lit {{ x: at }} in [Lit.new()] {{ print(at, here, sum(), x) }}\n{RUN}"
        );
        let a = "use @/b/On\nlet On { x: one } = On.new()\npub let x = one + 1\npub fn sum() -> Int {\n    let On { x: y } = On.new()\n    x + y + one\n}\n";
        assert_eq!(
            errors(&[("p/main.sq", &main), ("p/a.sq", a), ("p/b.sq", on)]),
            Vec::<String>::new()
        );
    }

    /// A module's lets are set in order, those of the modules it uses
    /// first; one that needs a later one is an error, not a trap.
    #[test]
    fn a_let_cannot_need_a_later_one() {
        assert_eq!(
            one(
                "use @/a/x\nprint(x)",
                "pub let x = f()\nfn f() -> Int { g() }\nfn g() -> Int { y }\nlet y = f() + 1"
            ),
            "p/a.sq:1:1: a/x is set before a/y (line 4), which a/f reads: define a/y first"
        );
        // What == runs, itself or in a function.
        let name = "class Name { n: Int }\nimpl Eq for Name { fn eq(self, o: Name) -> Bool { self.n % base == o.n % base } }";
        let same = "Name { n: 1 } == Name { n: 11 }";
        assert_eq!(
            one(
                "use @/a/x\nprint(x)",
                &format!("{name}\npub let x = {same}\nlet base = 10")
            ),
            "p/a.sq:3:1: a/x is set before a/base (line 4), which a/Name.eq reads: define a/base first"
        );
        assert_eq!(
            one(
                "use @/a/x\nprint(x)",
                &format!("{name}\npub let x = f()\nfn f() -> Bool {{ {same} }}\nlet base = 10")
            ),
            "p/a.sq:3:1: a/x is set before a/base (line 5), which a/f reads: define a/base first"
        );
        let main = "use @/a/x\nprint(x)\n";
        let circle_in = |main: &str, b: &str| {
            errors(&[
                ("p/main.sq", &format!("{main}{RUN}")),
                ("p/a.sq", "use @/b/y\npub let x = y + 1\npub fn f() -> Int { x }"),
                ("p/b.sq", b),
            ])
        };
        let circle = |b: &str| circle_in(main, b);
        let direct = circle("use @/a/x\nlet z = x\npub let y = z");
        assert_eq!(
            direct,
            [
                "p/b.sq:2:9: a/x is not set yet when this reads it: define that first, or if two modules' lets need each other's, move one to a third module"
            ]
        );
        let found = circle("use @/a/f\npub let y = f()");
        assert_eq!(
            found,
            ["p/b.sq:2:1: b/y is set before a/x (line 2 of p/a.sq), which a/f reads: define a/x first"]
        );
        assert_eq!(
            circle_in(
                "use @/a/x\nuse @/b/g\nprint(x, g())\n",
                "use @/a/f\npub let y = one()\npub fn g() -> Int { f() + z }\nlet z = one()\nfn one() -> Int { 1 }"
            ),
            Vec::<String>::new()
        );
    }

    /// What a message says to write is what the file can write.
    #[test]
    fn copies_are_asked_for_by_the_file_s_own_names() {
        assert_eq!(
            one(
                "use @/a/all\nprint(all())",
                "var xs = [1]\npub fn all() -> List<Int> { var all = xs\nall.push(2)\nall }"
            ),
            "p/a.sq:2:29: xs is a global var, so what it holds stays in it: keep a copy: list(xs)"
        );
    }

    /// A service's errors are all listed too, where they are.
    #[test]
    fn a_service_s_errors_are_all_listed() {
        let found = errors(&[
            (
                "p/main.sq",
                "use @/a/nope\nuse @/z/F\nprovide P {\n    fn f() -> U32 { priv() }\n}\n",
            ),
            ("p/a.sq", "record R { x: Int }\npub fn g() -> R { R { x: 1 } }"),
        ]);
        assert_eq!(found.len(), 3, "{found:#?}");
    }

    /// Errors are where the person sees them: the file and its line, and
    /// so are the lines a message names.
    #[test]
    fn errors_are_placed_in_their_files() {
        let run = format!("use @/a/f\nprint(f())\n{RUN}");
        let found = errors(&[
            ("p/main.sq", &run),
            (
                "p/a.sq",
                "use @/b/c/g\n\npub fn f() -> Int {\n    let s: Str = g()\n    1\n}\n",
            ),
            (
                "p/b/c.sq",
                "// One.\npub fn g() -> Int {\n    let x = 1\n    2\n}\n",
            ),
        ]);
        assert_eq!(found.len(), 2, "{found:#?}");
        assert!(found[0].starts_with("p/a.sq:4:18: "), "{found:#?}");
        assert!(
            found[1].starts_with("p/b/c.sq:3:5: x is never used"),
            "{found:#?}"
        );
        // A syntax error, alone.
        let found = errors(&[("p/main.sq", &run), ("p/a.sq", "\npub fn f( -> Int {\n")]);
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(found[0].starts_with("p/a.sq:2:"), "{found:#?}");
        // Code in two files that is the same.
        let body = "    print(1)\n    print(\"b\")\n    print(3)\n    print(\"d\")\n    print(5)\n    6\n";
        let found = errors(&[
            (
                "p/main.sq",
                &format!("use @/a/f\nuse @/b/g\nprint(f(), g())\n{RUN}"),
            ),
            ("p/a.sq", &format!("pub fn f() -> Int {{\n{body}}}\n")),
            ("p/b.sq", &format!("// One.\npub fn g() -> Int {{\n{body}}}\n")),
        ]);
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(found[0].starts_with("p/b.sq:3:1: "), "{found:#?}");
        assert!(found[0].contains("of p/a.sq"), "{found:#?}");
    }

    /// A program's interfaces are named by each file that calls them, and
    /// never by a library.
    #[test]
    fn each_file_names_the_interfaces_it_calls() {
        let main = |f: &str, call: &str| {
            format!(
                "use squire:clock/Timer\nuse {f}\nfn run(_args: List<Str>) -> Result<Nil, Str> {{\n    await Timer.wait_for(u64(1))\n    print({call})\n    Ok(nil)\n}}\n"
            )
        };
        let timer = "pub fn f() -> Int { await Timer.wait_for(u64(1))\n1 }\n";
        let files = |a: &str, call: &str| errors(&[("p/main.sq", &main("@/a/f", call)), ("p/a.sq", a)]);
        assert_eq!(
            files(&format!("use squire:clock/Timer\n{timer}"), "await f()"),
            Vec::<String>::new()
        );
        assert_eq!(
            files(timer, "await f()"),
            [
                "p/a.sq:1:27: Timer is an interface this file does not use, though another one does: add `use squire:clock/Timer` at the top of this file"
            ]
        );
        let other = files(
            &format!("use squire:clock/Timer as T\n{}", timer.replace("Timer", "T")),
            "await f()",
        );
        assert!(
            other[0].contains("uses squire:clock/Timer by another name"),
            "{other:?}"
        );
        let unused = files("use squire:clock/Timer\npub fn f() -> Int { 1 }\n", "f()");
        assert!(unused[0].starts_with("p/a.sq:1:1: "), "{unused:?}");
        // The library.
        let geo = |lib: &str| errors(&[("p/main.sq", &main("geo/f", "f()")), ("geo/lib.sq", lib)]);
        assert_eq!(geo("pub fn f() -> Int { 1 }"), Vec::<String>::new());
        let named = geo("pub fn f() -> Int { Timer.wait_for(u64(1))\n1 }");
        assert!(
            named[0].starts_with("geo/lib.sq:1:21: Timer is the program's, not this library's"),
            "{named:?}"
        );
        let used = geo("use squire:clock/Timer\npub fn f() -> Int { 1 }");
        assert!(
            used[0].starts_with("geo/lib.sq:1:1: a library uses no interfaces of its own"),
            "{used:?}"
        );
    }

    #[test]
    fn a_library_offers_what_its_root_does() {
        let main = |line: &str, code: &str| format!("{line}\nprint({code})\n{RUN}");
        let check = |line: &str, code: &str, lib: &str| {
            errors(&[
                ("p/main.sq", &main(line, code)),
                ("geo/lib.sq", lib),
                ("geo/a.sq", "pub fn f() -> Int { 1 }\npub record R { x: Int }\n"),
            ])
        };
        assert_eq!(
            check("use geo/g", "g()", "pub use @/a/f as g\n"),
            Vec::<String>::new()
        );
        // A module of the package can have the same name.
        let both = errors(&[
            (
                "p/main.sq",
                &main("use geo/f\nuse @/geo/f as mine", "f(), mine()"),
            ),
            ("p/geo.sq", "pub fn f() -> Int { 1 }"),
            ("geo/lib.sq", "pub fn f() -> Int { 2 }"),
        ]);
        assert_eq!(both, Vec::<String>::new());
        let inside = check("use geo/a/f", "f()", "");
        assert!(
            inside[0].starts_with("p/main.sq:1:1: geo is a library, and only what its lib.sq offers"),
            "{inside:?}"
        );
        let kept = check("use geo/f", "f()", "use @/a/f\npub fn h() -> Int { f() }");
        assert_eq!(kept, ["p/main.sq:1:1: geo/lib.sq has no item f; it offers h"]);
        // Its types are its own, and built-in ones everyone's.
        let with = |code: &str| check(&format!("use geo/R\n{code}"), "R { x: 1 }", "pub use @/a/R\n");
        assert!(with("fn R.twice(self) -> Int { self.x * 2 }")[0].contains("is not this package's"));
        assert_eq!(
            check(
                "use geo/R\ntrait T { fn t(self) -> Int }\nimpl T for R { fn t(self) -> Int { self.x } }",
                "R { x: 1 }.t()",
                "pub use @/a/R\n"
            ),
            Vec::<String>::new()
        );
        let lib = check(
            "use geo/g",
            "g()",
            "pub fn g() -> Int { 1 }\npub fn Int.twice(self) -> Int { self * 2 }",
        );
        assert!(
            lib[0].starts_with("geo/lib.sq:2:1: Int is not this package's"),
            "{lib:?}"
        );
        // Checked on its own, and not built.
        let dir = folder(&[
            GEO,
            (
                "geo/lib.sq",
                "pub fn f() -> Int { g() }\nfn g() -> Int { \"a\" }\n",
            ),
        ]);
        let source = Source::load(&dir.0.join("geo")).unwrap();
        assert_eq!(crate::diag::check_program(&source).len(), 1);
        let err = crate::wit::component(&source, &dir.0).unwrap_err();
        assert!(err.contains("is a library"), "{err}");
    }

    /// A block's `use` lines take types into its contract.
    #[test]
    fn a_block_takes_types_of_other_files() {
        let of = |main: &str, a: &str| errors(&[("p/main.sq", main), ("p/a.sq", a), ("p/b.sq", "")]);
        let a = "pub record R { x: Int }\npub class C { x: Int }\npub fn f() -> Int { 1 }\nrecord Own { x: Int }\n";
        let serves = |uses: &str| {
            let main = format!("provide P {{\n    {uses}\n    fn g() -> Int {{ 1 }}\n}}\n");
            let found = of(&main, a);
            assert_eq!(found.len(), 1, "{uses}: {found:#?}");
            found[0].clone()
        };
        assert_eq!(
            of(
                "provide P {\n    use @/a/R; fn g(r: R) -> R { r }\n}\n",
                "pub record R { x: Int }"
            ),
            Vec::<String>::new()
        );
        for (uses, error) in [
            (
                "use @/a/C",
                "p/main.sq:2:5: a block takes only records and enums from other files, and C is neither",
            ),
            (
                "use @/a/f",
                "p/main.sq:2:5: a block takes only records and enums from other files, and f is neither",
            ),
            ("use @/a/Own", "p/main.sq:2:5: Own is private to p/a.sq"),
            ("use @/a/Not", "p/main.sq:2:5: p/a.sq has no item Not"),
            ("use @/c/R", "p/main.sq:2:5: there is no module @/c"),
            (
                "use @/a/R as S",
                "p/main.sq:2:5: a contract's types go by their own names",
            ),
            (
                "use squire:clock/Timer",
                "p/main.sq:2:5: a use line in a block names types of the package's own",
            ),
            (
                "use @/a/R; use @/a/R",
                "p/main.sq:2:16: P.R is already a name in this file: a block has one type of a name",
            ),
            (
                "fn h() {}; use @/a/R",
                "p/main.sq:2:16: a use line goes at the top of the block",
            ),
        ] {
            let found = serves(uses);
            assert!(found.starts_with(error), "{uses}: {found}");
        }
        let given = |main: &str, a: &str, error: &str| {
            let found = of(main, a);
            assert!(found.len() == 1 && found[0].contains(error), "{main}: {found:#?}");
        };
        // One that the file's first lines name is not the contract's.
        given(
            "use @/a/R\nprovide P {\n    fn g(r: R) -> Int { r.x }\n}\n",
            a,
            "name it at the top of the block, with use @/a/R",
        );
        // Nor is what one that it takes holds.
        given(
            "provide P {\n    use @/a/R\n    fn g(r: R) -> Int { r.t.x }\n}\n",
            "pub record R { t: T }\npub record T { x: Int }\n",
            "name it at the top of the block, with use @/a/T",
        );
        given(
            "provide squire:random/Entropy {\n    use @/a/R\n    fn read(n: U32) -> Bytes { bytes([]) }\n}\n",
            a,
            "Entropy's types come with its contract, so this block has no use lines",
        );
        // It is the program's now, but each other file still names it.
        let main = "provide P {\n    use @/a/R\n    fn g(r: R) -> Int { r.x }\n}\n";
        let other = errors(&[
            ("p/main.sq", main),
            ("p/a.sq", a),
            ("p/b.sq", "pub fn h(r: R) -> Int { r.x }"),
        ]);
        assert_eq!(other.len(), 1);
        assert!(other[0].starts_with("p/b.sq:1:1: unknown type R"), "{other:?}");
        assert!(other[0].ends_with("add `use @/a/R`"), "{other:?}");
        // Another file can have one of the same name.
        let same = errors(&[
            (
                "p/main.sq",
                "use @/b/h\nprovide P {\n    use @/a/R\n    fn g(r: R) -> Int { r.x + h().byte_len() }\n}\n",
            ),
            ("p/a.sq", "pub record R { x: Int }"),
            (
                "p/b.sq",
                "record R { y: Str }\npub fn h() -> Str { R { y: \"a\" }.y }",
            ),
        ]);
        assert_eq!(same, Vec::<String>::new());
        // So can a type parameter, there or in a library; a built-in type's
        // name is taken everywhere.
        let generic = |param: &str| {
            errors(&[
                (
                    "p/main.sq",
                    "use geo/Box\nprovide P {\n    use @/a/R\n    fn g(r: R) -> R { Box { it: r }.it }\n}\n",
                ),
                ("p/a.sq", "pub record R { x: Int }\n"),
                (
                    "geo/lib.sq",
                    &format!("pub record Box<{param}> {{ it: {param} }}\n"),
                ),
            ])
        };
        assert_eq!(generic("R"), Vec::<String>::new());
        assert!(
            generic("Map")[0].contains("Map is a type: name"),
            "{:?}",
            generic("Map")
        );
        // A library's type can go by another name there, not in a contract.
        let renamed = errors(&[
            (
                "p/main.sq",
                "provide P {\n    use geo/S\n    fn g() -> Int { 1 }\n}\n",
            ),
            ("geo/lib.sq", "pub use @/a/R as S\n"),
            ("geo/a.sq", "pub record R { x: Int }\n"),
        ]);
        assert!(renamed[0].contains("S is another name of R"), "{renamed:?}");
    }

    /// Files of tests are only there for the tests: they are in no program,
    /// and nothing that uses the package sees them.
    #[test]
    fn files_of_tests_are_apart() {
        let dir = folder(&[
            P,
            GEO,
            ("geo/lib.sq", "pub fn one() -> Int { 1 }"),
            ("geo/lib_test.sq", "this is not even code"),
            ("p/main.sq", "use geo/one\nuse @/a/two\nprint(one() + two())"),
            ("p/a.sq", "pub fn two() -> Int { 2 }"),
            ("p/a_test.sq", "test \"two\" { assert_eq(two(), 2) }"),
            ("p/setup_test.sq", ""),
            ("alone.sq", "print(1)"),
            ("alone_test.sq", "test \"one\" { }"),
        ]);
        let names = |source: &Source| -> Vec<String> {
            source
                .all()
                .map(|file| file.path.replace(&format!("{}/", dir.0.display()), ""))
                .collect()
        };
        let source = Source::load(&dir.0.join("p")).unwrap();
        assert!(source.leaves_out_tests());
        assert_eq!(source.files.len(), 3);
        assert_eq!(crate::diag::check_program(&source), []);
        let all = [
            "p/main.sq",
            "p/a.sq",
            "geo/lib.sq",
            "p/a_test.sq",
            "p/setup_test.sq",
        ];
        let sorted = |mut names: Vec<String>| {
            names.sort();
            names
        };
        assert_eq!(
            sorted(names(&source.for_tests())),
            sorted(all.map(String::from).to_vec())
        );
        // Either file of a pair names both.
        for file in ["alone.sq", "alone_test.sq"] {
            let source = Source::load(&dir.0.join(file)).unwrap();
            assert_eq!(names(&source), ["alone.sq", "alone_test.sq"]);
            assert_eq!(source.files.len(), 1);
        }
        // One with nothing beside it is a file like any other.
        fs::write(dir.0.join("only_test.sq"), "print(1)").unwrap();
        let only = Source::load(&dir.0.join("only_test.sq")).unwrap();
        assert_eq!(names(&only), ["only_test.sq"]);
        let found = sources(&dir.0, &|path| path.ends_with("geo")).unwrap();
        let found: Vec<_> = found
            .iter()
            .map(|path| path.strip_prefix(&dir.0).unwrap().display().to_string())
            .collect();
        assert_eq!(sorted(found), ["alone.sq", "only_test.sq", "p"]);
    }

    /// What only tests use is an error, at its place, that says where it goes.
    #[test]
    fn what_only_tests_use_goes_with_them() {
        let test = "test \"t\" {\n    assert_eq(help(), 1)\n}\n";
        let only = |main: &str, a: &str, tests: &str| {
            errors(&[
                ("p/main.sq", &format!("{main}\n{RUN}")),
                ("p/a.sq", a),
                ("p/a_test.sq", tests),
            ])
        };
        assert_eq!(
            only("", "", &format!("fn help() -> Int {{ 1 }}\n{test}")),
            Vec::<String>::new()
        );
        assert_eq!(
            only("", "fn help() -> Int { deep() }\nfn deep() -> Int { 1 }", test),
            [
                "p/a.sq:1:1: only tests call help: move it to a_test.sq, with the tests that call it",
                "p/a.sq:2:1: only tests call deep: move it to a_test.sq, with the tests that call it",
            ]
        );
        assert_eq!(
            only(
                &format!("fn help() -> Int {{ 1 }}\n{test}"),
                "record R { x: Int }\nconst ONE = 1\nfn R.is_one(self) -> Bool { self.x == ONE }",
                "test \"r\" {\n    assert(R { x: 1 }.is_one(), \"one\")\n}\n"
            ),
            [
                "p/main.sq:1:1: only tests call help: move it to main_test.sq, with the tests that call it",
                "p/a.sq:1:1: only tests use R: move it to a_test.sq, with the tests that use it",
                "p/a.sq:2:1: only tests use ONE: move it to a_test.sq, with the tests that use it",
                "p/a.sq:3:1: only tests call R.is_one: move it to a_test.sq, with the tests that call it",
            ]
        );
        // What the program also uses is its own.
        let used = "pub fn help() -> Int { ONE }\nconst ONE = 1\n";
        assert_eq!(
            only("use @/a/help\nlet x = help()\nprint(x)", used, test),
            Vec::<String>::new()
        );
        // What nothing uses goes first, before what it calls.
        assert_eq!(
            only("", "fn help() -> Int { 1 }\nfn nobody() -> Int { help() }", test),
            ["p/a.sq:2:1: nothing calls nobody: call it, or delete it"]
        );
        // A library offers its pub items to others.
        let library = |a: &str| errors(&[("p/lib.sq", a), ("p/lib_test.sq", test)]);
        assert_eq!(library("pub fn help() -> Int { 1 }"), Vec::<String>::new());
        assert_eq!(
            library("fn help() -> Int { 1 }"),
            ["p/lib.sq:1:1: only tests call help: move it to lib_test.sq, with the tests that call it"]
        );
        // Calls of a trait's methods need not name the type they are for.
        let marks = "trait Loud { fn loud(self) -> Str }\nconst MARK = \"!\"\nimpl Loud for Str { fn loud(self) -> Str { \"{self}{MARK}\" } }\npub fn help() -> Int { \"a\".loud().byte_len() - MARK.byte_len() }\n";
        let marked = |a: &str| {
            errors(&[
                ("p/lib.sq", a),
                (
                    "p/lib_test.sq",
                    "test \"t\" { assert_eq(\"a\".loud(), \"a{MARK}\") }\n",
                ),
            ])
        };
        assert_eq!(marked(marks), Vec::<String>::new());
        assert_eq!(
            marked(&marks.replace(" - MARK.byte_len()", "")),
            Vec::<String>::new()
        );
    }

    /// The checks over the whole file hold files of tests too.
    #[test]
    fn files_of_tests_are_checked_as_a_whole() {
        let body =
            "    var n = 0\n    n += 1\n    n += 2\n    n += 3\n    n += 4\n    n += 5\n    n += 6\n    n\n";
        let tests = format!(
            "fn one() -> Int {{\n{body}}}\nfn two() -> Int {{\n{body}}}\nfn bad(n: Int) -> Int ensures result > 5 {{ let _ = n; 3 }}\ntest \"t\" {{ assert_eq(one() + bad(1), two()) }}\n"
        );
        for (root, tests_of) in [("p/lib.sq", "p/lib_test.sq"), ("p/main.sq", "p/main_test.sq")] {
            let code = if root == "p/lib.sq" { "" } else { RUN };
            let found = errors(&[(root, code), (tests_of, &tests)]);
            assert_eq!(found.len(), 2, "{found:#?}");
            assert!(found[0].contains("repeat lines"), "{found:#?}");
            assert!(found.iter().all(|d| d.starts_with(tests_of)), "{found:#?}");
        }
    }
}
