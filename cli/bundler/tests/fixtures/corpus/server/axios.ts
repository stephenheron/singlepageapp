// Node-only http adapter path behind the browser field; never taken here.
import axios from "axios";
export default (req: any, ctx: any) => {
  const inst = axios.create({ baseURL: "https://example.com/api", params: { a: 1 } });
  return ctx.json({ get: typeof inst.get, uri: inst.getUri({ url: "/x", params: { b: 2 } }), isCancel: axios.isCancel(new axios.Cancel("x")) });
};
