// Writes site logs. The page checks they never reach it on /__events;
// cli-checks.sh reads them back with `singlepage logs --live`.
export default (req, ctx) => {
  console.log("selftest log", req.query.token);
  ctx.console.warn("selftest warn", req.query.token);
  return ctx.json({ logged: true });
};
