// AbortController and AbortSignal (the DOM Standard), on events.js.
import { Event, EventTarget, useAbortSignals } from "./events.js";
import { defineGlobal, idlClass, needArgs } from "./webidl.js";

const KEY = Symbol("AbortSignal");

let signalAbort; // (signal, reason)
// (signal, step) -> remove: run `step` once when the signal aborts, unless
// `remove()` was called first.
let addStep;

class AbortSignal extends EventTarget {
  #aborted = false;
  #reason = undefined;
  #steps = [];
  #dependents = []; // signals made by AbortSignal.any that follow this one
  #sources = null; // for such a signal, the signals it follows
  #onabort = null;
  #handlerInstalled = false;

  static {
    signalAbort = (signal, reason) => signal.#abort(reason);
    addStep = (signal, step) => {
      if (signal.#aborted) return () => {};
      signal.#steps.push(step);
      return () => {
        const i = signal.#steps.indexOf(step);
        if (i !== -1) signal.#steps.splice(i, 1);
      };
    };
    useAbortSignals({ is: (s) => s !== null && typeof s === "object" && #aborted in s, onAbort: (s, step) => addStep(s, step) });
  }

  constructor(key = undefined) {
    if (key !== KEY) throw new TypeError("Illegal constructor");
    super();
  }

  static abort(reason = undefined) {
    const s = new AbortSignal(KEY);
    s.#aborted = true;
    s.#reason = reason === undefined ? new DOMException("This operation was aborted", "AbortError") : reason;
    return s;
  }

  static timeout(milliseconds) {
    needArgs(arguments.length, 1, "AbortSignal.timeout");
    // [EnforceRange] unsigned long long
    const ms = Math.trunc(Number(milliseconds));
    if (!Number.isFinite(Number(milliseconds)) || ms < 0 || ms > Number.MAX_SAFE_INTEGER) {
      throw new TypeError("AbortSignal.timeout: milliseconds must be a non-negative integer");
    }
    const s = new AbortSignal(KEY);
    setTimeout(() => s.#abort(new DOMException("The operation timed out", "TimeoutError")), ms);
    return s;
  }

  static any(signals) {
    needArgs(arguments.length, 1, "AbortSignal.any");
    const sources = [...signals];
    for (const s of sources) if (!(s !== null && typeof s === "object" && #aborted in s)) throw new TypeError("AbortSignal.any: every item must be an AbortSignal");
    const out = new AbortSignal(KEY);
    const done = sources.find((s) => s.#aborted);
    if (done) {
      out.#aborted = true;
      out.#reason = done.#reason;
      return out;
    }
    // A signal made by any() is followed through its own sources, so
    // dependents are never more than one level deep.
    out.#sources = [...new Set(sources.flatMap((s) => s.#sources ?? [s]))];
    for (const s of out.#sources) s.#dependents.push(out);
    return out;
  }

  get aborted() {
    return this.#aborted;
  }

  get reason() {
    return this.#reason;
  }

  throwIfAborted() {
    if (this.#aborted) throw this.#reason;
  }

  get onabort() {
    return this.#onabort;
  }

  set onabort(handler) {
    this.#onabort = typeof handler === "function" || (typeof handler === "object" && handler !== null) ? handler : null;
    if (!this.#handlerInstalled) {
      this.#handlerInstalled = true;
      this.addEventListener("abort", (event) => {
        const h = this.#onabort;
        if (typeof h === "function") h.call(this, event);
      });
    }
  }

  // "signal abort": settle this signal and the ones following it, then run
  // each one's steps and fire its abort event.
  #abort(reason) {
    if (this.#aborted) return;
    this.#aborted = true;
    this.#reason = reason === undefined ? new DOMException("This operation was aborted", "AbortError") : reason;
    const dependents = this.#dependents.filter((d) => !d.#aborted);
    this.#dependents = [];
    for (const d of dependents) {
      d.#aborted = true;
      d.#reason = this.#reason;
    }
    this.#runSteps();
    for (const d of dependents) d.#runSteps();
  }

  #runSteps() {
    const steps = this.#steps;
    this.#steps = [];
    for (const step of steps) step();
    this.dispatchEvent(new Event("abort"));
  }
}
idlClass(AbortSignal, "AbortSignal");

class AbortController {
  #signal = new AbortSignal(KEY);

  get signal() {
    return this.#signal;
  }

  abort(reason = undefined) {
    signalAbort(this.#signal, reason);
  }
}
idlClass(AbortController, "AbortController");

defineGlobal("AbortSignal", AbortSignal);
defineGlobal("AbortController", AbortController);

export { AbortSignal, AbortController, addStep };
