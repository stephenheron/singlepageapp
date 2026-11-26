// Echoes the request as the handler sees it.
export default (req, ctx) =>
  ctx.json({
    method: req.method,
    path: req.path,
    query: req.query,
    body: req.body,
    header: req.headers["x-selftest"] ?? null,
    headerNamesLowercase: Object.keys(req.headers).every((k) => k === k.toLowerCase()),
  });
