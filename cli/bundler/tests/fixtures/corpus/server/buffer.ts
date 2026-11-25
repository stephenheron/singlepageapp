// A package built on Buffer (iconv-lite, CJS) plus the global Buffer in site code.
import iconv from "iconv-lite";
export default (req: any, ctx: any) => {
  const latin1 = iconv.encode("héllo €", "win1252");
  return ctx.json({
    bytes: Array.from(latin1),
    back: iconv.decode(latin1, "win1252"),
    sjis: iconv.decode(Buffer.from([0x82, 0xa0, 0x82, 0xa2]), "shift_jis"),
    b64: Buffer.from("héllo").toString("base64"),
    hex: Buffer.concat([Buffer.from("ab"), Buffer.alloc(2, 1)]).toString("hex"),
    isBuf: Buffer.isBuffer(latin1),
  });
};
