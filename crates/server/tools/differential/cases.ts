// Generates the request list for raw.ts (differential Bun vs Rust). Usage: bun cases.ts <out.json>
const D = "demo.localhost";
const cases: any[] = [];
const add = (c: any) => cases.push(c);

// Top-level routes
add({ name: "up", path: "/up" });
add({ name: "up POST", method: "POST", path: "/up", body: "x" });
add({ name: "up HEAD", method: "HEAD", path: "/up" });
add({ name: "up any host", path: "/up", host: "nope.example" });
add({ name: "up query", path: "/up?x=1" });
add({ name: "up/ slash", path: "/up/" });
add({ name: "UP case", path: "/UP" });
add({ name: "api stub", path: "/api/sites" });
add({ name: "api root", path: "/api/" });
add({ name: "api noslash", path: "/api", host: D });
add({ name: "allow none", path: "/internal/allow_domain" });
add({ name: "allow empty", path: "/internal/allow_domain?domain=" });
add({ name: "allow apex", path: "/internal/allow_domain?domain=localhost" });
add({ name: "allow apex port", path: "/internal/allow_domain?domain=localhost:3000" });
add({ name: "allow apex upper", path: "/internal/allow_domain?domain=LOCALHOST" });
add({ name: "allow apex dot", path: "/internal/allow_domain?domain=localhost." });
add({ name: "allow demo", path: "/internal/allow_domain?domain=demo.localhost" });
add({ name: "allow demo upper", path: "/internal/allow_domain?domain=DEMO.Localhost" });
add({ name: "allow demo dot", path: "/internal/allow_domain?domain=demo.localhost." });
add({ name: "allow missing", path: "/internal/allow_domain?domain=missing.localhost" });
add({ name: "allow plainfile", path: "/internal/allow_domain?domain=plainfile.localhost" });
add({ name: "allow a.b", path: "/internal/allow_domain?domain=a.b.localhost" });
add({ name: "allow dot label", path: "/internal/allow_domain?domain=..localhost" });
add({ name: "allow dotdot", path: "/internal/allow_domain?domain=x..y.localhost" });
add({ name: "allow encoded", path: "/internal/allow_domain?domain=demo%2Elocalhost" });
add({ name: "allow plus", path: "/internal/allow_domain?domain=de+mo.localhost" });
add({ name: "allow twice", path: "/internal/allow_domain?domain=nope.localhost&domain=demo.localhost" });
add({ name: "allow other base", path: "/internal/allow_domain?domain=demo.example.com" });
add({ name: "allow foreign host hdr", path: "/internal/allow_domain?domain=demo.localhost", host: "zzz" });
add({ name: "allow POST", method: "POST", path: "/internal/allow_domain?domain=demo.localhost" });
add({ name: "allow trailing slash", path: "/internal/allow_domain/?domain=demo.localhost", host: D });

// Host routing
add({ name: "apex", path: "/", host: "localhost" });
add({ name: "apex port", path: "/", host: "localhost:3000" });
add({ name: "apex any path", path: "/whatever", host: "localhost" });
add({ name: "apex HEAD", method: "HEAD", path: "/", host: "localhost" });
add({ name: "apex upper", path: "/", host: "LOCALHOST" });
add({ name: "apex dot", path: "/", host: "localhost." });
add({ name: "no host", path: "/", host: null });
add({ name: "empty host", path: "/", host: "" });
add({ name: "unknown host", path: "/", host: "example.com" });
add({ name: "ipv6 host", path: "/", host: "[::1]:3000" });
add({ name: "ip host", path: "/", host: "127.0.0.1" });
add({ name: "missing site", path: "/", host: "missing.localhost" });
add({ name: "missing site path", path: "/x.css", host: "missing.localhost" });
add({ name: "site upper host", path: "/", host: "DEMO.LOCALHOST:9" });
add({ name: "site fqdn dot", path: "/", host: "demo.localhost." });
add({ name: "a.b label", path: "/", host: "a.b.localhost" });
add({ name: "dot label", path: "/", host: "..localhost" });
add({ name: "dotdot label", path: "/", host: "x..y.localhost" });
add({ name: "bare dot base", path: "/", host: ".localhost" });

// Reserved
for (const p of ["/__events", "/__me", "/__me/kv/x", "/__kv", "/__kv/x", "/__fn", "/__fn/hello", "/__kvx", "/__fnx", "/__mex"]) {
  add({ name: `reserved ${p}`, path: p, host: D });
}
add({ name: "inject", path: "/__inject.js", host: D });
add({ name: "inject HEAD", method: "HEAD", path: "/__inject.js", host: D });
add({ name: "inject missing site", path: "/__inject.js", host: "missing.localhost" });
add({ name: "inject apex", path: "/__inject.js", host: "localhost" });
add({ name: "inject range", path: "/__inject.js", host: D, headers: [["Range", "bytes=0-3"]] });
add({ name: "inject POST", method: "POST", path: "/__inject.js", host: D, body: "" });

// Static
const files = ["index.html", "nobody.html", "twobody.html", "upper.html", "bom.html", "badutf8.html", "page.htm", "caps.HTML",
  "noextension", ".hidden", "Makefile", "trailingdot.", "a.tar.gz", "UPPER.CSS", "big.bin", "range.txt", "empty.txt",
  "file.css", "file.js", "file.mjs", "file.json", "file.svg", "file.png", "file.jpg", "file.gif", "file.webp", "file.ico",
  "file.woff", "file.woff2", "file.ttf", "file.txt", "file.xml", "file.pdf", "file.wasm", "file.map", "file.mp4",
  "file.webmanifest", "file.unknownext", "file.ts", "file.md", "file.yaml", "file.rs", "file.bmp"];
for (const f of files) add({ name: `static ${f}`, path: `/${f}`, host: D });
for (const f of ["file.css", "index.html", "range.txt", "nope"]) add({ name: `HEAD ${f}`, method: "HEAD", path: `/${f}`, host: D });
add({ name: "root", path: "/", host: D });
add({ name: "root query", path: "/?a=b", host: D });
add({ name: "sub/", path: "/sub/", host: D });
add({ name: "sub no slash (dir)", path: "/sub", host: D });
add({ name: "dir.html dir", path: "/dir.html", host: D });
add({ name: "sub file", path: "/sub/file.txt", host: D });
add({ name: "not found", path: "/nope.txt", host: D });
add({ name: "space enc", path: "/space%20name.txt", host: D });
add({ name: "pct literal file", path: "/pct%25%2541.txt", host: D });
add({ name: "bad pct", path: "/%zz", host: D });
add({ name: "bad pct2", path: "/pct%%41.txt", host: D });
add({ name: "bad utf8 pct", path: "/%ff", host: D });
add({ name: "nul", path: "/a%00b", host: D });
add({ name: "dotdot raw", path: "/../outside.txt", host: D });
add({ name: "dotdot raw2", path: "/sub/../../outside.txt", host: D });
add({ name: "dotdot enc dots", path: "/%2e%2e/outside.txt", host: D });
add({ name: "dotdot enc slash", path: "/..%2f..%2foutside.txt", host: D });
add({ name: "dotdot enc slash1", path: "/..%2Foutside.txt", host: D });
add({ name: "dotdot to .env", path: "/..%2F.env", host: D });
add({ name: "enc slash ok", path: "/sub%2Ffile.txt", host: D });
add({ name: "enc to root", path: "/sub%2F..", host: D });
add({ name: "enc to root slash", path: "/sub%2F..%2F", host: D });
add({ name: "backslash", path: "/sub\\file.txt", host: D });
add({ name: "enc backslash", path: "/sub%5Cfile.txt", host: D });
add({ name: "double slash", path: "//index.html", host: D });
add({ name: "dot seg", path: "/./index.html", host: D });
add({ name: "sub/..", path: "/sub/..", host: D });
add({ name: "sub/../", path: "/sub/../", host: D });
add({ name: "trailing dot seg", path: "/sub/.", host: D });
add({ name: "query static", path: "/file.css?v=1", host: D });
add({ name: "hash static", path: "/file.css#frag", host: D });
add({ name: "abs-form", raw: "GET http://demo.localhost/file.css HTTP/1.1\r\nHost: demo.localhost\r\nConnection: close\r\n\r\n" });
add({ name: "abs-form other host", raw: "GET http://other.localhost/index.html HTTP/1.1\r\nHost: demo.localhost\r\nConnection: close\r\n\r\n" });
add({ name: "no leading slash", raw: "GET index.html HTTP/1.1\r\nHost: demo.localhost\r\nConnection: close\r\n\r\n" });
add({ name: "star", raw: "OPTIONS * HTTP/1.1\r\nHost: demo.localhost\r\nConnection: close\r\n\r\n" });
add({ name: "http/1.0 no host", raw: "GET / HTTP/1.0\r\n\r\n" });
add({ name: "http/1.0 site", raw: "GET /file.css HTTP/1.0\r\nHost: demo.localhost\r\n\r\n" });
add({ name: "raw utf8 path", raw: "GET /cafÃ©.txt HTTP/1.1\r\nHost: demo.localhost\r\nConnection: close\r\n\r\n" });
add({ name: "enc utf8 path", path: "/caf%C3%A9.txt", host: D });
add({ name: "raw space path", raw: "GET /space name.txt HTTP/1.1\r\nHost: demo.localhost\r\nConnection: close\r\n\r\n" });
add({ name: "POST static", method: "POST", path: "/range.txt", host: D, body: "hi" });
add({ name: "PUT static", method: "PUT", path: "/range.txt", host: D, body: "hi" });
add({ name: "DELETE static", method: "DELETE", path: "/range.txt", host: D });
add({ name: "OPTIONS static", method: "OPTIONS", path: "/range.txt", host: D });
add({ name: "PATCH html", method: "PATCH", path: "/index.html", host: D, body: "" });
add({ name: "weird method", method: "FOO", path: "/range.txt", host: D });
add({ name: "a.b site file", path: "/index.html", host: "a.b.localhost" });
add({ name: "dot label site", path: "/", host: "..localhost" });

// Ranges
for (const r of ["bytes=2-5", "bytes=-5", "bytes=15-", "bytes=0-0", "bytes=19-100", "bytes=20-", "bytes=25-30", "bytes=5-2",
  "bytes=0-1,3-4", "bytes=abc", "items=0-1", "bytes= 2-5", "bytes=-0", "bytes=-50", "BYTES=1-2", "bytes=0-", "bytes=2-5 ",
  "bytes=1-2,", "bytes=-", "bytes=--1", "bytes=1-2-3", "bytes=+1-2", "bytes=01-02", "bytes=1 -2", "bytes=1- 2",
  "bytes=99999999999999999999-", "bytes=0-99999999999999999999", "bytes =1-2", "bytes=,1-2", "bytes=1-2;", "bytes=-5,",
  "bytes=1.5-3", "bytes=-3 ", "bytes=\t1-2", "bytes = 1 - 2", "bytes=", "bytes", "bytesx=1-2", "bytes=18446744073709551615-",
  "bytes=0-18446744073709551615", "bytes=-18446744073709551615", "bytes=1-1", "bytes=19-19", "bytes=19-"]) {
  add({ name: `range ${JSON.stringify(r)}`, path: "/range.txt", host: D, headers: [["Range", r]] });
}
for (const r of ["bytes=0-", "bytes=-1", "bytes=0-0", "bytes=-0"]) {
  add({ name: `empty range ${r}`, path: "/empty.txt", host: D, headers: [["Range", r]] });
}
add({ name: "range POST", method: "POST", path: "/range.txt", host: D, headers: [["Range", "bytes=2-5"]], body: "" });
add({ name: "range HEAD", method: "HEAD", path: "/range.txt", host: D, headers: [["Range", "bytes=2-5"]] });
add({ name: "range HEAD 416", method: "HEAD", path: "/range.txt", host: D, headers: [["Range", "bytes=50-"]] });
add({ name: "range big.bin", path: "/big.bin", host: D, headers: [["Range", "bytes=100-199"]] });
add({ name: "range two headers", path: "/range.txt", host: D, headers: [["Range", "bytes=1-2"], ["Range", "bytes=3-4"]] });
add({ name: "if-range", path: "/range.txt", host: D, headers: [["Range", "bytes=1-2"], ["If-Range", "\"nope\""]] });
add({ name: "ims", path: "/range.txt", host: D, headers: [["If-Modified-Since", "Wed, 01 Jan 2031 00:00:00 GMT"]] });

// Body cap (servers started with SINGLEPAGE_MAX_BODY_BYTES=1000)
add({ name: "cap ok", method: "POST", path: "/up", bodyLen: 1000 });
add({ name: "cap over /up", method: "POST", path: "/up", bodyLen: 1001 });
add({ name: "cap over static", method: "PUT", path: "/range.txt", host: D, bodyLen: 1001 });
add({ name: "cap over api", method: "PUT", path: "/api/sites/demo/files?path=public/x", bodyLen: 5000 });
add({ name: "cap lying CL", raw: "POST /up HTTP/1.1\r\nHost: localhost\r\nContent-Length: 999999\r\nConnection: close\r\n\r\nabc" });
add({ name: "cap chunked over, unread", raw: "POST /up HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n7d0\r\n" + "a".repeat(2000) + "\r\n0\r\n\r\n" });


// Host header parsing (WHATWG URL built from Host + target)
for (const h of ["localhost:99999", "localhost:abc", "localhost:", "a b", "demo.localhost/x", "demo.localhost?x", "demo.localhost#x",
  "user@demo.localhost", "xn--nxasmq6b.localhost", "%41.localhost", "demo.localhost:0", "demo.localhost:65535", "[::1]", "[::1",
  "demo..localhost", "DeMo.LocalHost.", "demo.localhost.:3000", "\u00e4.localhost", "demo_x.localhost", "-demo.localhost", "localhost:3000:1"]) {
  add({ name: `host ${JSON.stringify(h)} /up`, path: "/up", host: h });
  add({ name: `host ${JSON.stringify(h)} /`, path: "/", host: h });
  add({ name: `host ${JSON.stringify(h)} allow`, path: "/internal/allow_domain?domain=demo.localhost", host: h });
}
add({ name: "range 30-25", path: "/range.txt", host: D, headers: [["Range", "bytes=30-25"]] });
add({ name: "range 20-19", path: "/range.txt", host: D, headers: [["Range", "bytes=20-19"]] });
add({ name: "raw 0xff path", raw: "GET /\xff.txt HTTP/1.1\r\nHost: demo.localhost\r\nConnection: close\r\n\r\n" });
add({ name: "raw quote path", raw: "GET /a\"b<c>{d}|e^`.txt HTTP/1.1\r\nHost: demo.localhost\r\nConnection: close\r\n\r\n" });
add({ name: "enc quote pdf", path: "/q%22uote.pdf", host: D });
add({ name: "backslash pdf", path: "/back%5Cslash.pdf", host: D });
add({ name: "utf8 pdf", path: "/%C3%BCn%C3%AF.pdf", host: D });
add({ name: "xff proto apex", path: "/", host: "localhost:8080", headers: [["X-Forwarded-Proto", " https , http"]] });
add({ name: "xff proto empty", path: "/", host: "localhost", headers: [["X-Forwarded-Proto", ""]] });
add({ name: "xff proto comma", path: "/", host: "localhost", headers: [["X-Forwarded-Proto", ",https"]] });

// Apex with forwarded proto, more range/HEAD/large-file cases
add({"name": "apex forwarded https", "path": "/", "host": "localhost:8080", "headers": [["X-Forwarded-Proto", "https"]]});
add({"name": "apex head", "method": "HEAD", "path": "/", "host": "localhost"});
add({"name": "416 big.bin", "path": "/big.bin", "host": "demo.localhost", "headers": [["Range", "bytes=9000-"]]});
add({"name": "206 pdf", "path": "/file.pdf", "host": "demo.localhost", "headers": [["Range", "bytes=0-2"]]});
add({"name": "inject 416", "path": "/__inject.js", "host": "demo.localhost", "headers": [["Range", "bytes=999999-"]]});
add({"name": "inject HEAD range", "method": "HEAD", "path": "/__inject.js", "host": "demo.localhost", "headers": [["Range", "bytes=0-3"]]});
add({"name": "huge", "path": "/huge.mp4", "host": "demo.localhost"});
add({"name": "huge range", "path": "/huge.mp4", "host": "demo.localhost", "headers": [["Range", "bytes=1000000-1999999"]]});

await Bun.write(process.argv[2] ?? "cases.json", JSON.stringify(cases, null, 1));
console.log(cases.length, "cases");
