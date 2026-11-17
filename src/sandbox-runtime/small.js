// Small APIs from small, widely used packages (core-js's versions cost 50-140 KB
// each in the bundle, all parsed again for every new sandbox context).
import structuredClone from "@ungap/structured-clone";
import { encode as btoa, decode as atob } from "base-64";

const g = globalThis;
if (typeof g.structuredClone === "undefined") g.structuredClone = (value) => structuredClone(value);
if (typeof g.btoa === "undefined") g.btoa = btoa;
if (typeof g.atob === "undefined") g.atob = atob;
// The whole of the `queue-microtask` package, minus the dependency.
if (typeof g.queueMicrotask === "undefined") g.queueMicrotask = (fn) => void Promise.resolve().then(fn);
