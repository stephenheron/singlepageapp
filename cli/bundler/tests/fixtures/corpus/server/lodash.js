// CommonJS-only package, default + deep imports.
import _ from "lodash";
import chunk from "lodash/chunk";
export default (req, ctx) => ctx.json({
  chunk: chunk([1, 2, 3, 4, 5], 2),
  group: _.groupBy(["one", "two", "three"], "length"),
  tmpl: _.template("hi <%= name %>")({ name: "ada" }),
  deep: _.merge({ a: { b: 1 } }, { a: { c: 2 } }),
});
