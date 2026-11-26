// GET /__fn — server/index.js is mounted at the bare /__fn path.
export default (req, ctx) => ctx.json({ index: true, method: req.method });
