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
//! imports nothing. The image build joins the two into one component
//! (`tools/mkimage/src/squire.rs`); nothing in the package's code says so,
//! and without the line, the interface is an import like any other.
//!
//! A module's names are its own. What it marks `pub`, the other files of
//! the package can use, by its path from the package's root:
//!
//! ```text
//! use @/commands/ls/run as ls
//! use @/url/{Url, encode}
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
//! Only the root has top-level code that runs. A module's `let`s and
//! `var`s are set before the root's code, those of the modules it uses
//! first. A `use` line naming a WIT interface (`use squire:net/Egress`)
//! goes in each file that calls it, and the package's component imports
//! them all; a library has none, so using one never gives a program a new
//! way out: it works with what its caller passes it.
//!
//! [`Source`] is a file, or a package's files. [`Source::read`] makes one
//! program of them: each file is parsed by itself, each of its names is
//! replaced by the one thing it means (`url/Url`, `squire:http/get`; the
//! root's keep theirs), and all of it becomes one block, which the checker,
//! the interpreter and the compiler take as they take any other. So there
//! is one implementation of modules, and neither engine knows of them.
//! Lines are numbered through all the files, the root's first;
//! [`Source::locate`] and [`Source::place`] say which file's line one is.

use crate::ast::{
    At, Block, Expr, Fake, FieldsPattern, FnDef, Holds, ImplDef, Pattern, Piece, Pos, Stmt, StmtKind, Target,
    TraitDef, TypeBody, TypeDef, TypeExpr,
};
use crate::data::Schema;
use crate::diag::{DATA_FILE, Diagnostic, Kind};
use crate::lexer::Tok;
use crate::module::{FileHeader, Header, ModuleUse, Package, Use, file_header};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::{Range, RangeInclusive};
use std::rc::Rc;

/// The manifest's name, in a package's folder.
pub const MANIFEST: &str = "package.sqd";
/// The root file of a package that builds to a component.
pub const MAIN: &str = "main";
/// The root file of a library.
pub const LIB: &str = "lib";

/// A name's own part, without the module it is in: `Url` for
/// `squire:http/Url`, as a value of the type shows when it is printed.
pub fn own_name(name: &str) -> &str {
    name.rsplit_once('/').map_or(name, |(_, own)| own)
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
    Diagnostic::coded(Kind::Type, &DATA_FILE, pos, why)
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
    /// The program's own package first; none for a file on its own.
    packages: Vec<Member>,
    /// Whether the package is a library.
    library: bool,
    /// Whether it is read to run its tests: with its fakes, which nothing
    /// else has ([`Source::for_tests`]).
    testing: bool,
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
            files: vec![File {
                path: String::new(),
                package: 0,
                module: String::new(),
                text: text.into(),
            }],
            packages: Vec::new(),
            library: false,
            testing: false,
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
    /// Every file's code, with each name replaced by the thing it means:
    /// the modules' lets, each module's after those of the modules it
    /// uses, then the rest of the modules, and the root last.
    pub block: Block,
    /// Every file's text, the root first, with header lines blanked: the
    /// text the lines of `block` are lines of.
    pub text: String,
    /// Where a package file's rewrite moved code within its lines
    /// ([`crate::export::rewrite`]).
    pub shifts: Vec<crate::export::Shift>,
    /// What a package file defines and serves.
    pub exports: Option<crate::export::Exports>,
    /// The methods only their own file can call.
    pub private: Private,
    /// The fakes in `block`, if it was read for its tests.
    pub fakes: Vec<Faked>,
    /// Whether the files have fakes, whatever it was read for.
    pub has_fakes: bool,
}

/// A fake whose code is in a [`Read`]'s block.
pub struct Faked {
    /// The interface, as the program calls it.
    pub name: Rc<str>,
    pub pos: Pos,
    /// Its functions (`Egress.connect`), and where they are.
    pub fns: Vec<(Rc<str>, Pos)>,
    /// The types it defines, but for those of its own, which have the names
    /// of what its file defines.
    pub types: Vec<FakedType>,
    /// Whether it has a function `available() -> Bool`.
    pub says_available: bool,
}

/// The methods not marked `pub`, by global name, each with the lines of
/// the file it is in, which is all that can call it.
pub type Private = HashMap<Rc<str>, Range<u32>>;

/// Why a [`Source`] is not a program.
pub enum Wrong {
    /// It does not parse: one error.
    Syntax(Diagnostic),
    /// Its modules do not fit together: every error.
    Modules(Vec<Diagnostic>),
    /// Something else, as a message (`syntax error: line 3: ...`).
    Message(String),
}

impl Wrong {
    /// The first error, as a message.
    pub fn message(self) -> String {
        match self {
            Wrong::Syntax(d) => d.text(),
            Wrong::Modules(found) => found[0].text(),
            Wrong::Message(message) => message,
        }
    }

    pub fn diagnostics(self) -> Vec<Diagnostic> {
        match self {
            Wrong::Syntax(d) => vec![d],
            Wrong::Modules(found) => found,
            Wrong::Message(message) => vec![Diagnostic::from_message(&message)],
        }
    }
}

impl From<String> for Wrong {
    fn from(message: String) -> Wrong {
        Wrong::Message(message)
    }
}

/// A file's code that calls WIT interfaces, for the check of its `use`
/// lines.
pub struct Calls {
    /// The code, header lines blanked, at the lines it has in the program.
    pub code: String,
    pub uses: Vec<Use>,
    /// The names its `use` lines take from modules.
    pub names: Vec<String>,
}

impl Source {
    /// The same files, to read as their tests run: a `fake` takes the place
    /// of the interface it names. (For anything else the fakes are left
    /// out, and with them the tests, which may use them.)
    pub fn for_tests(&self) -> Source {
        Source {
            testing: true,
            ..self.clone()
        }
    }

    pub fn is_for_tests(&self) -> bool {
        self.testing
    }

    /// Whether it is a package that is a library.
    pub fn is_library(&self) -> bool {
        self.library
    }

    /// The root file's path, if it was read from disk.
    pub fn path(&self) -> &str {
        &self.files[0].path
    }

    /// The first line of each file, in the numbering through all of them,
    /// less one.
    fn bases(&self) -> Vec<usize> {
        let mut base = 0;
        self.files
            .iter()
            .map(|file| {
                let this = base;
                // One more, so that a file's end is a line of its own.
                base += file.text.lines().count() + 1;
                this
            })
            .collect()
    }

    /// The file a line is in, and its line there.
    fn line(&self, line: u32) -> Option<(usize, u32)> {
        let bases = self.bases();
        let file = bases.iter().rposition(|&b| b < line as usize)?;
        Some((file, line - bases[file] as u32))
    }

    /// Each file's header: the lines naming what it is and uses.
    fn headers(&self) -> Result<Vec<FileHeader>, String> {
        let bases = self.bases();
        let mut out = Vec::new();
        for (file, base) in self.files.iter().zip(bases) {
            let header = file_header(&file.text, base)?;
            let at = |line: usize, why: String| Err(format!("type error: line {line}: {why}"));
            if self.packages.is_empty() {
                if let Some(one) = header.modules.first() {
                    return at(
                        one.line,
                        "a use line names an item of a module only in a package, a folder with a package.sqd, and this file is not in one".into(),
                    );
                }
                out.push(header);
                continue;
            }
            let root = file.module.is_empty();
            let in_library = file.package > 0 || self.library;
            match &header.header {
                Header::Package(package, _) => {
                    return at(
                        package.line,
                        "the package's name is in its manifest, package.sqd: take this line out".into(),
                    );
                }
                Header::World(_) if in_library || !root => {
                    return at(
                        base + 1,
                        "only a package's main.sq names a world: this file is a part of whatever uses it"
                            .into(),
                    );
                }
                Header::Uses(uses) if in_library => {
                    return at(
                        uses[0].line,
                        "a library uses no interfaces of its own: it works with what its caller passes it (a function that reads, say), so using it gives a program no new way out".into(),
                    );
                }
                _ => {}
            }
            if let Some(one) = header.modules.iter().find(|m| m.public)
                && !(root && in_library)
            {
                return at(
                    one.line,
                    "only a library's lib.sq passes on names with pub use: use the module that defines it"
                        .into(),
                );
            }
            out.push(header);
        }
        Ok(out)
    }

    /// What it is: what the root file's first lines say, with a package's
    /// name from its manifest, and every interface its files use.
    pub fn header(&self) -> Result<Header, String> {
        self.header_of(&self.headers()?)
    }

    fn header_of(&self, headers: &[FileHeader]) -> Result<Header, String> {
        let root = &headers[0];
        let Some(member) = self.packages.first() else {
            return Ok(root.header.clone());
        };
        if self.library {
            return Ok(Header::Program);
        }
        let mut uses: Vec<Use> = Vec::new();
        for one in headers.iter().flat_map(|h| h.header.uses()) {
            for (name, alias) in &one.interfaces {
                let same = |u: &&Use| u.package == one.package && u.interfaces[0].0 == *name;
                if let Some(other) = uses
                    .iter()
                    .filter(same)
                    .find(|u| u.interfaces[0].1 == *alias && u.external_id == one.external_id)
                {
                    if other.optional != one.optional {
                        return Err(format!(
                            "type error: line {}: line {} says otherwise about whether {} is optional: a package can do without it, or not",
                            one.line,
                            other.line,
                            one.path(name)
                        ));
                    }
                    if other.version != one.version {
                        return Err(format!(
                            "type error: line {}: line {} uses another version of {}: a package uses one",
                            one.line,
                            other.line,
                            one.path(name)
                        ));
                    }
                    continue;
                }
                // Another name for it, in another file: one import has one
                // name. (A file can import it twice, for two things.)
                if one.external_id.is_none()
                    && let Some(other) = uses.iter().filter(same).find(|u| u.external_id.is_none())
                    && self.line(other.line as u32).map(|l| l.0) != self.line(one.line as u32).map(|l| l.0)
                {
                    return Err(format!(
                        "type error: line {}: line {} uses {} by another name: a package calls an interface the same in every file",
                        one.line,
                        other.line,
                        one.path(name)
                    ));
                }
                uses.push(Use {
                    interfaces: vec![(name.clone(), alias.clone())],
                    ..one.clone()
                });
            }
        }
        if let Header::World(world) = &root.header {
            if let Some(one) = uses.first() {
                return Err(format!(
                    "type error: line {}: main.sq names a world, which says what the package imports: take this line out, and call the interface from main.sq",
                    one.line
                ));
            }
            return Ok(Header::World(world.clone()));
        }
        let serves = crate::export::code_tokens(&root.code).is_some_and(|tokens| {
            tokens
                .iter()
                .any(|t| matches!(t.tok, Tok::Provide | Tok::Interface))
        });
        Ok(match serves {
            true => Header::Package(member.manifest.package.clone(), uses),
            false => Header::Uses(uses),
        })
    }

    /// The root file's code, header lines blanked.
    pub(crate) fn root_code(&self) -> Result<String, String> {
        Ok(self.headers()?.remove(0).code)
    }

    /// Each of the program's own files that is not a library's, for the
    /// check of its `use` lines.
    pub fn calls(&self) -> Result<Vec<Calls>, String> {
        let bases = self.bases();
        let mut headers = self.headers()?;
        if matches!(self.header_of(&headers)?, Header::Package(..)) {
            headers[0].code = crate::export::rewrite(&headers[0].code)?.0;
        }
        let own = self.files.iter().zip(headers).zip(bases);
        Ok(own
            .filter(|((file, _), _)| file.package == 0)
            .map(|((_, header), base)| Calls {
                code: "\n".repeat(base) + &header.code,
                uses: header.header.uses().to_vec(),
                names: header
                    .modules
                    .iter()
                    .flat_map(|m| &m.items)
                    .map(|(name, alias)| alias.clone().unwrap_or_else(|| name.clone()))
                    .collect(),
            })
            .collect())
    }

    /// Whether the program's code (not its tests') calls `print`, which
    /// needs the console.
    pub fn prints(&self) -> Result<bool, String> {
        Ok(self.headers()?.iter().any(|header| {
            crate::export::program_tokens(&header.code).is_some_and(|tokens| {
                tokens.windows(2).any(|w| {
                    matches!(&w[0].tok, Tok::Ident(name) if &**name == "print") && w[1].tok == Tok::LParen
                })
            })
        }))
    }

    /// The files as one program. `world` names what the program's imports
    /// define (types and interfaces), once that is known: a library cannot
    /// name them.
    pub fn read(&self, world: &HashSet<String>) -> Result<Read, Wrong> {
        let headers = self.headers()?;
        let header = self.header_of(&headers)?;
        let bases = self.bases();
        let mut shifts = Vec::new();
        let mut exports = None;
        let mut text = String::new();
        let mut blocks = Vec::new();
        let mut fakes = Vec::new();
        for (i, (file, base)) in headers.iter().zip(&bases).enumerate() {
            let mut code = file.code.clone();
            if i == 0 && matches!(header, Header::Package(..)) {
                let (rewritten, made) = crate::export::rewrite(&code)?;
                code = rewritten;
                shifts = made.shifts.clone();
                exports = Some(made);
            }
            // In a package, all but main.sq are for others to use.
            let shared = !self.packages.is_empty() && (i > 0 || self.library);
            let (block, faked) = crate::parser::parse_file(&code, *base as u32 + 1, shared).map_err(|e| {
                let mut d = Diagnostic::syntax(&e);
                d.col = crate::export::unshift(&shifts, d.line, d.col);
                Wrong::Syntax(d)
            })?;
            blocks.push(block);
            fakes.extend(faked.into_iter().map(|fake| (i, fake)));
            while text.matches('\n').count() < *base {
                text.push('\n');
            }
            text.push_str(&code);
        }
        let has_fakes = !fakes.is_empty();
        let (fakes, faked_lines) = self.place_fakes(&header, fakes, &mut blocks, world)?;
        let mut private = Private::new();
        if !self.packages.is_empty() {
            let mut modules = Modules::new(self, &headers, &bases, world);
            modules.faked = faked_names(&fakes);
            modules.faked_types = fakes.iter().flat_map(|f| &f.types).map(|t| t.pos).collect();
            modules.left_out = has_fakes && !self.testing;
            modules.collect(&blocks);
            modules.imports();
            for (i, block) in blocks.iter_mut().enumerate() {
                modules.file(i, block);
            }
            if !modules.errors.is_empty() {
                let mut found: Vec<Diagnostic> = modules
                    .errors
                    .into_iter()
                    .map(|(pos, message)| {
                        let mut d = Diagnostic::new(crate::diag::Kind::Type, pos, message);
                        d.col = crate::export::unshift(&shifts, d.line, d.col);
                        d
                    })
                    .collect();
                found.sort_by_key(|d| (d.line, d.col));
                found.dedup();
                return Err(Wrong::Modules(found));
            }
            private = modules.private;
            let order = modules.order;
            let mut all: Vec<Option<Block>> = blocks.into_iter().map(Some).collect();
            let (mut lets, mut rest) = (Vec::new(), Vec::new());
            for i in order {
                let stmts = all[i].take().expect("each file once").stmts;
                if i == 0 && !self.library {
                    rest.extend(stmts);
                    continue;
                }
                // Every module's lets go before the functions, so that any
                // function can use any let, also of a module in a circle
                // with its own.
                let is_let = |s: &Stmt| matches!(s.kind, StmtKind::Let(..) | StmtKind::Unpack(..));
                let (values, others): (Vec<_>, Vec<_>) = stmts.into_iter().partition(is_let);
                lets.extend(values);
                rest.extend(others);
            }
            lets.append(&mut rest);
            blocks = vec![Block { stmts: lets }];
        }
        // What a fake holds is set before the package's own lets, so that
        // they can call it, but after its libraries', which it can use.
        if !fakes.is_empty() {
            blocks[0].stmts.sort_by_key(|s| match s.kind {
                StmtKind::Let(..) | StmtKind::Unpack(..) if !self.is_own(s.pos.line) => 0,
                StmtKind::Let(..) | StmtKind::Unpack(..)
                    if faked_lines.iter().any(|lines| lines.contains(&s.pos.line)) =>
                {
                    1
                }
                _ => 2,
            });
        }
        Ok(Read {
            header,
            block: blocks.remove(0),
            text,
            shifts,
            exports,
            private,
            fakes,
            has_fakes,
        })
    }

    /// Put the code of `fakes`, each with the file it is in, in that file's
    /// block; or if this is not read for its tests, leave out the tests.
    /// Also the lines of each fake.
    fn place_fakes(
        &self,
        header: &Header,
        fakes: Vec<(usize, Fake)>,
        blocks: &mut [Block],
        world: &HashSet<String>,
    ) -> Result<(Vec<Faked>, Vec<RangeInclusive<u32>>), Wrong> {
        let wrong =
            |pos: Pos, message: String| Err(Wrong::Modules(vec![Diagnostic::new(Kind::Type, pos, message)]));
        if let Some((_, fake)) = fakes.first()
            && *header == Header::Program
        {
            return wrong(fake.pos, crate::parser::NO_FAKES.into());
        }
        let (mut placed, mut lines): (Vec<Faked>, _) = (Vec::new(), Vec::new());
        for (file, fake) in &fakes {
            if let Some(other) = placed.iter().find(|f| f.name == fake.name) {
                return wrong(
                    fake.pos,
                    format!(
                        "the package has two fakes of {}: one is on line {}",
                        fake.name, other.pos.line
                    ),
                );
            }
            if self.files[*file].package > 0 {
                return wrong(fake.pos, crate::parser::NO_FAKES.into());
            }
            let (mut fns, mut types) = (Vec::new(), Vec::new());
            let mut says_available = false;
            for stmt in &fake.stmts {
                match &stmt.kind {
                    StmtKind::Fn(def) => {
                        let name = def.name.clone().expect("named");
                        let gives_bool =
                            matches!(&def.ret, Some(TypeExpr::Named(ret, _)) if &**ret == "Bool");
                        says_available |= name.ends_with(".available") && def.params.is_empty() && gives_bool;
                        fns.push((name, stmt.pos));
                    }
                    StmtKind::Type(def) if world.contains(&*def.name) => types.push(FakedType {
                        name: def.name.clone(),
                        pos: stmt.pos,
                        is_resource: matches!(def.body, TypeBody::Resource(_)),
                    }),
                    _ => {}
                }
            }
            placed.push(Faked {
                name: fake.name.clone(),
                pos: fake.pos,
                fns,
                types,
                says_available,
            });
            lines.push(fake.pos.line..=fake.end);
        }
        if !self.testing {
            if !fakes.is_empty() {
                let is_test = |s: &Stmt| matches!(s.kind, StmtKind::Test(..));
                blocks.iter_mut().for_each(|b| b.stmts.retain(|s| !is_test(s)));
            }
            return Ok((Vec::new(), Vec::new()));
        }
        for (file, fake) in fakes {
            blocks[file].stmts.extend(fake.stmts);
        }
        Ok((placed, lines))
    }

    /// `block`'s statements in line order, those of the program's own
    /// package only: what the check for duplicate code reads. (A library's
    /// are checked with the library.)
    pub fn own_code(&self, mut block: Block) -> Block {
        block.stmts.retain(|s| self.is_own(s.pos.line));
        block.stmts.sort_by_key(|s| s.pos.line);
        block
    }

    /// Whether a line is in the program's own package, not a library's.
    pub fn is_own(&self, line: u32) -> bool {
        self.line(line)
            .is_some_and(|(file, _)| self.files[file].package == 0)
    }

    /// Where a line is, as the person knows it: a file and a line of it.
    /// For a file on its own, its path and the same line.
    pub fn place_line(&self, line: u32) -> (&str, u32) {
        match self.line(line) {
            Some((file, line)) => (&self.files[file].path, line),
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
            .map(|rest| rest.split([' ', '(']).next().unwrap_or_default())
            .or_else(|| {
                let before = message.split_once(" is not defined")?.0;
                before.rsplit(' ').next()
            });
        let Some(name) = missing.filter(|_| !self.packages.is_empty()) else {
            return message.into();
        };
        let own = self
            .files
            .iter()
            .filter(|f| f.package == 0 && !f.module.is_empty());
        let mut found: Vec<String> = own
            .filter(|file| {
                crate::export::code_tokens(&file.text).is_some_and(|tokens| {
                    tokens
                        .windows(3)
                        .any(|w| w[0].tok == Tok::Pub && matches!(&w[2].tok, Tok::Ident(n) if **n == *name))
                })
            })
            .map(|file| format!("`use @/{}/{name}`", file.module))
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

/// The names in the program that `fakes` stand in for: the interfaces and
/// their types, which are no file's own.
fn faked_names(fakes: &[Faked]) -> HashSet<Rc<str>> {
    let types = fakes.iter().flat_map(|f| &f.types).map(|t| t.name.clone());
    fakes.iter().map(|f| f.name.clone()).chain(types).collect()
}

/// Something a file defines at its top level: a function, a variable, a
/// trait or a type.
#[derive(Debug, Clone)]
struct Item {
    /// Its name in the whole program.
    global: Rc<str>,
    public: bool,
    /// An enum's cases, and whether each has named fields.
    cases: Vec<(Rc<str>, bool)>,
}

/// What a name in a file means.
#[derive(Debug, Clone)]
struct Meaning {
    global: Rc<str>,
    /// The name its `use` line gives, if one does: noted once the file
    /// uses it.
    import: Option<Rc<str>>,
}

/// An enum with a case of some name, as a file knows it.
#[derive(Debug, Clone)]
struct Owned {
    /// The enum's name there.
    owner: Rc<str>,
    /// What the case means.
    case: Meaning,
    /// Whether the case has named fields.
    fields: bool,
}

/// The files' names, resolved.
struct Modules<'a> {
    source: &'a Source,
    headers: &'a [FileHeader],
    bases: &'a [usize],
    world: &'a HashSet<String>,
    /// What each file defines.
    items: Vec<BTreeMap<Rc<str>, Item>>,
    /// What each file's names mean: its own items and its `use` lines'.
    scopes: Vec<HashMap<Rc<str>, Meaning>>,
    /// What the names of cases mean in each file: those of its own enums
    /// and of the enums it uses. They are apart from the other names, since
    /// a case can have a type's name (`Str(Str)`).
    cases: Vec<HashMap<Rc<str>, Vec<Owned>>>,
    /// The WIT interfaces some file uses, by the name it goes by.
    interfaces: HashMap<String, String>,
    /// The files, each after those it uses.
    order: Vec<usize>,
    private: Private,
    /// What the files' fakes stand in for ([`faked_names`]).
    faked: HashSet<Rc<str>>,
    /// Where the fakes define the types they stand in for.
    faked_types: HashSet<Pos>,
    /// Whether the files' tests and fakes were left out, which may be all
    /// that uses a name.
    left_out: bool,
    errors: Vec<(Pos, String)>,
}

impl<'a> Modules<'a> {
    fn new(
        source: &'a Source,
        headers: &'a [FileHeader],
        bases: &'a [usize],
        world: &'a HashSet<String>,
    ) -> Modules<'a> {
        let mut interfaces = HashMap::new();
        for one in headers.iter().flat_map(|h| h.header.uses()) {
            for (name, alias) in &one.interfaces {
                let ty = alias.clone().unwrap_or_else(|| crate::module::type_name(name));
                interfaces.insert(ty, one.path(name));
            }
        }
        Modules {
            source,
            headers,
            bases,
            world,
            items: Vec::new(),
            scopes: Vec::new(),
            cases: Vec::new(),
            interfaces,
            order: Vec::new(),
            private: Private::new(),
            faked: HashSet::new(),
            faked_types: HashSet::new(),
            left_out: false,
            errors: Vec::new(),
        }
    }

    fn error(&mut self, line: usize, message: String) {
        self.errors.push((Pos::line(line as u32), message));
    }

    /// The name of the item `name` of `file` in the whole program: the
    /// root's keep theirs, for the world to find.
    fn global(&self, file: usize, name: &str) -> Rc<str> {
        let File { package, module, .. } = &self.source.files[file];
        let mut out = String::new();
        if *package > 0 {
            out = format!("{}/", self.source.packages[*package].manifest.package.name);
        }
        if !module.is_empty() {
            out.push_str(&format!("{module}/"));
        }
        (out + name).into()
    }

    /// Note what each file defines.
    fn collect(&mut self, blocks: &[Block]) {
        for (i, block) in blocks.iter().enumerate() {
            let mut items = BTreeMap::new();
            let mut add = |name: &Rc<str>, public, cases| {
                let global = self.global(i, name);
                items.insert(
                    name.clone(),
                    Item {
                        global,
                        public,
                        cases,
                    },
                );
            };
            for stmt in &block.stmts {
                match &stmt.kind {
                    StmtKind::Let(name, ..) if &**name != "_" => add(name, stmt.public, Vec::new()),
                    StmtKind::Unpack(pattern, _) => {
                        pattern
                            .names()
                            .into_iter()
                            .for_each(|n| add(n, false, Vec::new()));
                    }
                    StmtKind::Fn(def) if def.receiver.is_none() => {
                        add(def.name.as_ref().expect("named"), stmt.public, Vec::new());
                    }
                    StmtKind::Trait(def) => add(&def.name, stmt.public, Vec::new()),
                    StmtKind::Type(def) if !self.faked_types.contains(&stmt.pos) => {
                        let cases = match &def.body {
                            TypeBody::Enum(cases) => cases
                                .iter()
                                .map(|(case, holds)| (case.clone(), matches!(holds, Holds::Fields(_))))
                                .collect(),
                            _ => Vec::new(),
                        };
                        add(&def.name, stmt.public, cases);
                    }
                    _ => {}
                }
            }
            self.items.push(items);
        }
    }

    /// The file a `use` line of `file` names a module of, or why not.
    fn target(&self, file: usize, one: &ModuleUse) -> Result<usize, String> {
        let files = &self.source.files;
        let package = files[file].package;
        let path = one.path.join("/");
        let member = &self.source.packages[package];
        if !one.own {
            let name = &one.path[0];
            let Some(&library) = member.libraries.get(name) else {
                let own = files.iter().any(|f| f.package == package && f.module == path);
                let known: Vec<&str> = member.libraries.keys().map(String::as_str).collect();
                return Err(format!(
                    "there is no library {name}{}",
                    match (own, known.is_empty()) {
                        (true, _) => format!(
                            "; the package's own module is @/{path}, like `use @/{path}/{}`",
                            one.items[0].0
                        ),
                        (_, true) =>
                            "; the manifest names none, and the package's own modules start with @/".into(),
                        _ => format!(
                            "; the manifest names {}, and the package's own modules start with @/",
                            known.join(", ")
                        ),
                    }
                ));
            };
            if one.path.len() > 1 {
                return Err(format!(
                    "{name} is a library, and only what its lib.sq offers can be used, like `use {name}/{}`",
                    one.items[0].0
                ));
            }
            let root = files
                .iter()
                .position(|f| f.package == library && f.module.is_empty());
            return Ok(root.expect("a library has a root"));
        }
        let found = files
            .iter()
            .position(|f| f.package == package && f.module == path);
        match found {
            Some(found) if found == file => {
                Err("this file is that module: its names need no use line".into())
            }
            Some(found) => Ok(found),
            None if path == MAIN || path == LIB => Err(format!(
                "no file can use {path}.sq: it is the root, which uses the others, so move what they share to a module"
            )),
            None => {
                let mut has: Vec<String> = files
                    .iter()
                    .filter(|f| f.package == package && !f.module.is_empty())
                    .map(|f| format!("@/{}", f.module))
                    .collect();
                has.sort_unstable();
                Err(format!(
                    "there is no module @/{path} (a use line gives the whole path from the package's folder, then an item){}",
                    match has.is_empty() {
                        true => "; the package has no others".into(),
                        false => format!("; there is {}", has.join(", ")),
                    }
                ))
            }
        }
    }

    /// The item `name` that `file`, a module or a library's root, offers to
    /// others.
    fn offered(&self, file: usize, name: &str) -> Result<Item, String> {
        let path = &self.source.files[file].path;
        // A library's root passes on what its `pub use` lines name.
        let passed = self.headers[file].modules.iter().filter(|m| m.public);
        for one in passed {
            for (item, alias) in &one.items {
                if alias.as_ref().unwrap_or(item) == name {
                    return self.offered(self.target(file, one)?, item);
                }
            }
        }
        let items = &self.items[file];
        match items.get(name) {
            Some(item) if item.public => Ok(item.clone()),
            Some(_) => Err(format!(
                "{name} is private to {path}: mark it pub there to use it here"
            )),
            None => {
                let owner = items
                    .iter()
                    .find(|(_, i)| i.cases.iter().any(|(c, _)| **c == *name));
                if let Some((owner, _)) = owner {
                    return Err(format!(
                        "{name} is a case of {owner}: use {owner}, which brings its cases along"
                    ));
                }
                let public = items.iter().filter(|(_, item)| item.public);
                let offers: Vec<&str> = public.map(|(name, _)| &**name).collect();
                Err(format!(
                    "{path} has no item {name}{}",
                    match offers.is_empty() {
                        true => ": nothing in it is pub".into(),
                        false => format!("; it offers {}", offers.join(", ")),
                    }
                ))
            }
        }
    }

    /// Work out what each file's names mean, and which files it uses.
    fn imports(&mut self) {
        let mut edges = Vec::new();
        for file in 0..self.source.files.len() {
            let mut scope: HashMap<Rc<str>, Meaning> = HashMap::new();
            let mut uses = Vec::new();
            let mut cases: HashMap<Rc<str>, Vec<Owned>> = HashMap::new();
            let mut define = |name: &Rc<str>, item: &Item, import: Option<Rc<str>>| {
                let prefix = &item.global[..item.global.len() - own_name(&item.global).len()];
                for (case, fields) in &item.cases {
                    let meaning = Meaning {
                        global: format!("{prefix}{case}").into(),
                        import: import.clone(),
                    };
                    let owned = Owned {
                        owner: name.clone(),
                        case: meaning,
                        fields: *fields,
                    };
                    cases.entry(case.clone()).or_default().push(owned);
                }
                let global = item.global.clone();
                scope.insert(name.clone(), Meaning { global, import }).is_none()
            };
            for (name, item) in &self.items[file] {
                define(name, item, None);
            }
            for one in &self.headers[file].modules {
                let target = match self.target(file, one) {
                    Ok(target) => target,
                    Err(why) => {
                        self.error(one.line, why);
                        continue;
                    }
                };
                uses.push(target);
                for (name, alias) in &one.items {
                    let item = match self.offered(target, name) {
                        Ok(item) => item,
                        Err(why) => {
                            self.error(one.line, why);
                            continue;
                        }
                    };
                    let here: Rc<str> = alias.as_ref().unwrap_or(name).as_str().into();
                    if !define(&here, &item, Some(here.clone())) {
                        self.errors.push((
                            Pos::line(one.line as u32),
                            format!(
                                "{here} is already a name in this file: give this one another, like `use {}/{name} as {}`",
                                one.from(),
                                match here.starts_with(|c: char| c.is_ascii_uppercase()) {
                                    true => format!("Other{here}"),
                                    false => format!("other_{here}"),
                                }
                            ),
                        ));
                    }
                }
            }
            self.cases.push(cases);
            self.scopes.push(scope);
            edges.push(uses);
        }
        // Every file, after those it uses; the root last.
        fn visit(file: usize, edges: &[Vec<usize>], seen: &mut [bool], order: &mut Vec<usize>) {
            if std::mem::replace(&mut seen[file], true) {
                return;
            }
            for &next in &edges[file] {
                visit(next, edges, seen, order);
            }
            order.push(file);
        }
        let mut seen = vec![false; edges.len()];
        for file in 0..edges.len() {
            visit(file, &edges, &mut seen, &mut self.order);
        }
        self.order.retain(|&file| file != 0);
        self.order.push(0);
    }

    /// Give each name in `block`, the code of `file`, its meaning.
    fn file(&mut self, file: usize, block: &mut Block) {
        let lines =
            self.bases[file] as u32 + 1..self.bases.get(file + 1).map_or(u32::MAX, |&next| next as u32 + 1);
        let mut names = Names {
            modules: self,
            file,
            scopes: Vec::new(),
            generics: Vec::new(),
            used: BTreeSet::new(),
            pos: Pos::line(lines.start),
        };
        for stmt in &mut block.stmts {
            names.top(stmt);
            if let StmtKind::Fn(def) = &stmt.kind
                && def.receiver.is_some()
                && !stmt.public
                && let name = def.name.clone().expect("named")
                && !name
                    .split_once('.')
                    .is_some_and(|(of, _)| names.modules.faked.contains(of))
            {
                names.modules.private.insert(name, lines.clone());
            }
        }
        let used = names.used;
        for one in &self.headers[file].modules {
            for (name, alias) in &one.items {
                let here = alias.as_ref().unwrap_or(name).as_str();
                // One with an error of its own has no meaning.
                let known = self.scopes[file].get(here).is_some_and(|m| m.import.is_some());
                if known && !one.public && !used.contains(here) && !self.left_out {
                    self.errors.push((
                        Pos::line(one.line as u32),
                        format!(
                            "the file takes {here} from {} but never uses it: take it out of the use line",
                            one.from()
                        ),
                    ));
                }
            }
        }
    }

    /// Which package the global name `name` is from; none if it is built
    /// in (or the world's).
    fn owner(&self, name: &str) -> Option<usize> {
        self.items
            .iter()
            .position(|items| items.get(own_name(name)).is_some_and(|i| *i.global == *name))
            .map(|file| self.source.files[file].package)
    }
}

/// Where a function is defined, for whose its name is.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Named {
    /// At the top level: the program's.
    Top,
    /// In a trait or an impl: the program's too, after its type's.
    Member,
    /// In a block, or a function value: its own.
    Locally,
}

/// A file's names, as [`Modules::file`] walks its code.
struct Names<'m, 'a> {
    modules: &'m mut Modules<'a>,
    file: usize,
    /// The local names around the code, innermost last.
    scopes: Vec<HashSet<Rc<str>>>,
    /// The type parameters around it.
    generics: Vec<Rc<str>>,
    /// The names of `use` lines it has used.
    used: BTreeSet<Rc<str>>,
    pos: Pos,
}

impl Names<'_, '_> {
    fn error(&mut self, message: String) {
        self.modules.errors.push((self.pos, message));
    }

    fn is_root(&self) -> bool {
        self.modules.source.files[self.file].module.is_empty()
    }

    fn package(&self) -> usize {
        self.modules.source.files[self.file].package
    }

    /// Replace `name`, which no local is, by what it means.
    fn global(&mut self, name: &mut Rc<str>) {
        if let Some(meaning) = self.modules.scopes[self.file].get(name).cloned() {
            self.used.extend(meaning.import);
            *name = meaning.global;
            return;
        }
        // The root's names are the program's, so one must not reach here
        // as if it were built in.
        let in_root = self.modules.source.files[0].module.is_empty() && self.file != 0;
        if in_root && self.modules.items[0].contains_key(name) {
            return self.is_the_root_s(name);
        }
        let library = self.package() > 0;
        if let Some(path) = self.modules.interfaces.get(&**name) {
            let own = self.modules.headers[self.file].header.uses();
            let named = own
                .iter()
                .flat_map(|u| &u.interfaces)
                .any(|(wit, alias)| alias.clone().unwrap_or_else(|| crate::module::type_name(wit)) == **name);
            if !named && !library {
                let path = path.clone();
                return self.error(format!(
                    "{name} is an interface this file does not use, though another one does: add `use {path}` at the top of this file"
                ));
            }
        }
        if library && (self.modules.world.contains(&**name) || self.modules.interfaces.contains_key(&**name))
        {
            self.error(format!(
                "{name} is the program's, not this library's: a library cannot name what its caller imports"
            ));
        }
    }

    fn is_the_root_s(&mut self, name: &str) {
        let path = self.modules.source.files[0].path.clone();
        self.error(format!(
            "{name} is in {path}, the root, which no other file can use: move it to a module"
        ));
    }

    /// Replace `name`, a case, by what it means.
    fn case(&mut self, name: &mut Rc<str>) {
        let known = self.modules.cases[self.file].get(name).cloned();
        match known.as_deref() {
            Some([Owned { case, .. }]) => {
                self.used.extend(case.import.clone());
                *name = case.global.clone();
            }
            Some([Owned { owner: a, .. }, Owned { owner: b, .. }, ..]) => self.error(format!(
                "{name} is a case of both {a} and {b}, which this file has: use one of them in a module of its own"
            )),
            _ => {
                let in_root = self.modules.source.files[0].module.is_empty() && self.file != 0;
                if in_root && self.modules.cases[0].contains_key(name) {
                    self.is_the_root_s(name);
                }
            }
        }
    }

    fn is_local(&self, name: &str) -> bool {
        self.scopes.iter().any(|s| s.contains(name))
    }

    /// Replace the name of a value: a local, a case, a function or
    /// variable, or a type (`Type(args)`).
    fn value(&mut self, name: &mut Rc<str>) {
        if !self.is_local(name) {
            self.name(name);
        }
    }

    /// Replace a name that no local is: a case's, or another's.
    fn name(&mut self, name: &mut Rc<str>) {
        let cases = self.modules.cases[self.file].get(name);
        let item = self.modules.scopes[self.file].get(name);
        match (cases, item) {
            (Some(cases), Some(item)) if cases.iter().any(|c| c.case.global != item.global) => {
                let owner = cases[0].owner.clone();
                self.used.extend(item.import.clone());
                self.used.extend(cases[0].case.import.clone());
                self.error(format!(
                    "{name} is a type and a case of {owner}, which this file both has: use one of them in a module of its own"
                ));
            }
            (_, Some(_)) => self.global(name),
            (Some(_), None) => self.case(name),
            (None, None) => {
                let root = self.modules.items[0].contains_key(name);
                match !root && self.modules.cases[0].contains_key(name) {
                    true => self.case(name),
                    false => self.global(name),
                }
            }
        }
    }

    /// The `Name` of `Name { ... }`, in code or a pattern: a record, or a
    /// case with named fields. A type can have the name of any other case.
    fn braced(&mut self, name: &mut Rc<str>) {
        let cases = self.modules.cases[self.file].get(name);
        let with_fields = cases.is_some_and(|cases| cases.iter().any(|c| c.fields));
        match self.modules.scopes[self.file].contains_key(name) && !with_fields {
            true => self.global(name),
            false => self.name(name),
        }
    }

    /// The `name` of `name.method(...)`: a type before a case, as only a
    /// type has static functions.
    fn receiver(&mut self, name: &mut Rc<str>) {
        let a_type = self.modules.scopes[self.file].contains_key(name)
            || self.modules.interfaces.contains_key(&**name)
            || crate::check::BUILT_IN_TYPES.contains(&&**name)
            || crate::check::COLLECTIONS.contains(&&**name);
        match a_type && !self.is_local(name) {
            true => self.global(name),
            false => self.value(name),
        }
    }

    fn define(&mut self, name: &Rc<str>) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.clone());
        }
    }

    /// Run `f` with a scope of its own.
    fn scoped(&mut self, f: impl FnOnce(&mut Self)) {
        self.scopes.push(HashSet::new());
        f(self);
        self.scopes.pop();
    }

    /// Run `f` with these type parameters.
    fn with_generics(&mut self, generics: &[Rc<str>], f: impl FnOnce(&mut Self)) {
        let outer = self.generics.len();
        self.generics.extend_from_slice(generics);
        f(self);
        self.generics.truncate(outer);
    }

    fn ty(&mut self, ty: &mut TypeExpr) {
        match ty {
            TypeExpr::Named(name, args) => {
                if !self.generics.contains(name) {
                    self.global(name);
                }
                args.iter_mut().for_each(|a| self.ty(a));
            }
            TypeExpr::Fn(params, ret) => {
                params.iter_mut().for_each(|p| self.ty(p));
                if let Some(ret) = ret {
                    self.ty(ret);
                }
            }
            TypeExpr::Tuple(parts) => parts.iter_mut().for_each(|p| self.ty(p)),
        }
    }

    fn bounds(&mut self, bounds: &mut [Vec<Rc<str>>]) {
        bounds.iter_mut().flatten().for_each(|b| self.global(b));
    }

    /// Fail if what others see of `what`, a `pub` item, names a type they
    /// cannot: one of this file's that is not `pub`.
    fn exposes(&mut self, what: &str, ty: &TypeExpr, generics: &[Rc<str>]) {
        match ty {
            TypeExpr::Named(name, args) => {
                let private = self.modules.items[self.file]
                    .get(name)
                    .is_some_and(|item| !item.public);
                if private && !generics.contains(name) {
                    self.error(format!(
                        "{what} is pub, but {name} in it is private to this file: mark {name} pub too"
                    ));
                }
                args.iter().for_each(|a| self.exposes(what, a, generics));
            }
            TypeExpr::Fn(params, ret) => {
                let parts = params.iter().chain(ret.as_deref());
                parts.for_each(|p| self.exposes(what, p, generics));
            }
            TypeExpr::Tuple(parts) => parts.iter().for_each(|p| self.exposes(what, p, generics)),
        }
    }

    /// What a `pub` statement shows others: only their types.
    fn exposed(&mut self, stmt: &StmtKind) {
        let bounds = |bounds: &[Vec<Rc<str>>]| -> Vec<TypeExpr> {
            let all = bounds.iter().flatten();
            all.map(|b| TypeExpr::Named(b.clone(), Vec::new())).collect()
        };
        let (name, types, generics): (Rc<str>, Vec<TypeExpr>, &[Rc<str>]) = match stmt {
            StmtKind::Let(name, ty, ..) => (name.clone(), ty.iter().cloned().collect(), &[]),
            StmtKind::Fn(def) => {
                let params = def.params.iter().filter_map(|p| p.ty.clone());
                let all = params.chain(def.ret.clone()).chain(def.receiver.clone());
                let all = all.chain(bounds(&def.bounds)).collect();
                (def.name.clone().expect("named"), all, &def.generics)
            }
            StmtKind::Type(def) => {
                let mut held: Vec<TypeExpr> = match &def.body {
                    TypeBody::Record(fields) => fields.iter().map(|(_, t)| t.clone()).collect(),
                    // A class's fields are its own code's business: others may
                    // hold what is in one, not name its type.
                    TypeBody::Class(_) | TypeBody::Resource(_) => Vec::new(),
                    TypeBody::Enum(cases) => cases
                        .iter()
                        .flat_map(|(_, holds)| holds.types().cloned())
                        .collect(),
                };
                held.extend(bounds(&def.bounds));
                (def.name.clone(), held, &def.generics)
            }
            StmtKind::Trait(def) => {
                for method in &def.methods {
                    let m = &method.def;
                    let what = m.name.as_deref().unwrap_or_default();
                    for ty in m.params.iter().filter_map(|p| p.ty.as_ref()).chain(&m.ret) {
                        self.exposes(what, ty, &m.generics);
                    }
                }
                return;
            }
            _ => return,
        };
        for ty in &types {
            self.exposes(&name, ty, generics);
        }
    }

    fn top(&mut self, stmt: &mut Stmt) {
        self.pos = stmt.pos;
        if stmt.public {
            self.exposed(&stmt.kind);
        }
        let root = self.is_root() && self.file == 0 && !self.modules.source.library;
        match &mut stmt.kind {
            StmtKind::Let(name, ty, value, _) => {
                if let Some(ty) = ty {
                    self.ty(ty);
                }
                self.expr(value);
                if &**name != "_" {
                    self.global(name);
                }
            }
            StmtKind::Unpack(pattern, value) => {
                self.expr(value);
                self.unpacked(pattern);
            }
            StmtKind::Fn(def) => self.function(fresh(def), Named::Top),
            StmtKind::Type(def) => self.type_def(fresh(def)),
            StmtKind::Trait(def) => self.trait_def(fresh(def)),
            StmtKind::Impl(def) => self.impl_def(fresh(def)),
            StmtKind::Test(_, body) => self.expr(body),
            kind if root => self.stmt(kind),
            _ => self.error(
                "a module's top level only defines things: nothing in it runs by itself, so put this in a function that main.sq calls".into(),
            ),
        }
    }

    /// The globals a top-level `let (a, b) = ...` defines, and the records it
    /// names.
    fn unpacked(&mut self, pattern: &mut Pattern) {
        match pattern {
            Pattern::Bind(name) => self.global(name),
            Pattern::Tuple(parts) => parts.iter_mut().for_each(|p| self.unpacked(p)),
            Pattern::Fields(FieldsPattern { name, fields, .. }) => {
                self.braced(name);
                fields.iter_mut().for_each(|(_, p)| self.unpacked(p));
            }
            _ => {}
        }
    }

    fn type_def(&mut self, def: &mut TypeDef) {
        let generics = def.generics.clone();
        self.with_generics(&generics, |n| {
            n.bounds(&mut def.bounds);
            match &mut def.body {
                TypeBody::Record(fields) => fields.iter_mut().for_each(|(_, t)| n.ty(t)),
                TypeBody::Class(fields) | TypeBody::Resource(fields) => {
                    fields.iter_mut().for_each(|(_, t, _)| n.ty(t));
                }
                TypeBody::Enum(cases) => {
                    for (case, holds) in cases {
                        *case = n.modules.global(n.file, case);
                        holds.types_mut().for_each(|t| n.ty(t));
                    }
                }
            }
        });
        def.defaults.iter_mut().for_each(|(_, value)| self.expr(value));
        self.global(&mut def.name);
    }

    fn trait_def(&mut self, def: &mut TraitDef) {
        for method in &mut def.methods {
            self.function(fresh(&mut method.def), Named::Member);
        }
        self.global(&mut def.name);
    }

    fn impl_def(&mut self, def: &mut ImplDef) {
        self.bounds(&mut def.bounds);
        self.global(&mut def.trait_name);
        self.global(&mut def.target);
        for method in &mut def.methods {
            self.function(fresh(method), Named::Member);
        }
        // One of the two is this package's, so no two packages can give a
        // type the same trait; the program's own may do it for what is
        // built in.
        let here = self.package();
        let (t, ty) = (
            self.modules.owner(&def.trait_name),
            self.modules.owner(&def.target),
        );
        if t != Some(here) && ty != Some(here) && !(here == 0 && t.is_none() && ty.is_none()) {
            self.error(format!(
                "impl {} for {}: neither is this package's, so another package could do the same: define a type of your own that holds one",
                def.trait_name, def.target
            ));
        }
    }

    /// A function, defined as `named` says.
    fn function(&mut self, def: &mut FnDef, named: Named) {
        let generics = def.generics.clone();
        self.with_generics(&generics, |n| {
            n.bounds(&mut def.bounds);
            if named != Named::Locally
                && let Some(full) = def.name.clone()
            {
                let (mut owner, rest) = match full.split_once('.') {
                    Some((owner, method)) => (Rc::from(owner), format!(".{method}")),
                    None => (full, String::new()),
                };
                n.global(&mut owner);
                def.name = Some(format!("{owner}{rest}").into());
                if let Some(TypeExpr::Named(name, args)) = &mut def.receiver {
                    args.iter_mut().for_each(|a| n.ty(a));
                    if &**name != "Self" {
                        n.global(name);
                    }
                }
                if named == Named::Top && def.receiver.is_some() {
                    n.may_have_methods(&owner);
                }
            }
            n.scoped(|n| {
                for param in &mut def.params {
                    if let Some(ty) = &mut param.ty {
                        n.ty(ty);
                    }
                    if let Some(default) = &mut param.default {
                        n.expr(default);
                    }
                    n.define(&param.name);
                }
                if let Some(ret) = &mut def.ret {
                    n.ty(ret);
                }
                def.requires.iter_mut().for_each(|r| n.global(&mut r.node));
                n.block(&mut def.body);
            });
        });
    }

    /// Fail if this package cannot give the type `owner` methods: another
    /// package's, or for a library, a built-in one, whose methods every
    /// package would share.
    fn may_have_methods(&mut self, owner: &str) {
        let here = self.package();
        let of = self.modules.owner(owner);
        let library = self.modules.source.library || here > 0;
        if of.is_some_and(|p| p != here) || (of.is_none() && library) {
            self.error(format!(
                "{owner} is not this package's, so it cannot give it methods: write a function that takes one"
            ));
        }
    }

    fn block(&mut self, block: &mut Block) {
        self.scoped(|n| {
            // Its named functions can call each other in any order.
            for stmt in &block.stmts {
                if let StmtKind::Fn(def) = &stmt.kind
                    && let Some(name) = &def.name
                {
                    n.define(name);
                }
            }
            for stmt in &mut block.stmts {
                n.pos = stmt.pos;
                n.stmt(&mut stmt.kind);
            }
        });
    }

    fn stmt(&mut self, kind: &mut StmtKind) {
        match kind {
            StmtKind::Let(name, ty, value, _) => {
                if let Some(ty) = ty {
                    self.ty(ty);
                }
                self.expr(value);
                self.define(name);
            }
            StmtKind::Unpack(pattern, value) => {
                self.expr(value);
                self.pattern(pattern);
            }
            StmtKind::LetElse(pattern, value, otherwise) => {
                self.expr(value);
                self.block(otherwise);
                self.pos = pattern.pos;
                self.pattern(&mut pattern.node);
            }
            StmtKind::Fn(def) => self.function(fresh(def), Named::Locally),
            StmtKind::Assign(target, _, value) => {
                match target {
                    Target::Var(name) => self.value(name),
                    Target::Index(list, index) => {
                        self.expr(list);
                        self.expr(index);
                    }
                    Target::Field(base, _) => self.expr(base),
                }
                self.expr(value);
            }
            StmtKind::Return(Some(value)) | StmtKind::Yield(value) | StmtKind::Expr(value) => {
                self.expr(value)
            }
            StmtKind::Return(None) | StmtKind::Break | StmtKind::Continue => {}
            // Errors inside a block, which the checker reports.
            StmtKind::Type(_) | StmtKind::Trait(_) | StmtKind::Impl(_) | StmtKind::Test(..) => {}
        }
    }

    fn exprs(&mut self, exprs: &mut [At<Expr>]) {
        exprs.iter_mut().for_each(|e| self.expr(e));
    }

    fn expr(&mut self, expr: &mut At<Expr>) {
        self.pos = expr.pos;
        match &mut expr.node {
            Expr::Nil | Expr::Bool(_) | Expr::Int(..) | Expr::Float(_) | Expr::Char(..) | Expr::Str(_) => {}
            Expr::Var(name) => self.value(name),
            Expr::List(items, _) | Expr::Tuple(items) => self.exprs(items),
            Expr::Unary(_, e) | Expr::Await(e) | Expr::Field(e, _) | Expr::Try(e) => self.expr(e),
            Expr::Binary(_, a, b)
            | Expr::And(a, b)
            | Expr::Or(a, b)
            | Expr::Range(a, b)
            | Expr::Index(a, b) => {
                self.expr(a);
                self.expr(b);
            }
            Expr::Call(f, args, _) => {
                self.expr(f);
                self.exprs(&mut args.given);
            }
            Expr::Method(base, _, args, _) => {
                match &mut base.node {
                    Expr::Var(name) => {
                        self.pos = base.pos;
                        self.receiver(name);
                    }
                    _ => self.expr(base),
                }
                self.exprs(&mut args.given);
            }
            Expr::Block(block) => self.block(block),
            Expr::If(cond, then, otherwise) => {
                self.expr(cond);
                self.block(then);
                if let Some(otherwise) = otherwise {
                    self.expr(otherwise);
                }
            }
            Expr::While(cond, body) => {
                self.expr(cond);
                self.block(body);
            }
            Expr::WhileLet(pattern, value, body) => {
                self.expr(value);
                self.pos = pattern.pos;
                self.scoped(|n| {
                    n.pattern(&mut pattern.node);
                    n.block(body);
                });
            }
            Expr::For(name, iter, body) => {
                self.expr(iter);
                self.scoped(|n| {
                    n.define(name);
                    n.block(fresh(body));
                });
            }
            Expr::Fn(def) => self.function(fresh(def), Named::Locally),
            Expr::Interp(pieces) => {
                for piece in pieces {
                    if let Piece::Code(code) = piece {
                        self.expr(code);
                    }
                }
            }
            Expr::Record(name, fields, base, _) => {
                self.braced(name);
                fields.iter_mut().for_each(|(_, value)| self.expr(value));
                if let Some(base) = base {
                    self.expr(base);
                }
            }
            Expr::Match(subject, arms, _) => {
                self.expr(subject);
                for arm in arms {
                    self.pos = arm.pos;
                    self.scoped(|n| {
                        n.pattern(&mut arm.pattern);
                        if let Some(guard) = &mut arm.guard {
                            n.expr(guard);
                        }
                        n.expr(&mut arm.body);
                    });
                }
            }
        }
    }

    fn pattern(&mut self, pattern: &mut Pattern) {
        match pattern {
            Pattern::Case(name, inner) => {
                self.case(name);
                if let Some(inner) = inner {
                    self.pattern(inner);
                }
            }
            Pattern::Fields(FieldsPattern { name, fields, .. }) => {
                self.braced(name);
                fields.iter_mut().for_each(|(_, p)| self.pattern(p));
            }
            Pattern::Bind(name) => self.define(name),
            Pattern::Tuple(parts) | Pattern::Or(parts) => parts.iter_mut().for_each(|p| self.pattern(p)),
            Pattern::Any
            | Pattern::Int(_)
            | Pattern::Char(_)
            | Pattern::Range(_)
            | Pattern::Str(_)
            | Pattern::Bool(_) => {}
        }
    }
}

/// A node just parsed, which nothing shares yet.
fn fresh<T>(node: &mut Rc<T>) -> &mut T {
    Rc::get_mut(node).expect("a node just parsed has one owner")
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

    /// The Squire programs in `dir` and the folders in it: files on their
    /// own, and the folders of packages. `skip` says which paths to leave
    /// out.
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
            } else if name.ends_with(".sq") {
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
                self.files.push(File {
                    text: read(&path)?,
                    path: path.display().to_string(),
                    package: index,
                    module,
                });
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
                let mut source = Source::from(read(path)?);
                source.files[0].path = path.display().to_string();
                return Ok(source);
            };
            let mut loader = Loader::default();
            let (_, library) = loader.package(&folder)?;
            Ok(Source {
                files: loader.files,
                packages: loader.packages,
                library,
                testing: false,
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
                assert_ne!(d.code, crate::diag::OTHER.name, "no code for {}", d.message);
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
                    "enum Q { Z(Int) }\npub class C { q: Q }\npub fn C.new(n: Int) -> C { C { q: Z(n) } }\npub fn C.double(self) -> Int { match self.q { Z(n) => n * 2 } }"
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
        for (main, want) in [
            ("use f", "`f` has no item, only a module"),
            ("use @/f", "`@/f` names no module"),
            ("use @/a/f as F", "F cannot stand for f"),
            ("use @/a/f as str", "str is built in: pick another name"),
            ("use @/a/{f", "no } after the items"),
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
        // Two modules' cases.
        let main = format!("use @/a/E\nuse @/b/F\nprint(On, E.name(), F.name())\n{RUN}");
        let module =
            |e: &str| format!("pub enum {e} {{ On, Off }}\npub fn {e}.name() -> Str {{ \"{e}\" }}\n");
        let found = errors(&[
            ("p/main.sq", &main),
            ("p/a.sq", &module("E")),
            ("p/b.sq", &module("F")),
        ]);
        assert_eq!(
            found,
            [
                "p/main.sq:3:7: On is a case of both E and F, which this file has: use one of them in a module of its own"
            ]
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
                let read = source
                    .read(&HashSet::new())
                    .unwrap_or_else(|e| panic!("{}: {}", path.display(), e.message()));
                let alone = crate::parser::parse(text).unwrap();
                assert_eq!(
                    format!("{:?}", read.block),
                    format!("{alone:?}"),
                    "{}",
                    path.display()
                );
                seen += 1;
            }
        }
        assert!(seen > 100, "{seen}");
    }

    /// A case can have a type's name, as in a file on its own, and the
    /// enums of two files each their own cases.
    #[test]
    fn cases_and_types_have_names_of_their_own() {
        let json = "pub enum Json { Str(Str), Int(Int), All(List<Json>) }\npub fn Json.size(self) -> Int { match self { Str(s) => s.byte_len(), Int(n) => n, All(xs) => xs.len() } }\npub fn name(s: Str) -> Str { s }\n";
        let main = format!(
            "use @/a/{{Json, name}}\nlet s: Str = name(\"x\")\nprint(s, Str(\"abc\").size(), Int(2).size(), All([]).size())\n{RUN}"
        );
        assert_eq!(
            errors(&[("p/main.sq", &main), ("p/a.sq", json)]),
            Vec::<String>::new()
        );
        // In the root, they are nothing to the modules.
        let main = format!(
            "use @/a/f\nenum Mine {{ Str(Str) }}\nmatch Str(f(\"x\")) {{ Str(s) => print(s) }}\n{RUN}"
        );
        assert_eq!(
            errors(&[("p/main.sq", &main), ("p/a.sq", "pub fn f(s: Str) -> Str { s }")]),
            Vec::<String>::new()
        );
        // A built-in case's name is taken in a module too.
        let found = one("use @/a/L\nprint(High)", "pub enum L { None, High }");
        assert!(
            found.ends_with("a/None is already a case of Option: pick another name"),
            "{found}"
        );
        for (def, says) in [
            ("record Map { x: Int }", "a/Map is built in: pick another name"),
            (
                "record None { x: Int }",
                "a/None is a case of Option: pick another name",
            ),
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
            ("p/a.sq", "pub enum E { On, Off }\npub fn E.new() -> E { On }\n"),
            ("p/b.sq", on),
            ("p/c.sq", on),
        ]);
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(
            found[0].starts_with("p/main.sq:3:1: On is already a name in this file"),
            "{found:#?}"
        );
        let main = main.replace("use @/c/On\n", "").replace("On.new()", "On(1)");
        let found = errors(&[
            ("p/main.sq", &main),
            ("p/a.sq", "pub enum E { On, Off }\npub fn E.new() -> E { On }\n"),
            ("p/b.sq", on),
        ]);
        assert!(found[0].contains("On is a type and a case of E"), "{found:#?}");
        // `Name { ... }` is a type or a case with named fields, so only one
        // of those makes it either.
        let main = format!(
            "use @/a/E\nuse @/b/On\nmatch (On {{ x: 1 }}) {{ On {{ x }} => print(x, E.new()) }}\n{RUN}"
        );
        let with = |case: &str| {
            errors(&[
                ("p/main.sq", &main),
                (
                    "p/a.sq",
                    &format!("pub enum E {{ On{case}, Off }}\npub fn E.new() -> E {{ Off }}\n"),
                ),
                ("p/b.sq", on),
            ])
        };
        assert_eq!(with(""), Vec::<String>::new());
        assert_eq!(with("(Int)"), Vec::<String>::new());
        let found = with(" { x: Int }");
        assert_eq!(found.len(), 2, "{found:#?}");
        for (error, at) in found.iter().zip(["p/main.sq:3:8", "p/main.sq:3:23"]) {
            assert!(
                error.starts_with(at) && error.contains("On is a type and a case of E"),
                "{found:#?}"
            );
        }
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
        // A module's own type and case cannot share one either.
        let found = one(
            "use @/a/f\nprint(f())",
            "pub fn f() -> Int { 1 }\nrecord On { x: Int }\nenum E { On { x: Int } }",
        );
        assert!(found.contains("a/On is"), "{found}");
    }

    /// A module's lets are set in order, those of the modules it uses
    /// first; one that needs a later one is an error, not a trap.
    #[test]
    fn a_let_cannot_need_a_later_one() {
        assert_eq!(
            one(
                "use @/a/x\nprint(x)",
                "pub let x = f()\nfn f() -> Int { g() }\nfn g() -> Int { y }\nlet y = 2"
            ),
            "p/a.sq:1:1: a/x is set before a/y (line 4), which a/f reads: define a/y first"
        );
        let main = format!("use @/a/x\nprint(x)\n{RUN}");
        let circle = |b: &str| {
            errors(&[
                ("p/main.sq", &main),
                ("p/a.sq", "use @/b/y\npub let x = y + 1\npub fn f() -> Int { x }"),
                ("p/b.sq", b),
            ])
        };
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
            circle("use @/a/f\npub let y = 1\npub fn g() -> Int { f() + z }\nlet z = 1"),
            Vec::<String>::new()
        );
    }

    /// What a message says to write is what the file can write.
    #[test]
    fn copies_are_asked_for_by_the_file_s_own_names() {
        assert_eq!(
            one(
                "use @/a/all\nprint(all())",
                "var xs = [1]\npub fn all() -> List<Int> { xs }"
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
            with("trait T { fn t(self) -> Int }\nimpl T for R { fn t(self) -> Int { self.x } }"),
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
}
