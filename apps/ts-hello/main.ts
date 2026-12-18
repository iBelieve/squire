// Hello, TypeScript: a console app written in TypeScript, run on
// SpiderMonkey (StarlingMonkey) on Squire (`squire:ts-demo/hello` in
// wit/ts-demo.wit).
//
// Its imports are typed from the WIT: tools/js/build.mjs checks this file
// against declarations generated from the world, strips the types, and
// componentizes it. It holds a counter, a resource of the pong service, with
// `using`, so the counter is dropped at the end of its block, and it awaits
// the timer's `wait-for`, an async function of the component model.

import { print } from "squire:console/console@0.1";
import { Counter } from "squire:ping/pong@0.1";
import { waitFor } from "squire:clock/timer@0.1";

const MILLISECOND = 1_000_000n;

export async function run(args: string[]): Promise<void> {
    const who = args.slice(1).join(" ") || "world";
    let escaped: Counter;
    {
        using counter = new Counter(40n);
        escaped = counter;
        const start = performance.now();
        await waitFor(50n * MILLISECOND);
        const waited = Math.round(performance.now() - start);
        print(`hello, ${who}, from TypeScript: waited ${waited} ms, and pong's counter is ${counter.add(2n)}`);
    }
    try {
        escaped.add(1n);
        throw new Error("the counter outlived its block");
    } catch (error) {
        if (!(error instanceof TypeError)) throw error;
        print("the counter was dropped at the end of its block (using)");
    }
}
