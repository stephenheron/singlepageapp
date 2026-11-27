// Intl, with only Intl.Segmenter (QuickJS has no Intl). Compiled from
// intl.lazy.js the first time site code touches `Intl`, so contexts that
// never do don't pay for it. Segmenting is the host's (src/segment.rs):
//
//   __host_segment(text, granularity) -> [ends, wordLike | null]
//
// `ends` are the UTF-16 indices where each segment ends; `wordLike` has one
// boolean per segment for "word".
import INTL_SOURCE from "./intl.lazy.js"; // as text (see regen.rs)
import { defineGlobal } from "./webidl.js";

const g = globalThis;
const host = { segment: g.__host_segment };
// Internal to the runtime: site code never sees it.
delete g.__host_segment;

const indirectEval = eval;
let api;
const load = () => (api ??= indirectEval(INTL_SOURCE)(host));

// An accessor until first read; reading or assigning it makes it a plain global.
Object.defineProperty(g, "Intl", {
  get() {
    const value = load();
    defineGlobal("Intl", value);
    return value;
  },
  set(value) {
    defineGlobal("Intl", value);
  },
  configurable: true,
  enumerable: false,
});
