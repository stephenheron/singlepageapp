// URL and URLSearchParams (the URL Standard). Parsing, serialising and the
// setters are the host's (src/web_url.rs, the `url` crate); a URL lives here
// as its component strings:
//
//   __host_url_parse(input, base?) -> [href, origin, protocol, username, password,
//                                      host, hostname, port, pathname, search, hash] | null
//   __host_url_set(href, setter, value) -> the same, or null for an invalid href
//   __host_form_parse(query) -> [[name, value], ...]
//
// Serialising application/x-www-form-urlencoded is done here, with the
// engine's encodeURIComponent.
import { defineGlobal, idlClass, needArgs, usv } from "./webidl.js";

const g = globalThis;
const hostParse = g.__host_url_parse;
const hostSet = g.__host_url_set;
const formParse = g.__host_form_parse;
// Internal to the runtime: site code never sees them.
delete g.__host_url_parse;
delete g.__host_url_set;
delete g.__host_form_parse;

const HREF = 0, ORIGIN = 1, PROTOCOL = 2, USERNAME = 3, PASSWORD = 4, HOST = 5, HOSTNAME = 6, PORT = 7, PATHNAME = 8, SEARCH = 9, HASH = 10;

// The urlencoded serializer leaves only ASCII alphanumerics and *-._ as they
// are and writes a space as "+"; encodeURIComponent also leaves !'()~.
const formEncode = (s) =>
  encodeURIComponent(s).replace(/[!'()~]|%20/g, (c) => (c === "%20" ? "+" : "%" + c.charCodeAt(0).toString(16).toUpperCase()));
const serialize = (list) => list.map(([k, v]) => formEncode(k) + "=" + formEncode(v)).join("&");

let paramsList; // (params) -> its list
let setParamsList; // (params, list)
let attachParams; // (params, onUpdate)

class URLSearchParams {
  #list = [];
  #onUpdate = null; // set when the object is a URL's searchParams

  static {
    paramsList = (p) => p.#list;
    setParamsList = (p, list) => {
      p.#list = list;
    };
    attachParams = (p, onUpdate) => {
      p.#onUpdate = onUpdate;
    };
  }

  constructor(init = "") {
    if (init !== null && (typeof init === "object" || typeof init === "function")) {
      const iter = init[Symbol.iterator];
      if (iter !== undefined && iter !== null) {
        if (typeof iter !== "function") throw new TypeError("URLSearchParams: init is not iterable");
        for (const pair of init) {
          if (pair === null || (typeof pair !== "object" && typeof pair !== "function")) {
            throw new TypeError("URLSearchParams: each pair must be a sequence");
          }
          const items = [...pair];
          if (items.length !== 2) throw new TypeError("URLSearchParams: each pair must have exactly two items");
          this.#list.push([usv(items[0]), usv(items[1])]);
        }
      } else {
        for (const key of Reflect.ownKeys(init)) {
          const d = Reflect.getOwnPropertyDescriptor(init, key);
          if (d && d.enumerable) this.#list.push([usv(key), usv(init[key])]);
        }
      }
    } else {
      let s = usv(init);
      if (s.startsWith("?")) s = s.slice(1);
      this.#list = formParse(s);
    }
  }

  #update() {
    if (this.#onUpdate) this.#onUpdate(serialize(this.#list));
  }

  get size() {
    return this.#list.length;
  }

  append(name, value) {
    needArgs(arguments.length, 2, "URLSearchParams.append");
    this.#list.push([usv(name), usv(value)]);
    this.#update();
  }

  delete(name, value = undefined) {
    needArgs(arguments.length, 1, "URLSearchParams.delete");
    const n = usv(name);
    const v = value === undefined ? undefined : usv(value);
    this.#list = this.#list.filter(([k, x]) => !(k === n && (v === undefined || x === v)));
    this.#update();
  }

  get(name) {
    needArgs(arguments.length, 1, "URLSearchParams.get");
    const n = usv(name);
    const hit = this.#list.find(([k]) => k === n);
    return hit ? hit[1] : null;
  }

  getAll(name) {
    needArgs(arguments.length, 1, "URLSearchParams.getAll");
    const n = usv(name);
    return this.#list.filter(([k]) => k === n).map(([, v]) => v);
  }

  has(name, value = undefined) {
    needArgs(arguments.length, 1, "URLSearchParams.has");
    const n = usv(name);
    const v = value === undefined ? undefined : usv(value);
    return this.#list.some(([k, x]) => k === n && (v === undefined || x === v));
  }

  set(name, value) {
    needArgs(arguments.length, 2, "URLSearchParams.set");
    const n = usv(name);
    const v = usv(value);
    const i = this.#list.findIndex(([k]) => k === n);
    if (i === -1) {
      this.#list.push([n, v]);
    } else {
      this.#list[i] = [n, v];
      this.#list = this.#list.filter(([k], j) => j <= i || k !== n);
    }
    this.#update();
  }

  // Stable, by UTF-16 code units of the name (which is what < compares).
  sort() {
    this.#list = this.#list.toSorted(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
    this.#update();
  }

  forEach(callback, thisArg = undefined) {
    if (typeof callback !== "function") throw new TypeError("URLSearchParams.forEach: callback is not a function");
    for (let i = 0; i < this.#list.length; i++) {
      const [k, v] = this.#list[i];
      callback.call(thisArg, v, k, this);
    }
  }

  // Live iterators, like the standard's: they see changes made while iterating.
  *entries() {
    for (let i = 0; i < this.#list.length; i++) yield [this.#list[i][0], this.#list[i][1]];
  }

  *keys() {
    for (let i = 0; i < this.#list.length; i++) yield this.#list[i][0];
  }

  *values() {
    for (let i = 0; i < this.#list.length; i++) yield this.#list[i][1];
  }

  toString() {
    return serialize(this.#list);
  }
}
idlClass(URLSearchParams, "URLSearchParams");
Object.defineProperty(URLSearchParams.prototype, Symbol.iterator, {
  value: URLSearchParams.prototype.entries,
  writable: true,
  configurable: true,
});

class URL {
  #p;
  #params = null; // the searchParams object, made on first use

  constructor(url, base = undefined) {
    needArgs(arguments.length, 1, "URL");
    const p = hostParse(usv(url), base === undefined ? undefined : usv(base));
    if (p === null) throw new TypeError(`Invalid URL: ${usv(url)}`);
    this.#p = p;
  }

  static canParse(url, base = undefined) {
    needArgs(arguments.length, 1, "URL.canParse");
    return hostParse(usv(url), base === undefined ? undefined : usv(base)) !== null;
  }

  static parse(url, base = undefined) {
    needArgs(arguments.length, 1, "URL.parse");
    const u = usv(url);
    const b = base === undefined ? undefined : usv(base);
    try {
      return new URL(u, b);
    } catch {
      return null;
    }
  }

  #set(setter, value) {
    const p = hostSet(this.#p[HREF], setter, usv(value));
    if (p === null) {
      if (setter === "href") throw new TypeError(`Invalid URL: ${usv(value)}`);
      return;
    }
    const queryChanged = p[SEARCH] !== this.#p[SEARCH];
    this.#p = p;
    if (queryChanged && this.#params) setParamsList(this.#params, formParse(p[SEARCH].slice(1)));
  }

  get href() {
    return this.#p[HREF];
  }
  set href(v) {
    this.#set("href", v);
  }
  get origin() {
    return this.#p[ORIGIN];
  }
  get protocol() {
    return this.#p[PROTOCOL];
  }
  set protocol(v) {
    this.#set("protocol", v);
  }
  get username() {
    return this.#p[USERNAME];
  }
  set username(v) {
    this.#set("username", v);
  }
  get password() {
    return this.#p[PASSWORD];
  }
  set password(v) {
    this.#set("password", v);
  }
  get host() {
    return this.#p[HOST];
  }
  set host(v) {
    this.#set("host", v);
  }
  get hostname() {
    return this.#p[HOSTNAME];
  }
  set hostname(v) {
    this.#set("hostname", v);
  }
  get port() {
    return this.#p[PORT];
  }
  set port(v) {
    this.#set("port", v);
  }
  get pathname() {
    return this.#p[PATHNAME];
  }
  set pathname(v) {
    this.#set("pathname", v);
  }
  get search() {
    return this.#p[SEARCH];
  }
  set search(v) {
    this.#set("search", v);
  }
  get searchParams() {
    if (!this.#params) {
      const params = new URLSearchParams(this.#p[SEARCH]);
      attachParams(params, (query) => {
        // The query is already encoded, so the search setter keeps it as it is.
        this.#p = hostSet(this.#p[HREF], "search", query) ?? this.#p;
      });
      this.#params = params;
    }
    return this.#params;
  }
  get hash() {
    return this.#p[HASH];
  }
  set hash(v) {
    this.#set("hash", v);
  }

  toString() {
    return this.#p[HREF];
  }

  toJSON() {
    return this.#p[HREF];
  }
}
idlClass(URL, "URL");

defineGlobal("URL", URL);
defineGlobal("URLSearchParams", URLSearchParams);
