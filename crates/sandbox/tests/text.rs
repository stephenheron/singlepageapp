//! The native TextEncoder / TextDecoder / atob / btoa (runtime/text.js,
//! runtime/small.js, src/text.rs) and the byte paths that use them: fixed
//! cases, large inputs, and a generated corpus compared with a reference
//! implementation of the Encoding Standard (Bun's native TextEncoder /
//! TextDecoder, when `bun` is installed).
#![allow(clippy::unwrap_used)]

mod common;

use std::process::Command;
use std::sync::Arc;

use common::*;
use serde_json::{Value, json};

struct T {
    target: Target,
    env: Env,
}

async fn setup() -> Arc<T> {
    let target = Target::start().await;
    let hp = target.host_port();
    let env = Env::with(|c| c.unsafe_test_fetch_hosts = vec![hp]);
    Arc::new(T { target, env })
}

impl T {
    async fn run(&self, body: &str) -> Value {
        self.env.js(&self.target.origin, body).await
    }
}

const HEX: &str = "const hex = (b) => [...b].map((x) => x.toString(16).padStart(2, '0')).join('');";

#[tokio::test(flavor = "multi_thread")]
async fn round_trips_and_properties() {
    let t = setup().await;
    let v = t
        .run(&format!(
            r#"{HEX}
    const s = "aé世\u{{1f44b}}\u0000\u007f\u0080߿ࠀ￿\u{{10000}}\u{{10ffff}}";
    const e = new TextEncoder(), d = new TextDecoder();
    const bytes = e.encode(s);
    return {{
      hex: hex(bytes), back: d.decode(bytes) === s, isU8: bytes instanceof Uint8Array,
      empty: [e.encode().length, e.encode("").length, d.decode(), d.decode(new Uint8Array(0))],
      coerced: [hex(e.encode(12)), hex(e.encode(null)), hex(e.encode(undefined))],
      views: [d.decode(new DataView(bytes.buffer, 1, 2)), d.decode(bytes.buffer.slice(0, 1)), d.decode(new Uint16Array([0x6968])),
              d.decode(new Uint8Array(new SharedArrayBuffer(2)).fill(0x41))],
      props: [e.encoding, d.encoding, d.fatal, d.ignoreBOM, new TextDecoder("utf-8", {{ fatal: 1, ignoreBOM: "y" }}).fatal,
              new TextDecoder("utf-8", {{ fatal: 1, ignoreBOM: "y" }}).ignoreBOM],
      labels: ["utf8", " UTF-8\n", "unicode-1-1-utf-8", "x-unicode20utf8"].map((l) => new TextDecoder(l).encoding),
      tags: [Object.prototype.toString.call(e), Object.prototype.toString.call(d), TextEncoder.name, TextDecoder.name],
      own: [Object.keys(e).length, Object.keys(d).length, JSON.stringify(d)],
      natives: ["__host_utf8_encode", "__host_utf8_encode_into", "__host_utf8_decode", "__host_atob", "__host_btoa"].map((k) => typeof globalThis[k]),
    }};"#
        ))
        .await;
    assert_eq!(
        v,
        json!({
            "hex": "61c3a9e4b896f09f918b007fc280dfbfe0a080efbfbff0908080f48fbfbf",
            "back": true,
            "isU8": true,
            "empty": [0, 0, "", ""],
            "coerced": ["3132", "6e756c6c", ""],
            "views": ["\u{e9}", "a", "hi", "AA"],
            "props": ["utf-8", "utf-8", false, false, true, true],
            "labels": ["utf-8", "utf-8", "utf-8", "utf-8"],
            "tags": ["[object TextEncoder]", "[object TextDecoder]", "TextEncoder", "TextDecoder"],
            "own": [0, 0, "{}"],
            "natives": vec!["undefined"; 5],
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn errors() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const err = (f) => { try { f(); return "no error"; } catch (e) { return e.constructor.name + ": " + e.message; } };
    const d = new TextDecoder();
    return [
      err(() => new TextDecoder("latin1")),
      err(() => new TextDecoder("utf-8", 5)),
      err(() => d.decode("abc")),
      err(() => d.decode(null)),
      err(() => d.decode(new Uint8Array(1), 5)),
      err(() => new TextDecoder("utf-8", { fatal: true }).decode(new Uint8Array([0x61, 0x80]))),
      err(() => new TextEncoder().encodeInto("a", [])),
      err(() => TextDecoder()),
    ];"#,
        )
        .await;
    assert_eq!(
        v,
        json!([
            "RangeError: Encoding not supported. Only utf-8 is supported",
            "TypeError: Could not convert argument to dictionary",
            "TypeError: TextDecoder.decode expects an ArrayBuffer or an ArrayBuffer view",
            "TypeError: TextDecoder.decode expects an ArrayBuffer or an ArrayBuffer view",
            "TypeError: Could not convert argument to dictionary",
            "TypeError: Decoder error",
            "TypeError: TextEncoder.encodeInto: destination must be a Uint8Array",
            "TypeError: class constructors must be invoked with 'new'",
        ])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_sequences_lone_surrogates_and_bom() {
    let t = setup().await;
    let v = t
        .run(&format!(
            r#"{HEX}
    const lossy = (b) => new TextDecoder().decode(new Uint8Array(b));
    const fatal = (b) => {{ try {{ return new TextDecoder("utf-8", {{ fatal: true }}).decode(new Uint8Array(b)); }} catch (e) {{ return e.constructor.name; }} }};
    const bad = [[0xff], [0x80], [0xc0, 0xaf], [0xe2, 0x82], [0xe2, 0x82, 0x41], [0xed, 0xa0, 0x80], [0xf4, 0x90, 0x80, 0x80], [0xf0, 0x9f, 0x91], [0x61, 0xf5, 0x62]];
    const e = new TextEncoder();
    const bom = [0xef, 0xbb, 0xbf];
    const keep = new TextDecoder("utf-8", {{ ignoreBOM: true }});
    const s = new TextDecoder();
    const streamed = [s.decode(new Uint8Array([0xef]), {{ stream: true }}), s.decode(new Uint8Array([0xbb, 0xbf, 0x68]), {{ stream: true }}),
                      s.decode(new Uint8Array([...bom, 0x69]), {{ stream: true }}), s.decode()];
    return {{
      lossy: bad.map(lossy), fatal: bad.map(fatal),
      surrogates: ["\ud800", "a\udc00b", "􏿿", "\ud83d", "\ude4b\ud83d"].map((x) => hex(e.encode(x))),
      bom: [lossy([...bom, 0x68]), lossy([...bom, ...bom]), keep.decode(new Uint8Array([...bom, 0x68])).length, lossy(bom), fatal(bom),
            // every non-streaming call is a new stream, so the BOM is dropped again
            [s.decode(new Uint8Array([...bom, 0x61])), s.decode(new Uint8Array([...bom, 0x62]))].join("")],
      streamed,
    }};"#
        ))
        .await;
    let r = "\u{fffd}";
    assert_eq!(
        v,
        json!({
            "lossy": [r, r, format!("{r}{r}"), r, format!("{r}A"), format!("{r}{r}{r}"), format!("{r}{r}{r}{r}"), r, format!("a{r}b")],
            "fatal": vec!["TypeError"; 9],
            "surrogates": ["efbfbd", "61efbfbd62", "f48fbfbf", "efbfbd", "efbfbdefbfbd"],
            "bom": ["h", "\u{feff}", 2, "", "", "ab"],
            "streamed": ["", "h", "\u{feff}i", ""],
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn streaming_splits_at_every_boundary() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const s = "﻿hé 👋 世界 \u{10ffff}!";
    const bytes = new TextEncoder().encode(s);
    const bad = [];
    for (let i = 0; i <= bytes.length; i++) {
      for (let j = i; j <= bytes.length; j++) {
        for (const opts of [{}, { fatal: true }, { ignoreBOM: true }]) {
          const d = new TextDecoder("utf-8", opts);
          const out = d.decode(bytes.subarray(0, i), { stream: true }) + d.decode(bytes.subarray(i, j), { stream: true }) + d.decode(bytes.subarray(j));
          const want = opts.ignoreBOM ? s : s.slice(1);
          if (out !== want) bad.push([i, j, opts, out]);
        }
      }
    }
    // One byte at a time, with a stray continuation byte and a truncated tail.
    const d = new TextDecoder();
    let out = "";
    for (const b of [0x61, 0xe4, 0xb8, 0x96, 0x80, 0xf0, 0x9f, 0x91]) out += d.decode(new Uint8Array([b]), { stream: true });
    out += d.decode();
    // The decoder is reusable after a flush, and after a fatal error.
    const f = new TextDecoder("utf-8", { fatal: true });
    let threw = false;
    try { f.decode(new Uint8Array([0xe4]), { stream: true }); f.decode(new Uint8Array([0x41])); } catch { threw = true; }
    return { bad, out, threw, after: [d.decode(new Uint8Array([0x62])), f.decode(new Uint8Array([0x63]))] };"#,
        )
        .await;
    assert_eq!(
        v,
        json!({ "bad": [], "out": "a\u{4e16}\u{fffd}\u{fffd}", "threw": true, "after": ["b", "c"] })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn encode_into_partial_writes() {
    let t = setup().await;
    let v = t
        .run(&format!(
            r#"{HEX}
    const e = new TextEncoder();
    const s = "aé世\u{{1f44b}}z";
    const out = [];
    for (let n = 0; n <= 12; n++) {{
      const d = new Uint8Array(n).fill(0xaa);
      const r = e.encodeInto(s, d);
      out.push([n, r.read, r.written, hex(d)]);
    }}
    const big = new Uint8Array(4).fill(0xaa);
    const sub = big.subarray(1, 3);
    const r = e.encodeInto("\ud800xyz", sub);
    return {{ out, lone: [r.read, r.written, hex(big)] }};"#
        ))
        .await;
    let rows: Vec<Value> = [
        (0, 0, 0, ""),
        (1, 1, 1, "61"),
        (2, 1, 1, "61aa"),
        (3, 2, 3, "61c3a9"),
        (4, 2, 3, "61c3a9aa"),
        (5, 2, 3, "61c3a9aaaa"),
        (6, 3, 6, "61c3a9e4b896"),
        (7, 3, 6, "61c3a9e4b896aa"),
        (8, 3, 6, "61c3a9e4b896aaaa"),
        (9, 3, 6, "61c3a9e4b896aaaaaa"),
        (10, 5, 10, "61c3a9e4b896f09f918b"),
        (11, 6, 11, "61c3a9e4b896f09f918b7a"),
        (12, 6, 11, "61c3a9e4b896f09f918b7aaa"),
    ]
    .into_iter()
    .map(|(n, r, w, h)| json!([n, r, w, h]))
    .collect();
    assert_eq!(v["out"], json!(rows));
    // A lone surrogate is read as one unit and written as U+FFFD (3 bytes).
    assert_eq!(v["lone"], json!([0, 0, "aaaaaaaa"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn atob_btoa_follow_the_forgiving_base64_rules() {
    let t = setup().await;
    let v = t
        .run(
            r#"
    const err = (f) => { try { return f(); } catch (e) { return [e.name, e.message, e instanceof Error, e.constructor === DOMException, e.code]; } };
    return [
      btoa(""), btoa("hi!ÿ"), btoa(12), btoa(String.fromCharCode(...Array.from({ length: 256 }, (_, i) => i))).length,
      atob(" aG\tkh\n/w = ="), atob("YQ"), atob("YR"), atob("abc="), atob(null).length,
      err(() => btoa("Ā")), err(() => btoa("\ud800")), err(() => atob("a")), err(() => atob("ab=")), err(() => atob("aGk-")), err(() => atob("éAAA")),
      [...atob(btoa(String.fromCharCode(0, 127, 128, 255)))].map((c) => c.charCodeAt(0)),
    ];"#,
        )
        .await;
    let latin1 = json!([
        "InvalidCharacterError",
        "The string to be encoded contains characters outside of the Latin1 range.",
        true,
        true,
        5
    ]);
    let bad = json!([
        "InvalidCharacterError",
        "Invalid character: the string to be decoded is not correctly encoded.",
        true,
        true,
        5
    ]);
    assert_eq!(
        v,
        json!([
            "",
            "aGkh/w==",
            "MTI=",
            344,
            "hi!\u{ff}",
            "a",
            "a",
            "i\u{b7}",
            3,
            latin1,
            latin1,
            bad,
            bad,
            bad,
            bad,
            [0, 127, 128, 255]
        ])
    );
}

/// 5 MB inputs (the fetch cap), one handler each: the 64 MB heap holds a few
/// 5 MB values, not all of these at once.
#[tokio::test(flavor = "multi_thread")]
async fn large_payloads_round_trip() {
    let t = setup().await;
    let want = mixed_text(FIVE_MB);
    let mix = format!(
        "const MIX = {}.repeat(Math.floor({FIVE_MB} / {}));",
        Value::from(MIXED_UNIT),
        MIXED_UNIT.len()
    );
    let sum = "const sum = (b) => { let h = 0; for (let i = 0; i < b.length; i += 997) h = (h * 31 + b[i]) >>> 0; return h; };";

    let v = t
        .run(&format!(
            r#"{mix} {sum}
    const bytes = new TextEncoder().encode(MIX);
    const same = new TextDecoder("utf-8", {{ fatal: true }}).decode(bytes) === MIX;
    const ab = await (await fetch(origin + "/mixed-5mb")).arrayBuffer();
    return [bytes.length, same, ab.byteLength, sum(new Uint8Array(ab)) === sum(bytes)];"#
        ))
        .await;
    assert_eq!(v, json!([want.len(), true, want.len(), true]));

    let v = t
        .run(&format!(
            r#"{mix}
    const text = await (await fetch(origin + "/mixed-5mb")).text();
    const json = await new Response(JSON.stringify({{ s: MIX }})).json();
    return [text === MIX, json.s === MIX];"#
        ))
        .await;
    assert_eq!(v, json!([true, true]));

    let v = t
        .run(&format!(
            r#"{sum}
    const bin = new Uint8Array(await (await fetch(origin + "/binary-5mb")).arrayBuffer());
    const posted = await fetch(origin + "/echo", {{ method: "POST", body: bin }});
    const echoed = new Uint8Array(await posted.arrayBuffer());
    const b64 = btoa(String.fromCharCode(...bin.subarray(0, 60000)));
    return [bin.length, bin[0], bin[250], bin[251], bin[bin.length - 1], posted.headers.get("x-body-length"),
            echoed.length, sum(echoed) === sum(bin), b64 === bin.subarray(0, 60000).toBase64(), atob(b64).length];"#
        ))
        .await;
    let last = (FIVE_MB - 1) % 251;
    assert_eq!(
        v,
        json!([
            FIVE_MB,
            0,
            250,
            0,
            last,
            FIVE_MB.to_string(),
            FIVE_MB,
            true,
            true,
            60000
        ])
    );

    let v = t
        .run("return (await (await fetch(origin + '/binary-5mb')).text()).length;")
        .await;
    let bytes: Vec<u8> = (0..FIVE_MB).map(|i| (i % 251) as u8).collect();
    assert_eq!(
        v,
        json!(String::from_utf8_lossy(&bytes).encode_utf16().count())
    );
}

/// Seeded corpus: byte strings biased towards UTF-8 edge bytes, decoded whole
/// and in random streaming chunks with each option set; strings with lone
/// surrogates, encoded and encodeInto'd into random sizes. Runs unchanged in
/// the sandbox and in Bun.
const CORPUS: &str = r#"
function corpus() {
  let x = 0x2545f491;
  const rnd = (n) => { x ^= x << 13; x >>>= 0; x ^= x >>> 17; x ^= x << 5; x >>>= 0; return x % n; };
  const hex = (b) => Array.from(b, (v) => v.toString(16).padStart(2, "0")).join("");
  const EDGE = [0x00, 0x41, 0x7f, 0x80, 0x8f, 0x90, 0x9f, 0xa0, 0xbb, 0xbf, 0xc0, 0xc1, 0xc2, 0xdf, 0xe0, 0xe1, 0xed, 0xee, 0xef, 0xf0, 0xf1, 0xf4, 0xf5, 0xff];
  const UNITS = [0x41, 0x7f, 0x80, 0xe9, 0x7ff, 0x800, 0x4e16, 0xfeff, 0xfffd, 0xffff, 0xd800, 0xdbff, 0xdc00, 0xdfff, 0xd83d, 0xdc4b];
  const enc = new TextEncoder();
  const out = [];
  const tryDecode = (d, chunks) => {
    let s = "";
    try { for (let i = 0; i < chunks.length; i++) s += d.decode(chunks[i], { stream: i < chunks.length - 1 }); return s; }
    catch (e) { return [s, e.constructor.name]; }
  };
  for (let n = 0; n < 1500; n++) {
    let bytes;
    if (rnd(3) === 0) {
      let s = "";
      for (let i = rnd(12); i > 0; i--) s += String.fromCharCode(UNITS[rnd(UNITS.length)]);
      bytes = enc.encode(s);
      if (rnd(2)) { const b = Uint8Array.from(bytes); if (b.length) b[rnd(b.length)] = EDGE[rnd(EDGE.length)]; bytes = b; }
    } else {
      bytes = new Uint8Array(rnd(16));
      for (let i = 0; i < bytes.length; i++) bytes[i] = rnd(4) ? EDGE[rnd(EDGE.length)] : rnd(256);
    }
    if (rnd(6) === 0) bytes = Uint8Array.from([0xef, 0xbb, 0xbf, ...bytes]);
    const cuts = [];
    for (let i = rnd(4); i > 0; i--) cuts.push(rnd(bytes.length + 1));
    cuts.sort((a, b) => a - b);
    const chunks = [];
    let at = 0;
    for (const c of cuts) { chunks.push(bytes.subarray(at, c)); at = c; }
    chunks.push(bytes.subarray(at));
    const row = { b: hex(bytes) };
    for (const [k, o] of [["d", {}], ["f", { fatal: true }], ["i", { ignoreBOM: true }]]) {
      row[k] = tryDecode(new TextDecoder("utf-8", o), [bytes]);
      row[k + "s"] = tryDecode(new TextDecoder("utf-8", o), chunks);
    }
    out.push(row);
  }
  for (let n = 0; n < 800; n++) {
    let s = "";
    for (let i = rnd(10); i > 0; i--) s += rnd(3) ? String.fromCharCode(UNITS[rnd(UNITS.length)]) : String.fromCodePoint(rnd(0x110000));
    const e = enc.encode(s);
    const dest = new Uint8Array(rnd(e.length + 3));
    const r = enc.encodeInto(s, dest);
    // (as code units: JSON can't carry lone surrogates to serde_json)
    out.push({ s: Array.from(s, (c) => c.codePointAt(0).toString(16)).join(","), e: hex(e), into: [r.read, r.written, hex(dest)] });
  }
  return out;
}
"#;

#[tokio::test(flavor = "multi_thread")]
async fn generated_corpus_matches_bun() {
    let t = setup().await;
    let ours = t.run(&format!("{CORPUS} return corpus();")).await;
    assert!(ours.as_array().unwrap().len() == 2300);

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("corpus.js");
    std::fs::write(
        &script,
        format!("{CORPUS} console.log(JSON.stringify(corpus()));"),
    )
    .unwrap();
    let Ok(out) = Command::new("bun").arg(&script).output() else {
        eprintln!("skipped the Bun comparison: bun is not on PATH");
        return;
    };
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let bun: Value = serde_json::from_slice(&out.stdout).unwrap();
    let (ours, bun) = (ours.as_array().unwrap(), bun.as_array().unwrap());
    assert_eq!(ours.len(), bun.len());
    for (a, b) in ours.iter().zip(bun) {
        assert_eq!(a, b, "sandbox (left) differs from Bun (right)");
    }
}
