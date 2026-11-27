//! The WebAssembly JS API in the real sandbox (src/wasm/, src/engine/quickjs/wasm.rs,
//! runtime/wasm.lazy.js). Modules are written inline as WAT.
#![allow(clippy::unwrap_used)]

mod common;

use std::time::{Duration, Instant};

use common::*;
use serde_json::{Value, json};
use singlepage_sandbox::{RunOptions, RunResult};

/// `new Uint8Array([...])` of the module `wat`.
fn bytes(wat: &str) -> String {
    let wasm = wat::parse_str(wat).unwrap();
    let list: Vec<String> = wasm.iter().map(|b| b.to_string()).collect();
    format!("new Uint8Array([{}])", list.join(","))
}

async fn js(env: &Env, body: &str) -> Value {
    env.js("", body).await
}

const ADD: &str = r#"(module
  (func (export "add") (param i32 i32) (result i32) local.get 0 local.get 1 i32.add)
  (func (export "add64") (param i64 i64) (result i64) local.get 0 local.get 1 i64.add)
  (func (export "half") (param f64) (result f64) local.get 0 f64.const 0.5 f64.mul)
  (func (export "pair") (result i32 i64) i32.const 7 i64.const -1))"#;

#[tokio::test]
async fn calls_exported_functions_with_numbers_and_bigints() {
    let env = Env::new();
    let v = js(
        &env,
        &format!(
            "const {{ instance, module }} = await WebAssembly.instantiate({});
             const e = instance.exports;
             return [e.add(2, 40), e.add(0x7fffffff, 1), String(e.add64(9007199254740993n, 1n)),
                     e.half(3), String(e.pair()), e.add.length, module instanceof WebAssembly.Module,
                     Object.isFrozen(e), String(e.add64(-1n, 0n)), typeof WebAssembly,
                     Object.prototype.toString.call(WebAssembly)];",
            bytes(ADD)
        ),
    )
    .await;
    assert_eq!(
        v,
        json!([
            42,
            -2147483648,
            "9007199254740994",
            1.5,
            "7,-1",
            2,
            true,
            true,
            "-1",
            "object",
            "[object WebAssembly]"
        ])
    );
}

#[tokio::test]
async fn i64_from_a_number_is_a_type_error() {
    let env = Env::new();
    let v = js(
        &env,
        &format!(
            "const i = new WebAssembly.Instance(new WebAssembly.Module({}));
             try {{ i.exports.add64(1, 2); return 'no'; }} catch (e) {{ return e instanceof TypeError; }}",
            bytes(ADD)
        ),
    )
    .await;
    assert_eq!(v, json!(true));
}

const IMPORTS: &str = r#"(module
  (import "js" "log" (func $log (param i32)))
  (import "js" "twice" (func $twice (param i32) (result i32)))
  (import "js" "boom" (func $boom))
  (import "js" "recur" (func $recur (param i64) (result i64)))
  (func (export "run") (param i32) (result i32)
    local.get 0 call $log
    local.get 0 call $twice)
  (func (export "double") (param i32) (result i32) local.get 0 i32.const 2 i32.mul)
  (func (export "fact") (param i64) (result i64)
    local.get 0 i64.eqz
    if (result i64) i64.const 1
    else local.get 0 local.get 0 i64.const 1 i64.sub call $recur i64.mul end)
  (func (export "explode") call $boom))"#;

#[tokio::test]
async fn imported_js_functions_reenter_and_their_exceptions_propagate() {
    let env = Env::new();
    let v = js(
        &env,
        &format!(
            "const seen = [];
             const err = new Error('from js');
             let e;
             const imports = {{ js: {{
               log: (x) => seen.push(x),
               twice: (x) => e.double(x),            // JS -> wasm -> JS -> wasm
               boom: () => {{ throw err; }},
               recur: (n) => e.fact(n),              // deep re-entrancy, i64 both ways
             }} }};
             ({{ instance: {{ exports: e }} }} = await WebAssembly.instantiate({}, imports));
             let same = false;
             try {{ e.explode(); }} catch (x) {{ same = x === err; }}
             // the instance still works after a throwing import
             return [e.run(21), seen, String(e.fact(10n)), same, e.run(1)];",
            bytes(IMPORTS)
        ),
    )
    .await;
    assert_eq!(v, json!([42, [21, 1], "3628800", true, 2]));
}

const MEMORY: &str = r#"(module
  (memory (export "mem") 1 10)
  (func (export "load") (param i32) (result i32) local.get 0 i32.load8_u)
  (func (export "store") (param i32 i32) local.get 0 local.get 1 i32.store8)
  (func (export "grow") (param i32) (result i32) local.get 0 memory.grow)
  (func (export "size") (result i32) memory.size))"#;

#[tokio::test]
async fn memory_buffer_aliases_wasm_memory_in_both_directions() {
    let env = Env::new();
    let v = js(
        &env,
        &format!(
            "const e = new WebAssembly.Instance(new WebAssembly.Module({})).exports;
             const u8 = new Uint8Array(e.mem.buffer);
             u8[10] = 99;                     // JS -> wasm
             e.store(20, 77);                 // wasm -> JS
             return [e.load(10), u8[20], e.mem.buffer === e.mem.buffer, e.mem.buffer.byteLength,
                     e.mem instanceof WebAssembly.Memory];",
            bytes(MEMORY)
        ),
    )
    .await;
    assert_eq!(v, json!([99, 77, true, 65536, true]));
}

#[tokio::test]
async fn grow_detaches_the_old_buffer_and_the_new_one_keeps_the_data() {
    let env = Env::new();
    let v = js(
        &env,
        &format!(
            "const e = new WebAssembly.Instance(new WebAssembly.Module({})).exports;
             const old = e.mem.buffer;
             const view = new Uint8Array(old);
             view[5] = 42;
             const before = e.mem.grow(1);           // from JS
             const a = [before, old.byteLength, view.length, e.mem.buffer.byteLength, new Uint8Array(e.mem.buffer)[5]];
             const old2 = e.mem.buffer;
             const r = e.grow(2);                    // from inside wasm
             const b = [r, old2.byteLength, e.mem.buffer.byteLength, new Uint8Array(e.mem.buffer)[5], e.size()];
             const old3 = e.mem.buffer;
             e.mem.grow(0);                          // grow(0) refreshes too
             const c = [old3.byteLength, e.mem.buffer.byteLength];
             let threw = false;
             try {{ e.mem.grow(100); }} catch (x) {{ threw = x instanceof RangeError; }}
             return [a, b, c, threw, e.grow(100)];",
            bytes(MEMORY)
        ),
    )
    .await;
    assert_eq!(
        v,
        json!([
            [1, 0, 0, 131072, 42],
            [2, 0, 262144, 42, 4],
            [0, 262144],
            true,
            -1
        ])
    );
}

#[tokio::test]
async fn a_memory_buffer_cannot_be_transferred() {
    let env = Env::new();
    let v = js(
        &env,
        "const m = new WebAssembly.Memory({ initial: 1 });
         const out = [];
         for (const f of ['transfer', 'transferToFixedLength']) {
           try { m.buffer[f](); out.push('no'); } catch (e) { out.push(e instanceof TypeError); }
         }
         try { structuredClone(m.buffer, { transfer: [m.buffer] }); out.push('no'); } catch (e) { out.push(e instanceof TypeError); }
         // ordinary buffers still transfer
         const b = new ArrayBuffer(4);
         out.push(b.transfer().byteLength, b.detached, m.buffer.byteLength);
         return out;",
    )
    .await;
    assert_eq!(v, json!([true, true, true, 4, true, 65536]));
}

#[tokio::test]
async fn traps_are_runtime_errors() {
    let env = Env::new();
    let v = js(
        &env,
        &format!(
            "const e = new WebAssembly.Instance(new WebAssembly.Module({})).exports;
             const out = [];
             for (const f of [e.unreachable, () => e.div(1, 0), () => e.load(1e6)]) {{
               try {{ f(); out.push('no'); }} catch (x) {{ out.push([x instanceof WebAssembly.RuntimeError, x.name, x.message]); }}
             }}
             return out;",
            bytes(
                r#"(module (memory 1)
                (func (export "unreachable") unreachable)
                (func (export "div") (param i32 i32) (result i32) local.get 0 local.get 1 i32.div_s)
                (func (export "load") (param i32) (result i32) local.get 0 i32.load))"#
            )
        ),
    )
    .await;
    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 3);
    for t in arr {
        assert_eq!(t[0], json!(true), "{v}");
        assert_eq!(t[1], json!("RuntimeError"));
    }
    assert!(arr[0][2].as_str().unwrap().contains("unreachable"), "{v}");
    assert!(arr[1][2].as_str().unwrap().contains("divi"), "{v}");
    assert!(arr[2][2].as_str().unwrap().contains("out of bounds"), "{v}");
}

#[tokio::test]
async fn invalid_bytes_are_compile_errors() {
    let env = Env::new();
    let v = js(
        &env,
        "const bad = new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0, 99]);
         let sync;
         try { new WebAssembly.Module(bad); } catch (e) { sync = [e instanceof WebAssembly.CompileError, e.name]; }
         let rejected;
         await WebAssembly.compile(bad).catch((e) => { rejected = e instanceof WebAssembly.CompileError; });
         let instRejected;
         await WebAssembly.instantiate(new Uint8Array([1, 2, 3])).catch((e) => { instRejected = e instanceof WebAssembly.CompileError; });
         let type;
         try { WebAssembly.validate('nope'); } catch (e) { type = e instanceof TypeError; }
         return [sync, rejected, instRejected, WebAssembly.validate(bad), WebAssembly.validate(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0])), type];",
    )
    .await;
    assert_eq!(
        v,
        json!([[true, "CompileError"], true, true, false, true, true])
    );
}

#[tokio::test]
async fn missing_imports_are_link_errors() {
    let env = Env::new();
    let v = js(
        &env,
        &format!(
            "const m = new WebAssembly.Module({});
             const out = [];
             for (const imports of [{{ js: {{}} }}, {{ js: {{ f: 1 }} }}, {{ js: {{ f() {{}}, m: {{}} }} }}, {{ js: {{ f() {{}}, m: new WebAssembly.Memory({{ initial: 0 }}) }} }}]) {{
               try {{ new WebAssembly.Instance(m, imports); out.push('ok'); }} catch (e) {{ out.push(e.name); }}
             }}
             try {{ new WebAssembly.Instance(m, {{}}); }} catch (e) {{ out.push(e.name); }}
             try {{ new WebAssembly.Instance(m); }} catch (e) {{ out.push(e.name); }}
             return [out, WebAssembly.Module.imports(m), WebAssembly.Module.exports(m)];",
            bytes(
                r#"(module (import "js" "f" (func)) (import "js" "m" (memory 1)) (memory (export "own") 1) (func (export "g")))"#
            )
        ),
    )
    .await;
    assert_eq!(
        v,
        json!([
            ["LinkError", "LinkError", "LinkError", "LinkError", "TypeError", "TypeError"],
            [{"module": "js", "name": "f", "kind": "function"}, {"module": "js", "name": "m", "kind": "memory"}],
            [{"name": "own", "kind": "memory"}, {"name": "g", "kind": "function"}]
        ])
    );
}

#[tokio::test]
async fn imported_memory_tables_and_globals_link() {
    let env = Env::new();
    let v = js(
        &env,
        &format!(
            "const memory = new WebAssembly.Memory({{ initial: 1, maximum: 2 }});
             const table = new WebAssembly.Table({{ element: 'anyfunc', initial: 2 }});
             const g = new WebAssembly.Global({{ value: 'i32', mutable: true }}, 5);
             const big = new WebAssembly.Global({{ value: 'i64' }}, 1n << 40n);
             new Uint8Array(memory.buffer)[0] = 9;
             const e = new WebAssembly.Instance(new WebAssembly.Module({}),
               {{ env: {{ memory, table, g, big, k: 3 }} }}).exports;
             const out = [e.read(), e.bump(), g.value, String(big.value), table.length, e.k];
             table.set(1, e.read);
             out.push(e.callAt(1), table.get(1) === e.read, table.get(0));
             out.push(table.grow(1), table.length);
             g.value = 100;
             out.push(e.bump(), +g);
             try {{ big.value = 1n; }} catch (x) {{ out.push(x instanceof TypeError); }}
             try {{ table.set(0, () => 1); }} catch (x) {{ out.push(x instanceof TypeError); }}
             try {{ table.get(99); }} catch (x) {{ out.push(x instanceof RangeError); }}
             return out;",
            bytes(
                r#"(module
                  (import "env" "memory" (memory 1 2))
                  (import "env" "table" (table 2 funcref))
                  (import "env" "g" (global $g (mut i32)))
                  (import "env" "big" (global i64))
                  (import "env" "k" (global $k i32))
                  (type $t (func (result i32)))
                  (func (export "read") (result i32) i32.const 0 i32.load8_u)
                  (func (export "bump") (result i32) global.get $g global.get $k i32.add global.set $g global.get $g)
                  (func (export "callAt") (param i32) (result i32) local.get 0 call_indirect (type $t))
                  (global (export "k") i32 (global.get $k)))"#
            )
        ),
    )
    .await;
    assert_eq!(
        v,
        json!([
            9,
            8,
            8,
            "1099511627776",
            2,
            {},
            9,
            true,
            null,
            2,
            3,
            103,
            103,
            true,
            true,
            true
        ])
    );
}

/// Each instance has its own store, so a function of one instance put in
/// another's table is wrapped; emscripten's `addFunction` does this with a
/// helper module that re-exports a JS function.
#[tokio::test]
async fn functions_cross_between_instances() {
    let env = Env::new();
    let v = js(
        &env,
        &format!(
            "const js = (x) => x * 2;
             const f = new WebAssembly.Instance(new WebAssembly.Module({}), {{ e: {{ f: js }} }}).exports.f;
             const main = new WebAssembly.Instance(new WebAssembly.Module({})).exports;
             main.table.set(0, f);
             main.table.set(1, main.seven);
             return [f === js, f(21), f('4'), main.callAt(0, 5), main.callAt(1, 0), main.table.get(0) === f,
                     main.table.get(1) === main.seven];",
            bytes(r#"(module (import "e" "f" (func $f (param i32) (result i32))) (export "f" (func $f)))"#),
            bytes(
                r#"(module
                  (type $t (func (param i32) (result i32)))
                  (table (export "table") 2 funcref)
                  (func (export "seven") (param i32) (result i32) i32.const 7)
                  (func (export "callAt") (param i32 i32) (result i32)
                    local.get 1 local.get 0 call_indirect (type $t)))"#
            )
        ),
    )
    .await;
    assert_eq!(v, json!([false, 42, 8, 10, 7, true, true]));
}

#[tokio::test]
async fn externrefs_round_trip() {
    let env = Env::new();
    let v = js(
        &env,
        &format!(
            "const e = new WebAssembly.Instance(new WebAssembly.Module({})).exports;
             const o = {{ x: 1 }};
             const t = new WebAssembly.Table({{ element: 'externref', initial: 1 }}, 'init');
             return [e.id(o) === o, e.id(null), e.id(undefined), e.id(7), t.get(0)];",
            bytes(
                r#"(module (func (export "id") (param externref) (result externref) local.get 0))"#
            )
        ),
    )
    .await;
    assert_eq!(v, json!([true, null, null, 7, "init"]));
}

#[tokio::test]
async fn the_start_function_runs_at_instantiation_and_may_call_imports() {
    let env = Env::new();
    let v = js(
        &env,
        &format!(
            "const seen = [];
             const m = new WebAssembly.Module({});
             new WebAssembly.Instance(m, {{ js: {{ f: (x) => seen.push(x) }} }});
             let err;
             try {{ new WebAssembly.Instance(m, {{ js: {{ f: () => {{ throw new Error('in start'); }} }} }}); }} catch (e) {{ err = e.message; }}
             return [seen, err, WebAssembly.Module.exports(m)];",
            bytes(r#"(module (import "js" "f" (func $f (param i32))) (func $s i32.const 3 call $f) (start $s))"#)
        ),
    )
    .await;
    assert_eq!(v, json!([[3], "in start", []]));
}

#[tokio::test]
async fn custom_sections_are_reported() {
    let env = Env::new();
    let mut wasm = wat::parse_str("(module)").unwrap();
    wasm.extend_from_slice(&[0, 6, 4, b'n', b'o', b't', b'e', 42]);
    let list: Vec<String> = wasm.iter().map(|b| b.to_string()).collect();
    let v = js(
        &env,
        &format!(
            "const m = new WebAssembly.Module(new Uint8Array([{}]));
             const s = WebAssembly.Module.customSections(m, 'note');
             return [s.length, s[0] instanceof ArrayBuffer, [...new Uint8Array(s[0])], WebAssembly.Module.customSections(m, 'x').length];",
            list.join(",")
        ),
    )
    .await;
    assert_eq!(v, json!([1, true, [42], 0]));
}

#[tokio::test]
async fn host_calls_are_not_visible_to_site_code() {
    let env = Env::new();
    let v = js(
        &env,
        "WebAssembly.Memory; return Object.getOwnPropertyNames(globalThis).filter((n) => n.startsWith('__host_wasm'));",
    )
    .await;
    assert_eq!(v, json!([]));
}

// --- the deadline -----------------------------------------------------------------

const SPIN: &str = r#"(module
  (func (export "spin") (loop br 0))
  (func (export "work") (param i32) (result i32)
    (local i32)
    (block (loop
      local.get 0 i32.eqz br_if 1
      local.get 0 i32.const 1 i32.sub local.set 0
      local.get 1 i32.const 1 i32.add local.set 1
      br 0))
    local.get 1)
  (func $s (loop br 0))
  (export "start" (func $s)))"#;

#[tokio::test]
async fn an_infinite_wasm_loop_times_out_at_the_deadline_and_retires_the_context() {
    let env = Env::new();
    // The catch must not catch it: the timeout is the engine's uncatchable interrupt.
    env.write(
        "server/spin.js",
        &format!(
            "const e = new WebAssembly.Instance(new WebAssembly.Module({})).exports;
             export default (req) => {{
               if (req.ok) return e.work(1000);
               try {{ e.spin(); }} catch (x) {{ return 'caught ' + x; }}
               return 'returned';
             }};",
            bytes(SPIN)
        ),
    );
    assert_eq!(
        env.ok("server/spin.js", json!({"ok": true})).await,
        json!(1000)
    );
    assert_eq!(
        env.sb.pool_snapshot(SITE, "server/spin.js").unwrap().live,
        1
    );
    for deadline in [200u64, 600] {
        let t0 = Instant::now();
        let r = env.run("server/spin.js", json!({}), deadline).await;
        let took = t0.elapsed();
        assert_eq!(r, RunResult::Timeout("interrupted".into()));
        assert!(took >= Duration::from_millis(deadline), "{took:?}");
        assert!(
            took < Duration::from_millis(deadline + 150),
            "overshot the deadline: {took:?}"
        );
        assert!(
            eventually(|| env.sb.pool_snapshot(SITE, "server/spin.js").unwrap().live == 0).await
        );
    }
    // and a fresh context works
    assert_eq!(
        env.ok("server/spin.js", json!({"ok": true})).await,
        json!(1000)
    );
}

#[tokio::test]
async fn a_wasm_loop_in_module_top_level_or_a_start_function_times_out() {
    let env = Env::new();
    env.write(
        "server/top.js",
        &format!(
            "new WebAssembly.Instance(new WebAssembly.Module({})).exports.spin();
             export default () => 1;",
            bytes(SPIN)
        ),
    );
    assert_eq!(
        env.run("server/top.js", json!({}), 300).await,
        RunResult::Timeout("interrupted".into())
    );
    env.write(
        "server/start.js",
        &format!(
            "export default () => {{ new WebAssembly.Instance(new WebAssembly.Module({})); }};",
            bytes(r#"(module (func $s (loop br 0)) (start $s))"#)
        ),
    );
    assert_eq!(
        env.run("server/start.js", json!({}), 300).await,
        RunResult::Timeout("interrupted".into())
    );
}

#[tokio::test]
async fn a_wasm_loop_inside_an_import_inside_wasm_times_out() {
    let env = Env::new();
    env.write(
        "server/nested.js",
        &format!(
            "let e;
             const spin = new WebAssembly.Instance(new WebAssembly.Module({})).exports.spin;
             e = new WebAssembly.Instance(new WebAssembly.Module({}), {{ js: {{ f: () => spin() }} }}).exports;
             export default () => e.run();",
            bytes(SPIN),
            bytes(r#"(module (import "js" "f" (func $f)) (func (export "run") call $f))"#)
        ),
    );
    assert_eq!(
        env.run("server/nested.js", json!({}), 300).await,
        RunResult::Timeout("interrupted".into())
    );
}

// --- the memory cap -------------------------------------------------------------------

#[tokio::test]
async fn exceeding_the_memory_cap_fails_cleanly() {
    let env = Env::with(|c| c.wasm_memory_limit = 4 * 1024 * 1024);
    let v = js(
        &env,
        &format!(
            "const out = [];
             try {{ new WebAssembly.Memory({{ initial: 100 }}); out.push('no'); }} catch (e) {{ out.push(e.name); }}
             const m = new WebAssembly.Memory({{ initial: 16 }});    // 1 MiB of 4
             try {{ m.grow(49); out.push('no'); }} catch (e) {{ out.push(e.name); }}
             out.push(m.grow(16), m.buffer.byteLength);            // 2 MiB
             const e = new WebAssembly.Instance(new WebAssembly.Module({})).exports;
             out.push(e.grow(1000), e.grow(16), e.grow(16));       // 1 MiB fits, then it doesn't
             try {{ new WebAssembly.Instance(new WebAssembly.Module({})); out.push('no'); }} catch (e) {{ out.push(e.name); }}
             try {{ new WebAssembly.Table({{ element: 'anyfunc', initial: 1000000 }}); out.push('no'); }} catch (e) {{ out.push(e.name); }}
             return out;",
            bytes(r#"(module (memory 1) (func (export "grow") (param i32) (result i32) local.get 0 memory.grow))"#),
            bytes(r#"(module (memory 64))"#)
        ),
    )
    .await;
    assert_eq!(
        v,
        json!([
            "RangeError",
            "RangeError",
            16,
            2097152,
            -1,
            1,
            -1,
            "RangeError",
            "RangeError"
        ])
    );
}

#[tokio::test]
async fn memory_freed_by_garbage_collection_counts_again() {
    // 8 MiB of budget and 2 MiB per instance: 50 instantiations only fit if
    // dropped instances are reclaimed.
    let env = Env::with(|c| c.wasm_memory_limit = 8 * 1024 * 1024);
    let v = js(
        &env,
        &format!(
            "const m = new WebAssembly.Module({});
             let sum = 0;
             for (let i = 0; i < 50; i++) {{
               const e = new WebAssembly.Instance(m).exports;
               new Uint8Array(e.mem.buffer)[0] = i;
               sum += e.load(0);
             }}
             return sum;",
            bytes(r#"(module (memory (export "mem") 32) (func (export "load") (param i32) (result i32) local.get 0 i32.load8_u))"#)
        ),
    )
    .await;
    assert_eq!(v, json!(1225));
}

/// A handler that makes a new instance on every call (as hash-wasm does)
/// leaves the old ones as garbage. Their memory must go back to the OS as
/// calls go by: resident memory stays near one call's worth, not the sum.
#[tokio::test]
async fn fresh_instances_on_every_call_do_not_pile_up_resident_memory() {
    // The largest budget, so neither half of the fix can hide the other: a
    // memory with no declared maximum reserves all 1 GiB (resident at once if
    // the reservation were zeroed by hand), and 60 calls' garbage fits under
    // the limit (so only collecting on pressure frees it). Each call grows
    // its memory to 16 MiB and writes all of it.
    let env = Env::with(|c| c.wasm_memory_limit = 1 << 30);
    env.write(
        "server/fresh.js",
        &format!(
            "const m = new WebAssembly.Module({});
             export default () => {{
               const e = new WebAssembly.Instance(m).exports;
               e.fill();
               return new Uint8Array(e.mem.buffer).length;
             }};",
            bytes(
                r#"(module (memory (export "mem") 1)
                     (func (export "fill")
                       (drop (memory.grow (i32.const 255)))
                       (memory.fill (i32.const 0) (i32.const 1) (i32.const 16777216))))"#
            )
        ),
    );
    let before = rss_mb();
    let mut peak: f64 = 0.0;
    for i in 0..60 {
        let r = env.run("server/fresh.js", json!({}), 10_000).await;
        assert!(matches!(r, RunResult::Ok(_)), "call {i}: {r:?}");
        peak = peak.max(rss_mb() - before);
    }
    // 60 calls write 960 MiB in all. Other tests share the process, so the
    // bound is loose: well above one context's budget, far below the sum.
    assert!(peak < 400.0, "resident memory grew by {peak:.0} MB");
}

// --- teardown ---------------------------------------------------------------------

#[tokio::test]
async fn tearing_down_with_live_buffers_does_not_crash() {
    let env = Env::new();
    env.write("server/placeholder.js", "export default () => 0;");
    let src = format!(
        "const m = new WebAssembly.Module({});
         export default (req) => {{
           const e = new WebAssembly.Instance(m).exports;
           globalThis.keep = [new Uint8Array(e.mem.buffer), new DataView(e.mem.buffer), e.mem.buffer];
           if (req.n % 2) e.mem.grow(1);
           globalThis.keep.push(new Uint8Array(e.mem.buffer));
           const standalone = new WebAssembly.Memory({{ initial: 1 }});
           globalThis.keep.push(new Uint8Array(standalone.buffer));
           new Uint8Array(e.mem.buffer).fill(req.n & 255);
           return e.size();
         }};",
        bytes(MEMORY)
    );
    for n in 0..300 {
        let (r, _) = env
            .sb
            .run_source(
                SITE,
                "server/t.js",
                &src,
                &json!({ "n": n }).to_string(),
                RunOptions::new(Duration::from_secs(5)),
            )
            .await;
        assert_eq!(
            r,
            RunResult::Ok(if n % 2 == 1 { "2" } else { "1" }.into()),
            "run {n}"
        );
    }
    // Contexts torn down while wasm is suspended in an import, and while
    // interrupted inside wasm.
    let suspended = format!(
        "export default async () => {{
           const mod = new WebAssembly.Module({});
           const e = new WebAssembly.Instance(mod, {{ js: {{ f: () => {{ globalThis.b = e2.mem.buffer; for (;;) {{}} }} }} }}).exports;
           const e2 = new WebAssembly.Instance(new WebAssembly.Module({})).exports;
           e.run();
         }};",
        bytes(r#"(module (import "js" "f" (func $f)) (func (export "run") call $f))"#),
        bytes(MEMORY)
    );
    for _ in 0..20 {
        let (r, _) = env
            .sb
            .run_source(
                SITE,
                "server/s.js",
                &suspended,
                "{}",
                RunOptions::new(Duration::from_millis(30)),
            )
            .await;
        assert_eq!(r, RunResult::Timeout("interrupted".into()));
    }
}

fn rss_mb() -> f64 {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<f64>()
        .unwrap_or(0.0)
        / 1024.0
}

/// Runs a bundled handler (`WASM_E2E_BUNDLE`, built with
/// `cargo run --manifest-path cli/Cargo.toml -p singlepage-bundler --example bundle -- <project> <entry> --code`)
/// four times (`WASM_E2E_RUNS`) in one pooled context and prints each result with the process's
/// resident memory after it, for measuring real toolchain output (README: the
/// resvg numbers). Ignored by default.
#[tokio::test]
#[ignore]
async fn e2e_bundle() {
    let path = std::env::var("WASM_E2E_BUNDLE").expect("WASM_E2E_BUNDLE");
    let deadline = std::env::var("WASM_E2E_DEADLINE_MS").map_or(30_000, |v| v.parse().unwrap());
    let env = Env::new();
    env.write("server/e2e.js", &std::fs::read_to_string(path).unwrap());
    println!("before: {:.1} MB resident", rss_mb());
    let runs: usize = std::env::var("WASM_E2E_RUNS").map_or(4, |v| v.parse().unwrap());
    for i in 0..runs {
        let t0 = Instant::now();
        let r = env.run("server/e2e.js", json!({}), deadline).await;
        let r = format!("{r:?}");
        println!(
            "run {i}: {} in {:?}, {:.1} MB resident",
            &r[..r.len().min(400)],
            t0.elapsed(),
            rss_mb()
        );
    }
}
