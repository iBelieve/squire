# Squire OS

A small, exploratory operating system: a tiny Rust kernel hosting WebAssembly components that connect to each other through typed interfaces. No processes. Capabilities and information-flow labels instead of ambient authority.

**North star:** a personal system that serves its user, not the companies whose apps run on it.

- **Private by construction:** apps and agents can use your data but cannot carry it off without your consent.
- **Malleable:** the running system can be inspected and changed live, like a Lisp machine or Emacs.
- **Agent-native:** AI agents are first-class users with scoped, auditable access.

## Status

**Graphics**, written in Squire: Squire has windows. The **compositor** ([`components/compositor`](components/compositor), a Squire package) is the only component with the screen, the keyboard and the pointer; apps get windows from it through `squire:ui/Windows` ([`system/ui.sq`](system/ui.sq)) and never see a pixel that is not their own. An app says what a window holds as a **tree of nodes**, a flat list where each node names its parent: columns, rows, text, buttons, text fields, and **canvases** the app paints itself. The compositor lays the tree out, edits text fields itself (so an app learns what was typed, not which keys were pressed), and sends each window only what the person did in it: buttons clicked, text changed, the pointer over its canvases. Click a window to raise it, drag it by its title bar, Tab between its fields. It has no loop of its own: the kernel runs calls into it one at a time, so it reads the devices while an app waits in `next_events`, a slice of 50 ms at most. What changed on the screen it describes as shapes and text, and **paint** ([`components/paint`](components/paint), `squire:paint/Paint` in [`system/paint.sq`](system/paint.sq)), the one part still in Rust, a crate joined into the compositor's component (`rust "../paint"` in its `package.sqd`), turns them into pixels with [vello_cpu](https://crates.io/crates/vello_cpu) and [parley](https://crates.io/crates/parley), in Inter (bundled, under the SIL Open Font License). Paint keeps nothing between calls and imports nothing. **Sketch** ([`apps/sketch.sq`](apps/sketch.sq)) draws on a canvas, with buttons for its inks, and **counter** ([`apps/counter.sq`](apps/counter.sq)) is buttons, text and a text field; the init file starts both. `SQUIRE_DISPLAY=1 cargo run --release` (from `kernel/`) opens QEMU's window to try them.

Under it are the screen, a keyboard and a tablet, and their drivers are Squire too. The **virtio-gpu driver** ([`drivers/virtio-gpu.sq`](drivers/virtio-gpu.sq)) is an ordinary untrusted component like the others, though a GPU's memory requests are the one place a virtio device takes addresses from its driver: the pixels of a GPU resource live in memory attached to it by physical address. So the **kernel makes that request itself** ([`crates/virtio/src/gpu.rs`](crates/virtio/src/gpu.rs), `squire:virtio/gpu` in [`wit/virtio.wit`](wit/virtio.wit)): the driver allocates a *backing*, writes pixels into it by handle, and asks the kernel to attach it to a resource. Every other request the driver submits is checked on its way to the device: only the 2D requests without addresses get through, 3D and blob resources are refused along with their feature bits, and a backing that was ever attached stays the device's until the device is reset, even after the driver drops it. The driver serves `squire:gfx/Display` ([`system/display.sq`](system/display.sq)). One **virtio-input driver** ([`drivers/virtio-input.sq`](drivers/virtio-input.sq)) drives both input devices, through two imports for `virtio:input`: the one with absolute axes is the pointer, the other the keyboard, and it serves `squire:input/Keyboard` and `Pointer` ([`system/input.sq`](system/input.sq)). All of it is the **graphics** service ([`services/graphics`](services/graphics/service.sqd)), which provides only `Windows`.

The QEMU test works the windows through QEMU's own tablet and keyboard ([`tools/qmp.py`](tools/qmp.py), over QMP): it clicks counter's button twice, tabs to its field and types a name, draws a black line on sketch's canvas, clicks Red and draws a red line, then saves the screen and checks its pixels: the lines, the paper, which title bar is focused, the name in the field. On a second GPU, a rogue driver ([`system/tests/rogue-gpu`](system/tests/rogue-gpu)) asks for 3D, allocates past its budget, attaches a backing the proper way, and then makes the attach request itself with the kernel's own address: the kernel traps it and resets the device.

**TypeScript** runs on Squire, on SpiderMonkey. An app is a TypeScript module that implements a WIT world and imports Squire's interfaces as ES modules, typed from the WIT; [`apps/ts-hello`](apps/ts-hello/main.ts) holds a resource of the pong service with `using` and awaits the timer, an async function of the component model:

```ts
import { print } from "squire:console/console@0.1";
import { Counter } from "squire:ping/pong@0.1";
import { waitFor } from "squire:clock/timer@0.1";

export async function run(args: string[]): Promise<void> {
    using counter = new Counter(40n);
    await waitFor(50_000_000n);
    print(`pong's counter is ${counter.add(2n)}`);
}
```

[`tools/js/build.mjs`](tools/js/build.mjs) builds it into a component for the boot image: TypeScript declarations generated from the app's world, a strict `tsc` check against them (only erasable TypeScript syntax, and the app's exports must match the world's), type stripping, then componentizing with **StarlingMonkey** ([starlingmonkey-ng](https://github.com/bytecodealliance/starlingmonkey-ng), its next version, which speaks WASI 0.3 and the component model's async ABI), which runs the module's top level and snapshots the engine. StarlingMonkey has no releases yet, so [`tools/js/install-starling.sh`](tools/js/install-starling.sh) builds it from a pinned commit. Its runtime imports a little of WASI 0.3 (clocks, random, the environment, exit); the **WASI adapter** ([`components/wasi-adapter`](components/wasi-adapter), [`wit/wasi-adapter.wit`](wit/wasi-adapter.wit)) serves those from Squire's own capabilities, and the graph composes each app with an adapter of its own (`component ts-hello = compose ts-hello-app wasi`, [`system/tests/ts.graph`](system/tests/ts.graph)). Apps print with `squire:console` for now: WASI's standard streams hand the callee a stream to drain after the call, which a component can only do in an async function.

A JavaScript engine is a big thing to compile on the device, so the device does not: every app carries the same engine and only its own snapshot differs, and `tools/mkimage build --share` ([`tools/mkimage/src/share.rs`](tools/mkimage/src/share.rs)) takes the engine out of each app into one core module, precompiled on the host, which the boot image holds once. Each app keeps its snapshot as a small restore module and imports the engine (`shared-module-sha256-x…`); the runtime links it from the boot image ([`crates/runtime/src/shared.rs`](crates/runtime/src/shared.rs)). A second app, [`apps/ts-greet`](apps/ts-greet/main.ts), proves the sharing:

| QEMU release kernel | one engine per app (before) | shared engine |
| --- | --- | --- |
| app size (composed with its adapter) | 22 MB | 8.5 MB |
| engine | compiled per app on the device | 74.5 MB of Cranelift's code, precompiled once, loaded at boot in 0.24 s |
| compile an app on the device | 224 s with Winch, 1.1 GiB of compiler memory | 8.3-9.0 s with Cranelift, under 256 MiB |
| load an app from the disk cache (second boot) | too big to keep | 2.3 s |
| instantiate (from the snapshot) | 0.4 s, 17.5 MiB of memory | 22-111 ms, 17.5 MiB of memory |

The kernel compiles a component only when something starts it (one that is only composed into others never is), so an app is compiled once, with its adapter. With the engine precompiled, the TypeScript apps fit in the memory everything else does: the compiler's 256 MiB and QEMU's 1 GiB. (Compiling an engine per app on the device needed 1.1 GiB of compiler memory and a 4 GiB machine.)

A tiny shell and storage: Squire has a disk. A **virtio-blk driver** ([`drivers/virtio-blk.sq`](drivers/virtio-blk.sq), written in Squire), an untrusted component on the kernel's virtqueues like the entropy driver, serves sectors ([`system/block.sq`](system/block.sq)) to the **store** ([`system/store`](system/store), on [`crates/store`](crates/store)), the one component that reads and writes the disk. The disk is **ext4** with a journal, so Linux and e2fsprogs can check it; on it the store keeps Squire's own layout under `/squire`, served as capability handles ([`wit/storage.wit`](wit/storage.wit)):

- **Zones**: `system`, `user` and one per app, each a folder handle you get from `zones`. A handle can open what is below it and never what is above (no `..`, no absolute paths).
- **Versioned files**: a file is a pointer to its versions; each version is an immutable blob named by its SHA-256, shared when two files hold the same bytes. Writing makes a new version, `revert` brings an old one back as the newest. Every file carries **labels** (`private`, `system`, `app:NAME`) in an extended attribute.
- **Atomic changes**: ext4 writing comes from [ext4plus](https://crates.io/crates/ext4plus); the journal is Squire's own (JBD2's format, full data journaling), so each change (a write with its new blob, a rename, a removal) is on the disk whole or not at all after a crash.

The judges are other people's code: after every change in the store's tests, `e2fsck -fn` must find the disk clean; and a **crash-replay** test logs every block write and flush of a long workload, cuts the log at every flush (and at random subsets of the writes in flight), lets e2fsck replay the journal and checks that the store opens to exactly the state after some finished change, never a half-made one (about 1,200 crash images). In CI, after QEMU powers off, e2fsck checks the disk the system wrote and Linux mounts it and reads a file's blob back by its hash.

The **shell** now browses and edits storage (`ls`, `cd`, `cat`, `write`, `mkdir`, `rm`, `mv`, `versions`, `revert`), and **starts components from it** while the system runs: `run hello.wasm` compiles a component it reads from the disk, starts it and waits for it, `spawn` runs one in the background, `ps` lists instances and `stop` stops one (at its next timer tick). It does so through a new kernel capability, the **launcher** ([`wit/launch.wit`](wit/launch.wit)): what its holder starts gets only links its holder has (the shell gives the console, the clock and entropy), never a device.

**Compiled code persists**: init's new graph step `keep-compiled store` has the kernel keep what it compiles in the store's compile cache, sealed with an HMAC key that `mkimage` puts in each boot image (only the kernel can read it), and checked when it loads it back. A second boot loads the drivers and the shell from the disk instead of compiling them (pl011 in 0.4 s instead of 0.7 s, the shell in 0.7 s instead of 3.5 s, as Cranelift's code rather than Winch's). Init, the block driver and the store start before the store, so they are still compiled every boot.

`cargo run` boots with `target/squire/disk.img`, made on first use from the fresh disk `tools/build-image.sh` makes with `squire-mkimage disk` (which writes it with the store's own code); it keeps what you write from one boot to the next. Making disks needs e2fsprogs (`mke2fs`; `brew install e2fsprogs` on macOS).

The **Squire language** has begun, as a REPL: type `squire` at the shell. Squire is statically typed with familiar syntax (braces, `let`, `fn`, closures, methods on any type with `fn Point.norm(self)`), and is meant to compile to WebAssembly GC; the design principles are in the planning doc's language section. This first step interprets it inside a component of its own ([`lang`](lang), [`wit/lang.wit`](wit/lang.wit)) that imports nothing, so code typed there can only compute. Every input is **type-checked before any of it runs**: named functions give their parameter types, everything else is inferred, and top-level functions can be generic. The standard library (`xs.iter().map(f).filter(g).sum()`, `s.chars().count()`, `b.iter()` and `b.chunks(n)` on `Bytes`, `s.find(t)`, `s.lines()`, `s.parse_int()`, `StrBuilder`, ...) is written in Squire ([`lang/src/prelude.sq`](lang/src/prelude.sq)). So are `Map<K, V>` and `Set<T>`: hash tables that keep the order their keys went in, print as `Map { "a": 1 }`, and, like a list, move when they get a second name (`m.copy()` makes another). A key can be of any type with `Hash`, a trait nobody implements: like `Eq` (what `==` needs), a type has it when everything it holds does (Floats, functions, and what can change, such as lists, do not). An `Iter` makes its items one at a time as a loop asks for them: a function whose result is `Iter<T>` `yield`s them, and the compiler turns a chain like `xs.iter().map(f).filter(g).sum()` into one loop, with no lists or calls in between. A conversion or another built-in function can be passed by its name (`bytes.iter().map(u32)`). An `Iter` is used once, where it is made. A function making an `Iter` may `await` as it makes its items (rows from a database, say); a loop over such an Iter is written `for await row in rows() { ... }`. Strings are UTF-8, and each string method says what it counts: `s.byte_len()`, `s.byte_at(i)`, `s.byte_slice(i, j)` and `s.byte_find(t)` count bytes and take constant time (a slice copies only its part); `s.char_len()`, `s.char_at(i)`, `s.substring(i, j)` and `s.find(t)` count characters (`Char`s) and walk the string; `for c in s` goes through the characters.

```
sq> fn fib(n: Int) -> Int {
..>   if n < 2 { n } else { fib(n - 1) + fib(n - 2) }
..> }
fib : fn(Int) -> Int
sq> [1, 2, 3].iter().map(fn(x) { fib(x + 10) }).to_list()
[89, 144, 233] : List<Int>
sq> fib("x")
type error: argument 1 of fib should be Int, not Str
```

Data is typed too: records, enums, classes (any of them generic, like `record Pair<A, B> { first: A, second: B }`, with methods like `fn Pair<A, B>.swap(self) -> Pair<B, A>`; `record Map<K: Key, V>` asks every `Map`'s keys to have the trait `Key`, and its methods can count on that without saying so), tuples (`(Int, Str)`, taken apart with `let (q, r) = ...`, `for (k, v) in ...` or `match`), `Option` and `Result` instead of nil and exceptions, `match` that must cover every case and can look into tuples, records and cases (`Point { x: 0, .. } => ...`; without `..`, a pattern names every field, so adding one makes each such pattern an error until it handles it; `let` and `for` take a record apart the same way, `let Point { x, y } = p`), enum cases that hold one value or named fields of their own (`enum Expr { Num(Int), Binary { op: Op, left: Expr, right: Expr } }`), `?` to pass an error up, and code in strings. `let` names a value; `var` makes a variable.

```
sq> record Contact { name: Str, email: Option<Str> }
record Contact
sq> let book = [Contact { name: "Ada", email: Some("ada@example.com") }, Contact { name: "Alan", email: None }]
book : List<Contact>
sq> book.iter().map(fn(c) { match c.email { Some(e) => e, None => "{c.name} has none" } }).to_list()
["ada@example.com", "Alan has none"] : List<Str>
```

You can also try it in a browser: [`web/`](web) is a web REPL, the same component transpiled to JavaScript with jco and running in a Web Worker, served by a Cloudflare Worker (`cd web && npm ci && npm run build && npm run dev`).

Redefining a function changes it for every caller at once, the malleable-system way; a global may change its *type* only while no other global uses it, so callers stay checked. Limits on steps, nesting and output stop a runaway program with an error rather than hanging the shell; if the component traps anyway, the kernel restarts it (`restart` in [`system/boot.graph`](system/boot.graph)) and the shell opens a new session. The interpreter is 335 KB of WebAssembly and compiles with Winch in about 3 s under QEMU. `:help`, `:defs`, `:show NAME`, `:type EXPR`, `:explain` and `:reset` are REPL commands; `:quit` goes back to the shell.

The checker is strict enough that no linter is needed, since Squire is written mostly by agents. A local nothing uses, a `var` that never changes, a name hiding another, a value nothing takes (a dropped `Result`), code after `return`, a list changed through a `let`, and two changeable names for one list are all errors, never warnings. Every error has a stable code (`unused-name`, `frozen-list`, ...) with an explanation and a fix: `:explain` in the REPL explains the last error. On the host, `squire check` reports the errors in every definition of a file at once, each at its line and column (the checks over the whole file, such as which calls need `await`, run once those are fixed), and `--json` prints one JSON object per error for tools. Once a file has no other errors, `squire check` looks for **duplicate code**: a run of statements, 5 code lines or more, that repeats another with its local names renamed and its literals changed is an error (`duplicate-code`), whose message lists what differs, the parameters of the function to extract. The limit is fixed, with no setting; `squire health` shows how close each file is to it, listing the shorter repeats:

```sh
cargo run -p squire-cli -- check app.sq            # app.sq:3:9: type error[unused-name]: x is never used: ...
cargo run -p squire-cli -- check --json app.sq     # {"file":"app.sq","line":3,"col":9,"kind":"type","code":"unused-name",...}
cargo run -p squire-cli -- explain unused-name     # why it is an error, and how to fix it
cargo run -p squire-cli -- health app.sq           # app.sq: ok, longest repeat 3 code lines (at most 4)
```

**Unit tests** sit beside the code they test, in `test` blocks at the top level of any file, a package's modules and libraries included:

```
fn gcd(a: Int, b: Int) -> Int { if b == 0 { a } else { gcd(b, a % b) } }

test "gcd of a number and its multiple is the number" {
    for n in [1, 7, 12] { assert_eq(gcd(n, n * 3), n) }
}
```

```sh
cargo run -p squire-cli -- test apps components      # every program in the folders, or name files and packages
cargo run -p squire-cli -- test --only gcd app.sq    # those with gcd in their name; --json for tools
```

A test can call everything its file can, private or not. It passes if it runs to its end, and fails where any code would: an `assert(ok, why)`, an `assert_eq(got, want)`, which shows both values, an index out of range, or `?` on an `Err`. `squire check` checks tests with the rest of the file, but builds leave them out. Each test starts anew, with the file's top-level `let`s and `var`s set again and none of its other top-level code run, so the order of tests never matters. `squire test` runs each one twice, in the interpreter and compiled, and a difference between the two fails it. A test has no other components, so calling an imported interface fails it. In the REPL a test runs as it is entered. [`lang/src/testing.rs`](lang/src/testing.rs) has the rules, and [`components/todo.sq`](components/todo.sq) tests a service.

A **Squire file can be a component** too. Its `package` line names the WIT package it defines, a `provide` block defines an interface and has its code, and `use` lines name the interfaces it calls, as static functions of a type per interface (`Todos.add(...)`); an imported interface is not a value. `provide squire:random/Entropy { ... }` serves an interface another package defines, as [`drivers/virtio-rng.sq`](drivers/virtio-rng.sq) does, with a class or resource of its own for each resource the interface hands out, and an `interface` block is a contract only, for others to serve: its functions have no bodies, and a resource it hands out no fields (`resource Connection`, in [`system/net.sq`](system/net.sq)). The shell's `todo` command talks to a to-do list written that way ([`components/todo.sq`](components/todo.sq)), which `system/boot.graph` starts like any other component:

```
package squire:todo@0.1.0

var items: List<Item> = []

provide Todos {
    record Item { id: U32, text: Str, done: Bool }

    fn add(text: Str) -> Result<Item, Str> {
        if text.byte_len() == 0 {
            return Err("say what to do: todo add TEXT")
        }
        let item = Item { id: u32(items.len() + 1), text: text, done: false }
        items.push(item)
        print("added item {item.id}")
        Ok(item)
    }
}
```

The build generates the interface's WIT from the block ([`wit/gen/squire-todo.wit`](wit/gen/squire-todo.wit), checked in), so a component in any language can import it. A file can also name a hand-written WIT world on its first line instead (`world squire:console/app`), and define a function for each function the world exports.

Configuration is written in Squire's **data files**, `.sqd`. One is data only, with no code to run, and its schema is an ordinary Squire record, whose fields can have defaults (as they can in any program):

```
record Service { description: Str = "", provide: List<Provide> = [] }
record Provide { name: Str, restricted: Bool = false, per_app: Bool = false }
```

A line sets a field (`description: "Files on the disk"`), or adds an item to one that is a list (`provide Zones { restricted: true }`): what follows `provide` is the item's field `name`, which its record has to have, and the braces hold the others. An unknown field, a missing one or a value of the wrong type is an error with its line and column. The files the system knows (`service.sqd`, `init.sqd`, `package.sqd`) have their schemas in [`lang/schemas`](lang/schemas); any other can name its own in its first line, a `pub` record of a package in the same repository (`schema acme:backup/Settings`), so that `squire check` can check it. [`lang/src/data.rs`](lang/src/data.rs) has the rules.

A program too long for one file is a **package**: a folder with a manifest, `package.sqd`, which names it and the libraries it uses. Its files and folders are its modules, with no line anywhere that lists them, and the whole folder builds to one component:

```
fetch/
  package.sqd      package: "squire:fetch@0.1.0"
                   library http { path: "../../lib/http" }
  main.sq          the root: what a file on its own would be
  commands/ls.sq   the module commands/ls
```

A file keeps what it defines to itself, but for what it marks `pub`. Another file of the package takes that by its path, where `@` is the package's folder, and always by item, so every name in a file is one it defines, one its `use` lines name, or built in: `use @/commands/ls/run as ls`, `use @/url/{Url, encode}`. An enum brings its cases, and a type its `pub` methods. Modules can use each other in any order; only `main.sq` has code that runs by itself. (A path with a colon, `use squire:clock/Timer`, is an interface of another component, and each file that calls one names it.) A **library** is a package whose root is `lib.sq` instead: it is compiled into each package that uses it (`use http/text_lines`), which sees only what `lib.sq` marks `pub` or passes on (`pub use @/url/Url`). A library names no interfaces of its own, so using one gives a program no new way out: it works with what it is passed. `squire check` and the image build take a package's folder wherever they take a file; [`lang/packages`](lang/packages) has examples, and [`lang/src/package.rs`](lang/src/package.rs) the rules.

A package can bring **Rust** for what is not worth writing again, such as font shaping: `rust "crate"` in its manifest names the folder of a crate that serves an interface the package uses, with `wit-bindgen`. The image build runs Cargo on it and joins the two into one component ([`lang/packages/rust`](lang/packages/rust) is a small one), so a call between them never reaches the kernel. The Rust keeps a memory of its own, and may import nothing: the package's `use` lines still show all it can reach. The package's code is the same without the line, when the interface comes from another component, or once the Rust is rewritten in Squire. A trap in the crate stops the whole package.

`tools/mkimage` checks the file against its world when it builds the image, so a file that does not type-check never boots, and compiles it with the WebAssembly GC compiler, with glue for each import and export that copies Squire's GC values to and from the component model's canonical ABI ([`lang/src/compile/wit.rs`](lang/src/compile/wit.rs)), to make the component. WIT records and variants are Squire records and enums (a case with named fields, `Rect { width: U32 }` of `Shape`, is `rect(shape-rect)` in WIT, holding a record of its fields; any WIT case that holds a record so named is such a case in Squire, unless its name is a type's too), `option` and `result` are `Option` and `Result`, WIT's integers are the sized integers (`u32` is `U32`, `s64` is `Int`), `char` is `Char` and `list<u8>` is `Bytes`; resources, tuples and flags are not supported yet. The file's top-level code runs as the instance starts, before anything can call it: every such component exports `squire:lifecycle/lifecycle`'s `start` ([`wit/lifecycle.wit`](wit/lifecycle.wit)), which the kernel calls right after it instantiates a component that exports it, and again for each fresh instance a restart makes. An error there fails the start (init's step fails with the message) or ends the restarts, so a driver that cannot set up its device stays stopped rather than restart again and again. `?` works in that top-level code on a `Result` whose `Err` is a `Str`: an `Err` fails the start with its message, so a driver writes `let queue = open()?` and its exports use `queue` directly. A run-time error in an export prints on the console and traps the component, so the kernel restarts it if its graph says so. The interpreter runs the same files the same way ([`lang/src/module.rs`](lang/src/module.rs)) as the reference the compiler is tested against: a test passes every WIT type both ways through each ([`lang/worlds`](lang/worlds)).

**Services wire themselves** when the boot image is built. A service is a folder of components in the image, `services/NAME/`, with its drivers in `drivers/`. Its `service.sqd` ([`services/`](services)) says what it provides, and everything else in the folder is private to it:

```
description: "Files, versions, labels and zones, in an ext4 file system on the disk"

provide Files
provide Zones { restricted: true }
provide CompileCache { restricted: true }
```

`restricted` means a service gets it only if the system says so, and `per_app` gives each service that uses it an instance of its own. The **init file** ([`system/init.sqd`](system/init.sqd)) holds only what the system decides:

```
start shell {
    give Launcher
    give Zones
    allow "example.com"
}
```

`tools/mkimage` works out every other link from what the components import and export ([`tools/mkimage/src/wiring.rs`](tools/mkimage/src/wiring.rs)) and writes the full graph to [`system/boot.graph`](system/boot.graph), which init follows. That file is checked in, so a review shows each link that changes, and an image build fails if it is out of date (`tools/build-image.sh --wire` writes it again). A build also fails if nothing provides an import, if two services do, if a component uses another service's insides or something restricted it was not given, and if anything outside a `drivers/` folder asks for a device.

The network (its interfaces are in [`system/net.sq`](system/net.sq) and [`system/ethernet.sq`](system/ethernet.sq)): four untrusted components, and only egress reaches anything outside.

- **virtio-net** ([`drivers/virtio-net.sq`](drivers/virtio-net.sq), written in Squire) drives the network card through kernel-owned virtqueues, like the entropy driver, and serves Ethernet frames (`squire:ethernet/link`).
- **netstack** ([`components/netstack`](components/netstack)) is TCP/IP ([smoltcp](https://github.com/smoltcp-rs/smoltcp)) on those frames, with an address from DHCP, and serves TCP connections and UDP sockets (`squire:net/sockets`). No call holds it for more than a 50 ms slice, so its callers take turns.
- **egress** ([`components/egress`](components/egress)) is the one way out (`squire:net/egress`): a client asks for a TLS connection to a host by name, and egress checks the name against the client's **grants** before it even looks it up (a name that is not granted never leaves the machine, not even as a DNS query), looks it up, connects, and does TLS 1.3 with rustls and a pure-Rust crypto provider, checking the certificate against Mozilla's roots at the time the real-time clock says. Clients never see an address, a socket or a byte in the clear. Each client gets an egress instance of its own (`provide Egress { per_app: true }`), configured by the init file: `allow "example.com"` in `start shell`. The taint and grants milestone plugs into the same check.
- **http** ([`components/http`](components/http)), written in Squire, is what most apps use instead (`squire:net/http`): `Http.get(url)`, or `Http.send(request)` with a method, headers and a body, makes the request over an egress connection and reads the response. It is a component of its own so that what servers answer, which is untrusted, is read apart from the encryption, and each client gets its own, on its own egress. It keeps up to two connections open, so an app's next request to the same host need not connect and shake hands again. The reading itself is a Squire library, [`lib/http`](lib/http).

The shell's new `fetch https://example.com/` goes out that way, through HTTP. `tools/qemu-test.sh` tests it all without the internet: a second network card, a DNS and an HTTPS server on the host, and a root certificate made for the run (`system/tests/net.graph`).

Tiered compiles: components run as **native code**, compiled on the device by **Winch** first and by **Cranelift** in the background. Winch, Wasmtime's single-pass compiler, compiles about 3 to 4 times faster than Cranelift, so components start soon; once an instance of a component starts and the compiler has been idle for half a second, a second compiler instance recompiles it with Cranelift and swaps the result into the compile cache, so everything that starts afterwards (a new instance, an instance restarting after a trap) runs the faster code. Running instances keep their code: Wasmtime cannot swap code under them. Winch's code raises traps by faulting (an undefined instruction where the trap is), so the kernel's exception handler hands faults in WebAssembly code to Wasmtime's trap handler. Loading Winch's code without a compiler built in takes a small Wasmtime patch, so Squire builds Wasmtime from its fork, [iBelieve/wasmtime](https://github.com/iBelieve/wasmtime) (branch `squire_patched`: a Wasmtime release plus Squire's patches, one commit each). `code=optimized` (Cranelift only) and `code=pulley` (the interpreter, as before) are there to compare:

| QEMU, release kernel | `code=tiered` (Winch first) | `code=optimized` (Cranelift) | `code=pulley` |
| --- | --- | --- | --- |
| compile init (48 KB) | 1.5 s | 4.1 s | 2.8 s |
| compile hello (21 KB) | 0.3 s | 1.3 s | 0.8 s |
| call in one component | 91 ns | 59 ns | 765 ns |
| fused call to pong.nop | 0.12 µs | 0.09 µs | 2.5 µs |

Calls over fused links are nearly as fast in Winch's code as in Cranelift's because of a second patch in Squire's Wasmtime fork: Winch now handles the fused adapter's task bookkeeping inline, as Cranelift does, rather than calling the host on every call (5.7 µs before).

The virtio foundation: safe DMA for driver components. Every device after the UART (disk, network, display, input, entropy) is a virtio device that reads and writes memory by physical address, and QEMU's `virt` machine has no IOMMU to fence it in. So the **kernel owns the rings**, and drivers stay untrusted ([`wit/virtio.wit`](wit/virtio.wit), [`crates/virtio`](crates/virtio)):

- A **DMA buffer** is physically contiguous memory from the kernel. A driver reads and writes its bytes by handle, and never learns its address.
- A **virtqueue**'s descriptor table and rings are the kernel's. A driver submits a chain of buffer handles; the kernel checks the chain, writes the real addresses into the descriptors and notifies the device. The handles move into the call, so the driver cannot touch, free or resubmit a buffer while the device has it; it gets the buffers back, with what the device wrote, when the device is done (`wait` is an async wait on the device's interrupt).
- The kernel drives the **virtio-mmio transport** itself: reset, feature negotiation (the driver picks the device's own feature bits, the kernel the transport's, so no indirect descriptors), queue setup. When a driver traps or goes away, the kernel **resets the device before it frees** any buffer the device still had.
- Devices come from the device tree's `virtio,mmio` nodes, named by type (`virtio-rng`, `virtio-rng-2`), and the graph hands one to a driver like the UART: `device <- kernel virtio-rng`. The driver's import says which device it is for, by an ID: `use squire:virtio/Device for "virtio:rng"` in Squire, `@external-id("virtio:rng")` in WIT. Leaving the ID out is a compile error in Squire. The kernel links it to no other device, and checks that before any of the driver's code runs, so drivers do not check what they were given. A driver for two devices imports the interface twice, under names of its own (`use squire:virtio/Device as Tablet for "virtio:input"`, linked with `tablet <- kernel ...`). Only device types whose requests carry no addresses of their own are handed out, and GPUs, whose one such request the kernel makes itself (not a balloon, yet). Each driver gets at most 1 MiB of buffers, and a GPU's driver 32 MiB of backings for its pixels.

The first virtio driver is **virtio-rng** ([`drivers/virtio-rng.sq`](drivers/virtio-rng.sq), now written in Squire), which serves `squire:random/entropy` ([`system/random.sq`](system/random.sq)); the shell's new `random` command reads from it. It starts its device as it starts (its top-level code), so a device it cannot set up fails its graph step:

```
component virtio-rng = services/random/drivers/virtio-rng.wasm
instance virtio-rng = virtio-rng restart
    console <- kernel
    device <- kernel virtio-rng
```

The QEMU test also runs a driver that misbehaves on purpose ([`system/tests/rogue-driver`](system/tests/rogue-driver), on a second entropy device): it asks for the kernel's feature bits, allocates past its budget, has the device write 4096 bytes into a 16-byte buffer, reads a buffer through a handle it already gave the device, and traps with a buffer in flight. Each is refused or trapped, the device is reset under the buffer it had, and after three restarts the driver still reads entropy. The queue and transport code is unit tested against a simulated device that only touches memory the kernel allocated, under Miri too. An SMMUv3 can come later behind the same interface, for real hardware.

Milestone 7: compile once, compile fast. The compiler component now runs as **native aarch64 code** instead of Pulley bytecode: the boot image carries it precompiled both ways, and the kernel makes the pages of its code read-only and executable (and plain data again when it is unloaded). Native code needs nothing else from the kernel: with signals-based traps off, it checks bounds and raises traps by calling into Wasmtime, as Pulley does. What it compiles is still Pulley bytecode. Every component it compiles goes into a **compile cache** for the rest of the boot ([`crates/runtime/src/cache.rs`](crates/runtime/src/cache.rs)), keyed by a SHA-256 of the component and of the Wasmtime version and engine configuration, so the same component is compiled once. The QEMU test composes `ping` with `pong` twice and checks the second comes from the cache.

| init (48 KB) compiled with | Pulley compiler | native compiler |
| --- | --- | --- |
| host (`squire-mkimage run`, x86_64) | 2.2 s | 0.13 s |
| QEMU (release kernel, TCG on x86_64) | 53.6 s | 3.2 s |

`compiler=pulley` on the kernel command line (or `squire-mkimage run --compiler pulley`) brings back the Pulley compiler to compare. The compiler is still the one thing compiled on the host; since the storage milestone the cache persists across boots.

Milestone 8, built before 7: the first driver as a component. The PL011 UART driver ([`drivers/pl011.sq`](drivers/pl011.sq), now written in Squire) is an ordinary component. The kernel gives it a device ([`wit/hw.wit`](wit/hw.wit)): the UART's registers, only those it needs and only the bits it may write (the kernel keeps the line setup for its own console), and its interrupt line, which the driver waits on. Typing at the serial console reaches the **shell** ([`system/shell`](system/shell), now written in Squire) through the driver, over a kernel link to `squire:serial/port` ([`system/serial.sq`](system/serial.sq)). The composition graph ([`system/boot.graph`](system/boot.graph)) starts both:

```
component pl011 = services/shell/drivers/pl011.wasm
instance pl011 = pl011 restart
    console <- kernel
    device <- kernel uart

component shell = services/shell/shell.wasm
instance shell = shell
    console <- kernel
    port <- pl011
spawn shell
```

Typing Ctrl-\ makes the driver trap on purpose. The planning doc's crash decision is now built: the instance is gone, the call in progress fails, and its supervisor decides on a restart. The shell's `read` returns `result<list<u8>, string>`, so the shell gets an error rather than trapping too; `restart` in the graph has the kernel start a fresh driver in its place (at most 5 times a minute), and the shell carries on with it. The QEMU test types commands, crashes the driver and checks the shell still answers.

Milestone 6: async and scheduling. Everything runs as a task on the kernel's scheduler ([`crates/sched`](crates/sched)): init, each instance it spawns, and the kernel's own bookkeeping. Every call into WebAssembly is async (Wasmtime's `call_async`), and a guest gives the CPU back in two ways: when it waits, and when the timer interrupt advances Wasmtime's epoch, 100 times a second. So a component that loops forever without calling anything still shares the CPU. The composition graph can `spawn` an instance's `run` in a task of its own:

```
component spinner = apps/spinner.wasm
instance spinner-1 = spinner
    console <- kernel
    clock <- kernel
instance spinner-2 = spinner
    console <- kernel
    clock <- kernel
spawn spinner-1
spawn spinner-2
```

Both spinners count in a loop that never ends and never waits, and both keep printing their progress, as does everything else (the QEMU test checks it). The kernel is also an async host for the component model, the ABI that WASI 0.3 is built on: apps export `run` as an `async func`, and the kernel's timer (`squire:clock/timer`, [`wit/clock.wit`](wit/clock.wit)) is one. `beat` ([`apps/beat`](apps/beat)) waits on it twice at once, a tick every 300 ms and a tock every 500 ms, so they interleave inside one component.

Milestone 5 made init ([`system/init`](system/init)) the one component the kernel starts, with an interface no other component gets ([`wit/init.wit`](wit/init.wit)): compile a component, compose components, start an instance with each import linked to the kernel or to another instance, and run or spawn it. Init follows the **composition graph** (the demos are in [`system/demos.graph`](system/demos.graph)), which is the boot configuration and the security policy in one: a component can use exactly what its links give it, and a component with an import left unlinked does not start. Take out hello's console link and hello cannot log (`system/tests/no-console.graph`, which the QEMU test checks).

The graph also wires `ping` to `pong` both ways from milestone 4: over **kernel links** to one shared `pong` instance (each component in its own Wasmtime store, the kernel forwarding every call, [`crates/link`](crates/link)), and composed with `pong` into one component on the device (**fused links**, no kernel code between them). Under QEMU (Pulley interpreter, release build) a call that does nothing costs about 2.6 µs over a fused link and 27 to 37 µs over a kernel link, against 0.8 to 1.2 µs for a call inside one component. Before milestone 6 it was 1.3 and 4.9 µs: Wasmtime's component-model concurrency, which the async host needs, keeps track of a task for every call between components, and the kernel link now waits its turn for the callee and calls it on a fiber of its own.

Milestones 1 (boot on aarch64 in QEMU's `virt` machine), 2 (Wasmtime compiling on the device), 3 (apps as components in the `squire:console` world, [`wit/console.wit`](wit/console.wit)) and 4 (two components talking) are done too.

This is a hobby project, built for fun and curiosity.

## Getting started

You need [rustup](https://rustup.rs), QEMU (`qemu-system-aarch64`: `brew install qemu` or `apt install qemu-system-arm`) and e2fsprogs (`brew install e2fsprogs`; most Linux systems have it). `rust-toolchain.toml` pulls in the targets and components (aarch64, wasm32, `llvm-tools`). The TypeScript apps need [Node.js](https://nodejs.org) and StarlingMonkey's componentizer, which the first build makes from source with `tools/js/install-starling.sh` (about 6 minutes; it downloads WASI-SDK, just and wasm-tools for Linux or macOS if they're missing).

```sh
cd kernel
cargo run --release       # build the kernel and boot image, boot in QEMU to the shell; quit with Ctrl-A X
SQUIRE_CMDLINE="-- system/demos.graph system/boot.graph" cargo run --release   # the demos too
```

```sh
tools/check.sh            # everything CI runs: fmt, clippy, unit tests, Miri, cargo-deny, ShellCheck, QEMU boot test
tools/qemu-test.sh        # just the QEMU end-to-end boot test
tools/build-image.sh      # just the boot image (target/squire/boot.img) and a fresh disk
tools/build-image.sh --wire   # the same, writing system/boot.graph again after a change to a service
```

See [kernel/README.md](kernel/README.md) for more.

## How a program gets to run

On the host, once per build:

1. `cargo` builds `components/compiler` (Wasmtime's Cranelift and Winch compilers), init (`system/init`), the Squire language's REPL (`lang`), the store (`system/store`), the app `apps/beat` and the services (`components/netstack`, `components/egress`) for `wasm32-unknown-unknown`. `wit-bindgen` generates their bindings and embeds their WIT worlds. The TypeScript apps (`apps/ts-hello`, `apps/ts-greet`) are checked and componentized with StarlingMonkey by `tools/js/build.mjs`, and `mkimage` takes their shared JavaScript engine out of them into one module, precompiled once.
2. `tools/mkimage` turns them into components (packaging, not compilation), compiles each Squire file or package (`components/todo.sq`, `components/pong.sq`, the packages `system/shell` and `components/http`, `drivers/pl011.sq`, `drivers/virtio-rng.sq`, `drivers/virtio-net.sq` and `drivers/virtio-blk.sq`, and the apps written in Squire, `apps/hello.sq`, `apps/spinner.sq`, `apps/ping.sq` and the package `apps/fetch`) to a component of its world, precompiles the compiler to native aarch64 code (and to Pulley bytecode, to compare with), keeping both next to the image until the compiler or mkimage changes, and packs it with the other components, the composition graphs and a new key for sealing compiled code into `boot.img`, a tar archive. `squire-mkimage disk` makes a fresh ext4 disk with the store's layout and the apps the shell can run from it.

On the device, every boot:

1. QEMU loads the kernel and hands it `boot.img` as an initrd.
2. The kernel loads the precompiled compiler component into Wasmtime, in an engine of its own for native code, with its code pages made executable.
3. The compiler compiles init to native code with Winch, on the device, and the kernel starts it, as a task on its scheduler, with the console and `squire:init/kernel`. The words after `--` on the kernel command line are init's arguments: the graphs to follow, if not `system/boot.graph`.
4. Init follows the graph: it has the kernel compile each component it starts (each once, when it first starts, so a component only composed into others is never compiled by itself: the kernel keeps what it compiled in a cache for the rest of the boot; what starts is compiled again with Cranelift in the background), start instances with the links it lists, and call their `run` exports. In `system/boot.graph` that is the block driver, linked to the virtio disk, and the store, linked to it, which from then on keeps what the kernel compiles (and finds what it compiled in an earlier boot); then the serial driver, linked to the UART, the entropy driver, linked to a virtio entropy device, the Squire language's REPL, linked to nothing, the to-do service written in Squire, linked to the console, the network, and the shell, linked to them and to the launcher, spawned to run forever; then the GPU's and the input devices' drivers, the compositor, linked to them, and sketch and counter, linked to the compositor, spawned too.
5. Typing raises the UART's interrupt. The kernel masks it and raises a signal that the scheduler sees on its next pass; it wakes the driver, which was waiting for it inside the shell's `read`. The driver reads the bytes and returns them to the shell, which echoes them through the driver's `write`.
6. `random` in the shell calls the entropy driver, which hands a buffer to its device's queue and waits. The kernel writes the buffer's address into the ring and notifies the device; the device fills the buffer and raises its interrupt, and the kernel gives the buffer back to the driver, which copies the bytes out for the shell.

With `system/demos.graph`, `hello` greets its arguments, `ping` calls `pong` over both kinds of link and times them, two `spinner`s run forever in tasks of their own, and `beat` waits on two timers at once.

The kernel and `squire-mkimage run` (the same on a host, for debugging) share this code: [`crates/runtime`](crates/runtime).

Only the compiler is compiled on the host, because the device needs a compiler to start with. Everything else is compiled by the device itself. All three Wasmtime users (mkimage, the compiler component and the kernel) share one engine configuration (`crates/engine`) and one pinned Wasmtime version.

## Repository layout

Squire is a monorepo: the kernel, the system components, the shell, built-in apps and, later, the Squire language all live here. One Cargo workspace; each crate builds for its own target.

```
kernel/      Rust no_std kernel for aarch64 (boot, memory, interrupts, Wasmtime runtime, linker, scheduler)
wit/         The Squire WIT worlds: system interfaces, resources and labels (today: console, clock and timer, devices, virtio (with the kernel's part of a GPU), block devices, storage, the launcher, serial ports, entropy, the network, the language's REPL, the to-do service, init, the lifecycle every Squire component exports, the compiler, ping, demos, the WASI adapter), and WASI 0.3's (wit/wasi)
components/  Base components: on-device compiler, pong, the network stack, egress and HTTP (in Squire), the to-do service and the compositor in Squire, paint (a Rust crate joined into the compositor), the WASI adapter (today); console (planned)
drivers/     Drivers, as components: the PL011 UART, virtio entropy, network, disks, GPUs and input devices (today)
crates/      Rust libraries shared by the kernel, components and tools (Wasmtime config, kernel links, the boot image runtime, the scheduler, virtqueues and DMA buffers, the store)
lib/         Squire libraries, compiled into the packages that use them (today: HTTP, terminals, and ext4, which reads the file system, so far only in tests)
system/      Higher-level OS: init, the composition graphs, the shell, the store and test components (today); file browser, providers (planned)
services/    What each service provides (NAME/service.sqd); its components are still in components/, drivers/, system/ and lang/
apps/        Built-in apps (today: hello, spinner, ping, fetch, sketch and counter, written in Squire, the last two with windows; beat, in Rust; squire:console components; and ts-hello and ts-greet, in TypeScript)
lang/        The Squire language: its REPL component (parser, type checker, interpreter, compiler)
web/         The web REPL: the language component in a browser, served by a Cloudflare Worker
tools/       Boot image builder (mkimage), TypeScript app builder (tools/js), QEMU runner, dev scripts
docs/        Design notes (planned)
```
