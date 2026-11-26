// Each way a handler can produce a response, picked by ?kind=.
export default (req, ctx) => {
  switch (req.query.kind) {
    case "text":
      return ctx.text("plain text");
    case "html":
      return ctx.html("<p>html</p>");
    case "json-init":
      return ctx.json({ made: true }, { status: 202, headers: { "x-made": "yes" } });
    case "response":
      return new Response("from Response", { status: 203, headers: { "x-kind": "response" } });
    case "object":
      return { status: 201, headers: { "X-Custom": "1", "x-number": 42 }, body: { created: true } };
    case "object-string":
      return { body: "string body" };
    case "object-empty":
      return { status: 204, body: null };
    case "array":
      return [1, 2, 3];
    case "cookies":
      return {
        headers: { "set-cookie": ["st_a=1; Path=/", "st_b=2; Path=/"] },
        body: "ok",
      };
    case "bad-status":
      return { status: 99, body: "never sent" };
    default:
      return ctx.json({ error: "unknown kind" }, { status: 400 });
  }
};
