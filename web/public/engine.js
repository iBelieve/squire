// The language component in a worker (repl-worker.js), behind the engine
// interface `Repl` wants (console.js). If the component fails, or the
// person stops a computation, the worker goes and a new one starts.

import { Failed } from "./console.js";

export class WorkerEngine {
  constructor() {
    this.nextId = 0;
    this.waiting = new Map();
    this.start();
  }

  start() {
    this.worker = new Worker(new URL("./repl-worker.js", import.meta.url), { type: "module" });
    this.ready = new Promise((resolve, reject) => {
      // A restart before it loads rejects it, so a send() waiting on it
      // does not wait for good.
      this.rejectReady = reject;
      const onMessage = (event) => {
        if (event.data.ready) {
          this.worker.removeEventListener("message", onMessage);
          resolve();
        }
      };
      this.worker.addEventListener("message", onMessage);
      this.worker.addEventListener("error", (event) => {
        reject(new Failed(event.message || "the language component did not load"));
      }, { once: true });
    });
    // Keep an unhandled rejection quiet: evaluate() reports it.
    this.ready.catch(() => {});
    this.worker.addEventListener("message", (event) => {
      const { id, outcome, compiled, failed } = event.data;
      const waiter = this.waiting.get(id);
      if (waiter === undefined) {
        return;
      }
      this.waiting.delete(id);
      if (failed !== undefined) {
        this.restart();
        waiter.reject(new Failed(failed));
      } else {
        waiter.resolve(compiled ?? outcome);
      }
    });
  }

  /** Throw the worker and its session away, and start a new one. */
  restart(reason = "stopped") {
    this.worker.terminate();
    this.rejectReady(new Failed(reason));
    for (const waiter of this.waiting.values()) {
      waiter.reject(new Failed(reason));
    }
    this.waiting.clear();
    this.start();
  }

  async evaluate(source) {
    return this.send({ source });
  }

  /**
   * Compile a program: `{ bytes, wat }`, or `{ error }` if it does not
   * compile. Rejects with `Failed` like `evaluate`.
   */
  async compile(source) {
    return this.send({ compile: source });
  }

  async send(message) {
    const worker = this.worker;
    try {
      await this.ready;
    } catch (e) {
      // Unless it was restarted already (stopped while loading), the
      // worker did not load: start another for the next input.
      if (this.worker === worker) {
        this.restart();
      }
      throw e;
    }
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      this.waiting.set(id, { resolve, reject });
      this.worker.postMessage({ id, ...message });
    });
  }

  get busy() {
    return this.waiting.size > 0;
  }
}
