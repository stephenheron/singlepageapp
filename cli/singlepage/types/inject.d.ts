// Types for the client every page of a single-page site can import:
//
//   import { kv, fn, user } from "/__inject.js";
//
// Written by `singlepage init` and refreshed by `singlepage regen-docs`; edits
// here are overwritten. TypeScript finds this file through "paths" in
// tsconfig.json: { "/__inject.js": ["./client/inject.d.ts"] }.

/** GET `url` and parse the JSON; throws on a non-2xx response. */
export function fetchJSON<T = unknown>(url: string, opts?: RequestInit): Promise<T>;

/** One change to the site's key/value store. `value` is present for "set". */
export interface KvChange<T = unknown> {
  key: string;
  action: "set" | "delete";
  value?: T;
}

/** Stops a subscription. */
export type Unsubscribe = () => void;

/**
 * The site's key/value store, as the browser may use it: `readwrite` keys can
 * be read and written, `readonly` keys read, `private` keys look absent.
 * Values are any JSON-serializable data.
 */
export const kv: {
  /** The value, or `null` when the key is absent (or private). */
  get<T = unknown>(key: string): Promise<T | null>;
  set(key: string, value: unknown): Promise<void>;
  remove(key: string): Promise<void>;
  keys(): Promise<string[]>;
  /** Every change the page may see. */
  subscribe<T = unknown>(handler: (change: KvChange<T>) => void): Unsubscribe;
  /** Changes to keys matching `pattern`: an exact key, `"prefix:*"`, or `"*"`. */
  subscribe<T = unknown>(pattern: string, handler: (change: KvChange<T>) => void): Unsubscribe;
  /** Changes to one key. */
  on<T = unknown>(key: string, handler: (change: KvChange<T>) => void): Unsubscribe;
};

/** This visitor: a stable anonymous id and a private store only they can reach. */
export const user: {
  id(): Promise<string>;
  kv: {
    get<T = unknown>(key: string): Promise<T | null>;
    set(key: string, value: unknown): Promise<void>;
    remove(key: string): Promise<void>;
    keys(): Promise<string[]>;
  };
};

export interface FnOptions {
  /** Default "GET". */
  method?: string;
  /** Sent as the query string. */
  query?: Record<string, string | number | boolean>;
  /** A string is sent as it is; anything else as JSON. */
  body?: unknown;
  headers?: Record<string, string>;
}

/**
 * Call a server function by name (`server/<name>`, at `/__fn/<name>`). A JSON
 * response is parsed, anything else is text; a non-2xx response throws an
 * `Error` carrying the handler's `{ error }` message.
 */
export const fn: {
  <T = unknown>(name: string, opts?: FnOptions): Promise<T>;
  get<T = unknown>(name: string, query?: FnOptions["query"]): Promise<T>;
  post<T = unknown>(name: string, body?: unknown, opts?: FnOptions): Promise<T>;
};
