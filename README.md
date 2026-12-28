# Squire OS

A small, exploratory operating system: a tiny Rust kernel hosting WebAssembly components that connect to each other through typed interfaces. There are no processes. A component can use only what it is linked to, so nothing has ambient authority.

**North star:** a personal system that serves its user, not the companies whose apps run on it.

- **Private by construction:** apps and agents can use your data but cannot carry it off without your consent.
- **Malleable:** the running system can be inspected and changed live, like a Lisp machine or Emacs.
- **Agent-native:** AI agents are first-class users with scoped, auditable access.

This is a hobby project, built for fun and curiosity. It runs in QEMU today. Nothing about it is stable.

## How it works

Everything above the kernel is a WebAssembly component: drivers, services, the shell and apps. Each has typed imports and exports, described in [WIT](https://component-model.bytecodealliance.org/design/wit.html).

At boot the kernel starts one component, **init**, which follows a graph ([`system/boot.sqd`](system/boot.sqd)) that lists every component to start and what each import is linked to. That graph is the boot configuration and the security policy in one. The build generates it from what each service says it provides and what the components import, and it is checked in, so a review shows every link that changes.

Components run as native code. What boot needs is compiled when the image is built. Everything else is compiled on the device by a compiler that is itself a component: quickly at first (with Winch), then again in the background for speed (with Cranelift).

## What works today

- **Kernel:** boots on aarch64, on QEMU's `virt` machine and the Raspberry Pi 4 (so far tested in emulation, and showing only its log), runs components on [Wasmtime](https://wasmtime.dev), preempts the ones that never wait, and restarts those that crash if the graph says so.
- **Drivers:** the serial port, disk, network card and entropy device each have a driver written in Squire. Drivers are untrusted: the kernel owns the DMA memory and queues, and a driver never sees a physical address.
- **Storage:** an ext4 disk with versioned files, a journal, and separate zones for the system, the user and each app.
- **Network:** TCP/IP, and a single way out that speaks only TLS, to hosts the configuration allows (and to one address without it, where a language model runs). Apps use an HTTP service on top of it.
- **Shell:** a text console for browsing files, fetching web pages, starting and stopping programs, and powering the machine off.
- **Agent:** `ask` in the shell hands a task to a language model that runs on a server of yours. The agent reads and changes files in the folder you are in, and nothing else, and `ask --undo` puts back what it changed.
- **The Squire language:** statically typed, with familiar syntax, compiled to WebAssembly GC. It has a REPL, packages, unit tests and a strict checker, and most new components are written in it.
- **TypeScript:** apps can be written in TypeScript, and share one JavaScript engine.

```
sq> fn fib(n: Int) -> Int {
..>   if n < 2 { n } else { fib(n - 1) + fib(n - 2) }
..> }
fib : fn(Int) -> Int, pure
sq> [1, 2, 3].iter().map(fn(x) { fib(x + 10) }).to_list()
[89, 144, 233] : List<Int>
```

## Where it is going

- **Privacy that follows the data:** labels that stay with data as it moves between components, and grants from the user that let it leave for a particular place.
- **A graphical system:** GPU and input drivers, a compositor, and apps with windows.
- **Live change:** services you can open, edit and update while the system runs.
- **Agents as users:** an agent that uses more than files, through the same links and grants as everything else, and can reshape the system with your approval.
- **More of Squire in Squire:** the parts of the language's tools and of the image build that are still in Rust.
- **Real hardware:** a Raspberry Pi 4 you can use, with a keyboard and a display.

## Getting started

You need:

- [rustup](https://rustup.rs), which installs the right toolchain from `rust-toolchain.toml`
- QEMU (`brew install qemu` or `apt install qemu-system-arm`)
- e2fsprogs, for making disks (`brew install e2fsprogs`; most Linux systems have it)
- [Node.js](https://nodejs.org), for the TypeScript apps

The first build also builds the JavaScript engine from source, which takes several minutes.

```sh
cd kernel
cargo run --release       # build everything and boot to the shell; quit with shutdown, or Ctrl-A X
```

Type `help` at the shell to see its commands, or `squire` for the language's REPL. The disk (`target/squire/disk.img`) keeps what you write from one boot to the next. [kernel/README.md](kernel/README.md) has more ways to run the kernel, including on a Raspberry Pi 4.

To use the agent, run a language model on the same computer with [LM Studio](https://lmstudio.ai) 0.4.30 or newer. Download a model that can use tools, start the server in the Developer tab, on port 1234, and give the model a context length of 32K or more. Then, at Squire's shell:

```
Files> ask what is in readme.txt?
Files> ask write a packing list for a weekend by the sea to trip.txt
Files> ask --undo
```

What you say goes to that server and no further. To use a server elsewhere, or another port, build with `SQUIRE_MODEL_SERVER=ADDRESS:PORT`. If the server has several models, name one in [`system/models.sqd`](system/models.sqd): without that, Squire uses the first that the server lists.

To log in over SSH, name your ed25519 public key when you build:

```sh
cd kernel
SQUIRE_SSH_KEYS=~/.ssh/id_ed25519.pub SQUIRE_SSH_PORT=2222 cargo run --release
ssh -p 2222 localhost             # the shell, from another terminal
ssh -p 2222 localhost ls          # or one command
scp -P 2222 app.wasm localhost:apps/    # copy a file to it, or from it
```

Whoever has that key can do all that the shell can. There are no passwords, any user name will do, and an image built without a key serves no SSH. The image holds the server's own secret key, so do not share it. `tools/make-pi-card.sh` takes `SQUIRE_SSH_KEYS` too.

To work on Squire code from the host:

```sh
cargo run -p squire-cli -- check app.sq            # type-check a file or package
cargo run -p squire-cli -- api lib/http            # what a file or package offers, as signatures
cargo run -p squire-cli -- api --prove lib/ext4    # the same, and which contracts are proved
cargo run -p squire-cli -- test apps components    # run the `test` blocks in files, packages or folders
```

To try the language in a browser, see [`web/`](web).

To check a change:

```sh
tools/check.sh                # everything CI runs
tools/qemu-test.sh            # just the end-to-end test in QEMU
tools/build-image.sh --wire   # build the boot image, updating system/boot.sqd after a change to a service
```

## Repository layout

```
kernel/      The kernel, for aarch64
crates/      Rust libraries shared by the kernel, components and tools
wit/         Interfaces between components
system/      Init, the shell, the store, the boot graph and the end-to-end tests' components
services/    What each service provides
components/  Services and other base components, including the on-device compiler
drivers/     Drivers, in Squire
apps/        Built-in apps, in Squire and TypeScript
lib/         Squire libraries
lang/        The Squire language: checker, interpreter, compiler and REPL
web/         The REPL in a browser
tools/       The boot image builder, the `squire` command line tool, and test scripts
```
