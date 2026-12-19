// A second TypeScript app (`squire:ts-demo/greet` in wit/ts-demo.wit), with
// a world of its own: only the console. It shares SpiderMonkey with every
// other TypeScript app: tools/mkimage splits the engine out of the
// component, so the device compiles it once, or loads it precompiled from
// the boot image, whatever the app.
//
// Its top level runs when the app is built, and what it leaves behind (the
// table below) is in the app's snapshot, not in the engine.

import { print } from "squire:console/console@0.1";

type Greeting = { language: string; text: string };

const greetings: Greeting[] = [
    { language: "English", text: "hello" },
    { language: "French", text: "bonjour" },
    { language: "Japanese", text: "こんにちは" },
];

export function run(args: string[]): void {
    const who = args.slice(1).join(" ") || "Squire";
    const said = greetings.map((g) => `${g.text}, ${who}`).join("; ");
    print(`${said} (${greetings.length} languages, from the snapshot)`);
}
