// The shims live in src/bundle-shims.ts as TS string constants; write them out
// as plain JS for the Rust binary to include_str!. (Production would move them
// to .js files that both bundlers read.)
import { NODE_CRYPTO_SHIM, NODE_GLOBALS_SHIM } from "../../../src/bundle-shims.ts";
await Bun.write(new URL("../shims/node-crypto.js", import.meta.url), NODE_CRYPTO_SHIM);
await Bun.write(new URL("../shims/node-globals.js", import.meta.url), NODE_GLOBALS_SHIM);
