// Checks .env values server-side; returns only booleans, never the secrets.
export default (req, ctx) =>
  ctx.json({
    plain: ctx.env.SELFTEST_SECRET === "open-sesame",
    doubleQuoted: ctx.env.SELFTEST_MULTILINE === "two\nlines",
    singleQuoted: ctx.env.SELFTEST_DOLLAR === "pa$$word",
    absentIsUndefined: ctx.env.SELFTEST_NOT_SET === undefined,
    readOnly: (() => {
      try {
        ctx.env.SELFTEST_SECRET = "changed";
      } catch {}
      return ctx.env.SELFTEST_SECRET === "open-sesame";
    })(),
  });
