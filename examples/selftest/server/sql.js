// ctx.sql, checked against the tables the migrations create. GET runs every
// check under ?run=<prefix> and returns { name: { ok, got? } }; POST
// { op: "cleanup", run } removes that run's rows, and { op: "count", run } and
// { op: "tick" } read rows back for the page's own checks.

const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
const throws = (f, want) => {
  try {
    f();
    return "did not throw";
  } catch (e) {
    const msg = String(e?.message ?? e);
    return (want instanceof RegExp ? want.test(msg) : msg === want) || msg;
  }
};

function checks(sql, run) {
  return {
    "migrations ran in order": () => {
      const rows = sql.all("SELECT name FROM _singlepage_migrations ORDER BY name");
      return same(rows.map((r) => r.name), ["0001_create_notes.sql", "0002_accounts_and_ticks.sql"]) || JSON.stringify(rows);
    },
    "run: changes and lastInsertRowid": () => {
      const r = sql.run("INSERT INTO notes (run, body, n) VALUES (?, ?, ?)", run, "first", 1);
      const row = sql.get("SELECT id FROM notes WHERE rowid = ?", r.lastInsertRowid);
      return (r.changes === 1 && row?.id === r.lastInsertRowid) || JSON.stringify({ r, row });
    },
    "all: rows as objects, in order": () => {
      sql.run("INSERT INTO notes (run, body, n) VALUES (?, ?, ?)", run, "second", 2);
      const rows = sql.all("SELECT body, n FROM notes WHERE run = ? ORDER BY n", run);
      return same(rows, [{ body: "first", n: 1 }, { body: "second", n: 2 }]) || JSON.stringify(rows);
    },
    "get: first row, or null": () => {
      const first = sql.get("SELECT body FROM notes WHERE run = ? ORDER BY n", run);
      const none = sql.get("SELECT body FROM notes WHERE run = ? AND n > 99", run);
      return (first?.body === "first" && none === null) || JSON.stringify({ first, none });
    },
    "parameters: an array, and :named from an object": () => {
      const a = sql.get("SELECT body FROM notes WHERE run = ? AND n = ?", [run, 2]);
      const b = sql.get("SELECT body FROM notes WHERE run = :run AND n = $n", { run, n: 1 });
      return (a?.body === "second" && b?.body === "first") || JSON.stringify({ a, b });
    },
    "RETURNING and ON CONFLICT upsert": () => {
      sql.run("INSERT INTO accounts VALUES (?, 'a', 10), (?, 'b', 0)", run, run);
      const up = sql.get(
        "INSERT INTO accounts VALUES (?, 'a', 5) ON CONFLICT (run, name) DO UPDATE SET bal = bal + excluded.bal RETURNING bal",
        run,
      );
      return up?.bal === 15 || JSON.stringify(up);
    },
    "values: BigInt, booleans, null, blobs, unicode": () => {
      const big = 2n ** 62n;
      const r = sql.get(
        "SELECT ? AS big, ? AS safe, ? AS t, ? AS nul, ? AS pic, ? AS text, typeof(?) AS ty",
        big, 2 ** 40, true, null, new Uint8Array([0, 255, 7]), "héllo ✓", 1.5,
      );
      const ok =
        r.big === big && r.safe === 2 ** 40 && r.t === 1 && r.nul === null &&
        r.pic instanceof Uint8Array && same([...r.pic], [0, 255, 7]) && r.text === "héllo ✓" && r.ty === "real";
      return ok || String(Object.entries(r).map(([k, v]) => `${k}=${typeof v}:${v}`));
    },
    "batch: one transaction, all or nothing": () => {
      const move = (amt) => [
        ["UPDATE accounts SET bal = bal - ? WHERE run = ? AND name = 'a'", amt, run],
        ["UPDATE accounts SET bal = bal + ? WHERE run = ? AND name = 'b'", amt, run],
      ];
      const done = sql.batch(move(5));
      const failed = throws(() => sql.batch(move(100)), "CHECK constraint failed: bal >= 0");
      const bals = sql.all("SELECT name, bal FROM accounts WHERE run = ? ORDER BY name", run);
      return (
        (done.length === 2 && done[0].changes === 1 && failed === true && same(bals, [{ name: "a", bal: 10 }, { name: "b", bal: 5 }])) ||
        JSON.stringify({ done, failed, bals })
      );
    },
    "exec: a script in one transaction": () => {
      const failed = throws(
        () => sql.exec(`INSERT INTO notes (run, body) VALUES ('${run}', 'from exec'); INSERT INTO nope VALUES (1);`),
        "no such table: nope",
      );
      const n = sql.get("SELECT count(*) AS n FROM notes WHERE run = ? AND body = 'from exec'", run).n;
      return (failed === true && n === 0) || JSON.stringify({ failed, n });
    },
    "foreign keys are enforced": () =>
      throws(() => sql.run("INSERT INTO entries (run, name) VALUES (?, 'ghost')", run), "FOREIGN KEY constraint failed"),
    "one statement per call; parameters must match": () => {
      const a = throws(() => sql.all("SELECT 1; SELECT 2"), /^ctx\.sql runs one statement at a time/);
      const b = throws(() => sql.all("SELECT ?, ?", 1), "the statement takes 2 parameters, 1 given");
      const c = throws(() => sql.all("SELECT ?", { nested: true }, 2), /^sql parameter 1 must be/);
      return (a === true && b === true && c === true) || JSON.stringify({ a, b, c });
    },
    "guards: transactions, ATTACH, pragmas, temp tables": () => {
      const cases = [
        ["BEGIN", /^transaction statements are not allowed/],
        ["ATTACH 'data/kv.sqlite' AS kv", "ATTACH, DETACH and VACUUM are not allowed"],
        ["PRAGMA foreign_keys = OFF", "PRAGMA foreign_keys = ... is not allowed"],
        ["CREATE TEMP TABLE t (x)", "temporary objects are not allowed"],
      ];
      const bad = cases.map(([s, want]) => [s, throws(() => sql.run(s), want)]).filter(([, r]) => r !== true);
      return bad.length === 0 || JSON.stringify(bad);
    },
    "the migration record is read-only": () =>
      throws(() => sql.run("DELETE FROM _singlepage_migrations"), /is kept by the platform/),
  };
}

export default async (req, ctx) => {
  if (req.method === "POST") {
    const { op, run } = JSON.parse(req.body || "{}");
    if (op === "cleanup") {
      const r = ctx.sql.batch([
        ["DELETE FROM entries WHERE run = ?", run],
        ["DELETE FROM accounts WHERE run = ?", run],
        ["DELETE FROM notes WHERE run = ?", run],
      ]);
      return ctx.json({ removed: r.reduce((n, s) => n + s.changes, 0) });
    }
    if (op === "count") return ctx.json(ctx.sql.get("SELECT count(*) AS n FROM notes WHERE run = ?", run));
    if (op === "tick") return ctx.json(ctx.sql.get("SELECT runs, at FROM ticks WHERE job = 'tick'"));
    return ctx.json({ error: `unknown op ${op}` }, { status: 400 });
  }
  const run = req.query.run;
  if (!run) return ctx.json({ error: "?run= is required" }, { status: 400 });
  const results = {};
  for (const [name, check] of Object.entries(checks(ctx.sql, run))) {
    try {
      const v = check();
      results[name] = v === true ? { ok: true } : { ok: false, got: String(v) };
    } catch (e) {
      results[name] = { ok: false, got: String(e?.message ?? e) };
    }
  }
  return ctx.json(results);
};
