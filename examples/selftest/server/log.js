// Writes site logs; the page watches for them as "log" frames on /__events.
export default (req, ctx) => {
  console.log("selftest log", req.query.token);
  ctx.console.warn("selftest warn", req.query.token);
  return ctx.json({ logged: true });
};
