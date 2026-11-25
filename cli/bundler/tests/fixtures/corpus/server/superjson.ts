import superjson from "superjson";
import qs from "qs";
export default (req: any, ctx: any) => {
  const s = superjson.stringify({ d: new Date(0), m: new Map([["k", 1]]), s: new Set([1, 2]), b: BigInt(10) });
  const back = superjson.parse<any>(s);
  return ctx.json({ s, roundtrip: back.m.get("k") === 1 && back.s.has(2) && back.d.getTime() === 0, qs: qs.parse("a[b][c]=1&x=2&x=3"), qss: qs.stringify({ a: [1, 2] }) });
};
