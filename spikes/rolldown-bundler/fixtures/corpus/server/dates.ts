import dayjs from "dayjs";
import utc from "dayjs/plugin/utc";
import { addDays, format, differenceInCalendarDays, parseISO } from "date-fns";
dayjs.extend(utc);
export default (req: any, ctx: any) => {
  const d = parseISO("2024-02-27T12:00:00Z");
  return ctx.json({
    dayjs: dayjs.utc("2024-02-27T12:00:00Z").add(3, "day").format("YYYY-MM-DD HH:mm"),
    fns: format(addDays(d, 3), "yyyy-MM-dd"),
    diff: differenceInCalendarDays(parseISO("2024-03-31"), parseISO("2024-01-01")),
  });
};
