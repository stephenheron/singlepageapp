// Runs every 10 s (singlepage.json). Records each run in a readonly key the
// page reads and subscribes to.
export default async ({ job, scheduledAt }, ctx) => {
  const prev = await ctx.kv.get("cron:tick");
  await ctx.kv.set(
    "cron:tick",
    { job, scheduledAt, ranAt: Date.now(), userIsNull: ctx.user === null, runs: (prev?.runs ?? 0) + 1 },
    { class: "readonly" },
  );
};
