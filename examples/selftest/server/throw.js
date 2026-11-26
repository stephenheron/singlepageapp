// Failures: an uncaught error, a stack overflow, a rejected promise.
export default async (req) => {
  if (req.query.kind === "stack") {
    const down = (n) => down(n + 1) + 1;
    return down(0);
  }
  if (req.query.kind === "reject") await Promise.reject(new Error("rejected on purpose"));
  throw new Error("thrown on purpose");
};
