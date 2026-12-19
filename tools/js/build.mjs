#!/usr/bin/env node
// Build a TypeScript (or JavaScript) app into a component for the boot
// image: check it against TypeScript declarations generated from its WIT
// world, strip its types, and componentize it with StarlingMonkey, which
// runs its top level and snapshots the engine with Wizer.
//
//   node tools/js/build.mjs --world WORLD --out APP.wasm ENTRY.ts WIT...
//
// WORLD is a qualified world name, such as squire:ts-demo/hello; the WIT
// files are the world's own file and the files of every package it uses,
// in any order. ENTRY is the app's main module; the modules it imports
// from its own directory come along. The output is a component, which
// tools/mkimage packs into the image as it is.
//
// - Checking: `tsc` with `strict` and `erasableSyntaxOnly`, against the
//   declarations `starling-componentize types` writes for the world, so a
//   call with the wrong types, a misspelled import, or an export the world
//   lacks or types differently fails the build.
// - Stripping: only erasable TypeScript syntax is allowed (no enums,
//   namespaces or parameter properties), so `tsc` emits the code as it
//   was written, less its types, at target ESNext (`using` stays `using`).
// - Componentizing: `starling-componentize` (starlingmonkey-ng, which
//   tools/js/install-starling.sh builds) without WASI's HTTP, filesystem
//   and standard streams, which Squire does not serve: apps print with
//   squire:console. What it does import of WASI (clocks, random, the
//   environment, exit) the WASI adapter serves (wit/wasi-adapter.wit).
//
// Environment:
//   STARLING_COMPONENTIZE  the starling-componentize binary (default: the
//                          one install-starling.sh built, else PATH)
import { spawnSync } from "node:child_process";
import {
    copyFileSync,
    existsSync,
    mkdirSync,
    mkdtempSync,
    readdirSync,
    readFileSync,
    rmSync,
    statSync,
    writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, "../..");
const usage = "usage: node tools/js/build.mjs --world WORLD --out APP.wasm ENTRY.ts WIT...";

function fail(message) {
    console.error(`tools/js/build.mjs: ${message}`);
    process.exit(1);
}

function parseArgs(argv) {
    let world;
    let out;
    const rest = [];
    for (let i = 0; i < argv.length; i++) {
        if (argv[i] === "--world") world = argv[++i];
        else if (argv[i] === "--out") out = argv[++i];
        else rest.push(argv[i]);
    }
    const [entry, ...wit] = rest;
    if (!world || !out || !entry || wit.length === 0) fail(usage);
    return { world, out: resolve(out), entry: resolve(entry), wit: wit.map((w) => resolve(w)) };
}

function run(command, args, what) {
    const result = spawnSync(command, args, { stdio: ["ignore", "inherit", "inherit"] });
    if (result.error?.code === "ENOENT" && command === starling) {
        fail(`${what}: no ${command}; run tools/js/install-starling.sh to build it, or set STARLING_COMPONENTIZE`);
    }
    if (result.error) fail(`${what}: ${result.error.message}`);
    if (result.status !== 0) fail(`${what} failed`);
}

function componentizer() {
    if (process.env.STARLING_COMPONENTIZE) return process.env.STARLING_COMPONENTIZE;
    const built = join(root, "target/starling/bin/starling-componentize");
    return existsSync(built) ? built : "starling-componentize";
}

/// The `package` line of a WIT file: its package name, without the version.
function packageOf(file) {
    const match = readFileSync(file, "utf8").match(/^\s*package\s+([a-z0-9-]+:[a-z0-9-]+)(@[^;\s]+)?\s*;/m);
    if (!match) fail(`${file} has no package line`);
    return match[1];
}

const { world, out, entry, wit } = parseArgs(process.argv.slice(2));
const worldPackage = world.split("/")[0];
const worldName = world.split("/")[1];
if (!worldName) fail(`${world} is not a qualified world name (package:name/world)`);

// Nothing to do if the output is newer than every input: the app's
// directory, the WIT, this script, TypeScript and the componentizer.
const starling = componentizer();
const inputs = [
    ...readdirSync(dirname(entry), { recursive: true }).map((f) => join(dirname(entry), f)),
    ...wit,
    fileURLToPath(import.meta.url),
    join(here, "package-lock.json"),
    starling,
];
if (existsSync(out)) {
    const built = statSync(out).mtimeMs;
    if (inputs.every((input) => !existsSync(input) || statSync(input).mtimeMs < built)) {
        process.exit(0);
    }
}

const work = mkdtempSync(join(tmpdir(), "squire-js-"));
try {
    // The layout WIT tools expect: the world's package at the top, the
    // packages it uses under deps/.
    const witDir = join(work, "wit");
    mkdirSync(join(witDir, "deps"), { recursive: true });
    let found = false;
    for (const file of wit) {
        const pkg = packageOf(file);
        if (pkg === worldPackage) {
            copyFileSync(file, join(witDir, basename(file)));
            found = true;
        } else {
            const dir = join(witDir, "deps", pkg.replace(":", "-"));
            mkdirSync(dir, { recursive: true });
            copyFileSync(file, join(dir, basename(file)));
        }
    }
    if (!found) fail(`no WIT file has the package ${worldPackage}`);

    const target = ["-w", witDir, "-n", worldName, "--disable", "http,filesystem,stdio"];

    // Check and strip.
    const declarations = join(work, "world.d.ts");
    run(starling, [...target, "--quiet", "types", "-o", declarations], "generating the world's declarations");
    // The app must export what the world does (`starling:guest`), with
    // the right types: a type-level check, which emits nothing.
    const exportsCheck = join(work, "exports.d.ts");
    const entryModule = JSON.stringify(entry.replace(/\.(m?ts)$/, ""));
    writeFileSync(
        exportsCheck,
        "type Implements<App extends Guest, Guest> = App;\n" +
            `export type Checked = Implements<typeof import(${entryModule}), typeof import("starling:guest")>;\n`,
    );
    const emitted = join(work, "js");
    const tsconfig = {
        compilerOptions: {
            target: "esnext",
            module: "esnext",
            moduleResolution: "bundler",
            lib: ["esnext", "dom", "dom.iterable"],
            strict: true,
            erasableSyntaxOnly: true,
            verbatimModuleSyntax: true,
            noUnusedLocals: true,
            noUnusedParameters: true,
            noFallthroughCasesInSwitch: true,
            rootDir: dirname(entry),
            outDir: emitted,
            types: [],
        },
        files: [entry, declarations, exportsCheck],
    };
    writeFileSync(join(work, "tsconfig.json"), JSON.stringify(tsconfig, null, 2));
    const tsc = join(here, "node_modules/.bin/tsc");
    if (!existsSync(tsc)) fail("TypeScript is not installed: run `npm ci --prefix tools/js`");
    run(tsc, ["-p", join(work, "tsconfig.json")], `checking ${entry}`);

    // Componentize: run the top level and snapshot it.
    const main = join(emitted, basename(entry).replace(/\.(m?ts|m?js)$/, ".js"));
    mkdirSync(dirname(out), { recursive: true });
    run(starling, [...target, "--quiet", "componentize", main, "-p", emitted, "-o", out], `componentizing ${entry}`);
} finally {
    rmSync(work, { recursive: true, force: true });
}
