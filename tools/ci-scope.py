#!/usr/bin/env python3
"""Say which of CI's checks a pull request needs, from the files it changes.

    tools/ci-scope.py FILE...            what a change to these files runs
    tools/ci-scope.py --job JOB [WHICH]  in CI (.github/workflows/ci.yml): the
                                         same for the pull request, and `run`,
                                         whether this job has any part in it

A pull request that changes a file this knows nothing of runs everything, and
one that changes the language nearly so: all but what checks the kernel's own
code and the list of dependencies. Master runs everything whatever changed, so
what this leaves out by mistake shows there.

Of the rest, what depends on what comes from the repository itself:

- A Squire program (a package's folder, or a file on its own) is affected by
  its files, the libraries its package.sqd names, and the generated WIT of
  the interfaces it names.
- A crate is affected by its files, the crates its Cargo.toml has a path to,
  and the WIT it names. The tests of a few run Squire programs (RUNS).

A job that has nothing to do still starts, and ends in seconds: master's
ruleset waits for each by its name, and a job that decided for the others
would have them wait for a free runner twice.
"""

import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# The Squire programs that the tests of crates run, other than those in the
# crate's own folder: by nextest's name for the test binary.
RUNS = {
    "components/egress": ["squire-tls-tests"],
    "components/netstack": ["squire-net-tests"],
    "components/ssh": ["squire-ssh-tests"],
    "components/todo.sq": ["squire-cli", "squire-mkimage"],
    "components/wasi.sq": ["squire-mkimage"],
    "system/store": ["squire-store::judges"],
}
# What `squire test` runs on, and with --timing. Crates and the language's own
# test programs have Squire code too, which their tests run.
TESTED = [
    *("apps", "components", "drivers", "lib", "system", "tools/wiring", "lang/examples", "lang/parser"),
    *("lang/packages/geometry", "lang/packages/text"),
]
# What a change to the language has no part in, unless other files do.
NOT_LANGUAGE = {"fmt", "clippy", "kernel", "miri", "deny", "shellcheck"}
TIMED = ["apps", "components", "drivers", "lib", "system", "lang/examples"]
# Tested along with whatever else is, as `squire test` fails if it finds no
# test to run (or with --timing, none that makes a secret). This has both.
COMPANION = "lib/sha256"
# What the boot image has, with the libraries it uses.
IMAGE = ["apps", "components", "drivers", "system", "services"]
# The crates whose code runs in the QEMU tests, or makes what does.
BOOTED = {"squire-kernel", "squire-compiler", "squire-mkimage", "rogue-driver"}
MIRI = {"squire-sched", "squire-virtio"}
# Test programs that are the language's own: nothing else has them.
LANG_PROGRAMS = ("lang/programs/", "lang/worlds/")
# WIT that the compiler and its tools are built with.
LANG_WIT = {"squire-parser", "squire-wiring"}
# Scripts and settings, by what uses them: a check's name below, or None.
SCRIPTS = {
    "deny.toml": "deny",
    "rustfmt.toml": "fmt",
    "tools/build-image.sh": "qemu",
    "tools/build-web.sh": "web",
    "tools/check.sh": None,
    "tools/gen-wit.sh": "qemu_release",
    "tools/get-pi-firmware.sh": None,
    "tools/install-pi-qemu.sh": "qemu_release",
    "tools/js/": "qemu",
    "tools/make-pi-card.sh": "qemu_release",
    "tools/net-test-server.py": "qemu",
    "tools/pi-test.sh": "qemu_release",
    "tools/prune-target.sh": None,
    "tools/qemu-run.sh": "qemu",
    "tools/qemu-test.sh": "qemu",
    "tools/read-screen.py": "qemu_release",
    "tools/seed.sh": None,
    "tools/ssh-test.sh": "qemu",
}
NOTHING = (".github/dependabot.yml", ".github/workflows/deploy-web.yml", ".github/workflows/seed.yml")
CHECKS = ["fmt", "clippy", "kernel", "miri", "deny", "shellcheck", "web", "qemu_release", "qemu_debug"]


def text(path):
    return path.read_text(errors="replace")


def under(file, folders):
    return any(file == folder or file.startswith(folder + "/") for folder in folders)


def closure(start, uses):
    """`start`, and whatever it reaches through `uses`."""
    found, todo = set(), list(start)
    while todo:
        if (one := todo.pop()) not in found:
            found.add(one)
            todo += uses.get(one, ())
    return found


def reverse(uses):
    out = {}
    for one, others in uses.items():
        for other in others:
            out.setdefault(other, set()).add(one)
    return out


class Repository:
    def __init__(self, root, files):
        self.root = root
        self.packages = sorted((f[: -len("/package.sqd")] for f in files if f.endswith("/package.sqd")), key=len)
        # Each Squire program's files.
        self.programs = {}
        for file in files:
            if program := self.program(file):
                self.programs.setdefault(program, []).append(file)
        self.libraries = {}
        for package in self.packages:
            named = re.findall(r'^library .*path: "([^"]+)"', text(root / package / "package.sqd"), re.M)
            self.libraries[package] = {os.path.normpath(f"{package}/{path}") for path in named}
        # Each crate's folder and what it uses.
        self.crates, paths = {}, {}
        workspace = tomllib.loads(text(root / "Cargo.toml"))["workspace"]["dependencies"]
        for file in files:
            if file.endswith("/Cargo.toml"):
                folder = os.path.dirname(file)
                manifest = tomllib.loads(text(root / file))
                name = manifest["package"]["name"]
                self.crates[name] = folder
                parts = [manifest, *manifest.get("target", {}).values()]
                kinds = ("dependencies", "dev-dependencies", "build-dependencies")
                paths[name] = set()
                for key, needs in ((k, n) for p in parts for d in kinds for k, n in p.get(d, {}).items()):
                    if isinstance(needs, dict) and needs.get("workspace"):
                        needs, folder_of = workspace[key], ""
                    else:
                        folder_of = folder
                    if isinstance(needs, dict) and "path" in needs:
                        paths[name].add(os.path.normpath(os.path.join(folder_of, needs["path"])))
        folders = {folder: name for name, folder in self.crates.items()}
        self.crate_uses = {name: {folders[p] for p in uses} for name, uses in paths.items()}
        self.wit = {Path(f).stem: text(root / f) for f in files if f.startswith("wit/gen/")}
        self.rust = [f for f in files if f.endswith(".rs")]

    def program(self, file):
        """The Squire program that `file` is part of."""
        if packages := [p for p in self.packages if file.startswith(p + "/")]:
            return packages[-1]
        if file.endswith(".sq"):
            tested = file.removesuffix("_test.sq") + ".sq"
            return tested if file.endswith("_test.sq") and (self.root / tested).exists() else file
        return None

    def crate(self, file):
        found = [name for name, folder in self.crates.items() if file.startswith(folder + "/")]
        return max(found, key=lambda name: len(self.crates[name]), default=None)

    def test(self, crate, file):
        """The test binary of `crate` that `file` belongs to, or the crate if
        that is no single one."""
        if found := re.search(r"/tests/(\w+)(\.rs|/)", file):
            folder = self.root / self.crates[crate] / "tests"
            if any((folder / main).exists() for main in (f"{found[1]}.rs", f"{found[1]}/main.rs")):
                return f"{crate}::{found[1]}"
        return crate

    def names_wit(self, changed):
        """The programs and crates that name the generated WIT `changed`,
        or WIT that does."""
        name = {wit: re.compile(rf"\b{wit.replace('-', ':', 1)}\b(?!-)") for wit in self.wit}
        uses = {wit: {w for w, r in name.items() if w != wit and r.search(t)} for wit, t in self.wit.items()}
        wits = closure(changed, reverse(uses))
        used = [name[wit] for wit in wits if wit in name]
        programs = {
            program
            for program, files in self.programs.items()
            if any(r.search(text(self.root / f)) for f in files for r in used)
        }
        crates = {self.crate(f) for f in self.rust if any(f"{w}.wit" in text(self.root / f) for w in wits)}
        return programs, crates - {None}


def everything():
    return {check: True for check in CHECKS} | {
        "test_parts": 3,
        "test_filter": "all()",
        "doc_tests": True,
        "test_programs": " ".join(TESTED),
        # The tests of crates check all of them.
        "check_programs": "",
        "timing_tools": True,
        "timing_programs": " ".join(TIMED),
    }


def scope(changed, repository):
    """What a change to the files `changed` runs, and why if that is no choice of a few."""
    on = dict.fromkeys(CHECKS, False)
    programs, crates, binaries, wits = set(), set(), set(), set()
    booted, language = False, None
    for file in changed:
        crate, script = repository.crate(file), next((s for s in SCRIPTS if file.startswith(s)), None)
        if file.endswith(".sh"):
            on["shellcheck"] = True
        if file.endswith((".md", "LICENSE", ".gitignore")) or file in NOTHING:
            pass
        elif script:
            for check in [SCRIPTS[script]] if SCRIPTS[script] != "qemu" else ["qemu_release", "qemu_debug"]:
                if check:
                    on[check] = True
        elif file.startswith("wit/gen/") and Path(file).stem not in LANG_WIT:
            wits.add(Path(file).stem)
        elif file.startswith("lang/parser/") and file.endswith("_test.sq"):
            programs.add("lang/parser")
        elif file.startswith(LANG_PROGRAMS):
            binaries.add("lang")
        elif under(file, ["lang", "tools/wiring"]):
            language = f"{file} is the language's"
            if crate and file.endswith((".rs", "Cargo.toml")):
                on["clippy"] = on["fmt"] = True
                on["deny"] |= file.endswith("Cargo.toml")
        elif under(file, ["wit"]):
            return everything(), f"{file} is in the kernel, the language and more"
        elif program := repository.program(file):
            programs.add(program)
        elif crate:
            on["clippy"] = on["fmt"] = True
            on["deny"] |= file.endswith("Cargo.toml")
            if file.startswith(f"{repository.crates[crate]}/tests/"):
                binaries.add(repository.test(crate, file))
            else:
                crates.add(crate)
        elif file.startswith("web/"):
            on["web"] = True
        elif under(file, IMAGE):
            # The graphs of services, and what else goes into the image.
            booted = True
            binaries |= {"lang", "squire-mkimage"} if file.endswith(".sqd") else set()
        else:
            return everything(), f"nothing says what {file} is for"

    if wits:
        more_programs, more_crates = repository.names_wit(wits)
        programs |= more_programs
        crates |= more_crates
        booted = True
    # On the host, the kernel's library uses no other crate.
    on["kernel"] = on["miri"] = "squire-kernel" in crates
    crates = closure(crates, reverse(repository.crate_uses))
    if "lang" in crates:
        language = "a crate that the language uses changed"
    programs = closure(programs, reverse(repository.libraries))
    booted |= any(under(program, IMAGE) for program in programs)
    for program in programs:
        binaries.update(RUNS.get(program, ()))
        # Such as crates/store/tests/ext4/program.
        if crate := repository.crate(program + "/"):
            binaries.add(repository.test(crate, program + "/"))
    binaries |= crates - {"squire-kernel"}

    on["miri"] |= bool(crates & MIRI)
    on["web"] |= bool(crates & {"web-printer", "squire-mkimage"})
    # The kernel is the same whatever Squire programs it runs, so one build of
    # it is enough for those.
    on["qemu_debug"] |= bool(crates & BOOTED)
    on["qemu_release"] |= on["qemu_debug"] or booted

    if language:
        rest = {name: value for name, value in everything().items() if name not in NOT_LANGUAGE}
        return on | rest, language

    def makes_secrets(program):
        files = [f for p in closure([program], repository.libraries) for f in repository.programs.get(p, ())]
        return any("secret(" in text(repository.root / f) for f in files)

    def with_companion(programs):
        return " ".join(sorted({*programs, COMPANION})) if programs else ""

    checked = {p for p in programs if (repository.root / p).exists()}
    tested = {p for p in checked if under(p, TESTED)}
    timed = {p for p in checked if under(p, TIMED) and makes_secrets(p)}
    tools = "squire-cli" in crates
    filters = [f"binary_id({b})" if "::" in b else f"package({b})" for b in sorted(binaries)]
    return on | {
        # Each part builds all the tests first, which is only worth it for
        # many.
        "test_parts": 0 if not binaries else 1 if len(binaries) <= 2 else 3,
        "test_filter": " + ".join(filters),
        "doc_tests": bool(crates - {"squire-kernel"}),
        "test_programs": " ".join(TESTED) if tools else with_companion(tested),
        "check_programs": " ".join(sorted(checked)),
        "timing_tools": tools,
        "timing_programs": " ".join(TIMED) if tools else with_companion(timed),
    }, None


def runs(plan, job, which=None):
    """Whether `plan` has something for a job of CI's (part or profile `which`)."""
    match job:
        case "test":
            return int(which) <= plan["test_parts"]
        case "test-squire":
            return bool(plan["kernel"] or plan["check_programs"] or plan["test_programs"])
        case "timing":
            return bool(plan["timing_programs"])
        case "qemu":
            return plan[f"qemu_{which}"]
        case _:
            return plan[job]


def git(*args):
    return subprocess.run(["git", "-C", ROOT, *args], check=True, capture_output=True, text=True).stdout.splitlines()


def main():
    files = git("ls-files")
    for path in [*RUNS, *TESTED, *TIMED, *IMAGE, *SCRIPTS, *LANG_PROGRAMS, COMPANION]:
        if not (ROOT / path).exists():
            sys.exit(f"tools/ci-scope.py names {path}, which is not there")
    args, why = sys.argv[1:], None
    job = args[1:] if args[:1] == ["--job"] else None
    if job is None:
        plan, why = scope(args, Repository(ROOT, files))
    elif os.environ.get("GITHUB_EVENT_NAME") == "pull_request":
        # The commit checked out merges the pull request into its base. A file
        # that moved is in both places.
        changed = git("diff", "--name-only", "--no-renames", "HEAD^1", "HEAD")
        plan, why = scope(changed, Repository(ROOT, files))
    else:
        plan, why = everything(), "this is no pull request"
    if job:
        plan["run"] = runs(plan, *job)
    for name, value in plan.items():
        if value:
            print(f"{name}: {'yes' if value is True else value}")
    if why:
        print(f"All that depends on it runs: {why}.")
    elif job and not plan["run"]:
        print("Nothing here depends on what this pull request changes.")
    if out := os.environ.get("GITHUB_OUTPUT"):
        # What is off is empty, which GitHub takes for false.
        with open(out, "a") as f:
            f.writelines(f"{name}={'true' if value is True else value or ''}\n" for name, value in plan.items())


if __name__ == "__main__":
    main()
