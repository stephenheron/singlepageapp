// Types for a single-page site's server functions and cron jobs:
//
//   import type { Handler } from "singlepage";
//   const handler: Handler = (req, ctx) => ctx.json({ hello: req.query.name ?? "world" });
//   export default handler;
//
// Types only: there is nothing to install, and the import is removed when the
// code is bundled. Written by `singlepage init` and refreshed by
// `singlepage regen-docs`; edits here are overwritten.

declare module "singlepage" {
  /** The request a server function receives. */
  export interface Req {
    method: string;
    /** The path as asked for, still percent-encoded. */
    path: string;
    /** Decoded query parameters; a repeated name keeps its last value. */
    query: Record<string, string>;
    /** Lower-cased names; a header sent more than once is joined with ", ". */
    headers: Record<string, string>;
    /** The body as text ("" for GET and HEAD). */
    body: string;
    /** The body's exact bytes. */
    bytes: Uint8Array;
  }

  /** Who may reach a key from the browser. */
  export type KvClass = "private" | "readonly" | "readwrite";

  /** The site's key/value store with full access. Synchronous. */
  export interface Kv {
    get<T = unknown>(key: string): T | null;
    set(key: string, value: unknown, options?: { class?: KvClass }): void;
    setClass(key: string, cls: KvClass): void;
    remove(key: string): void;
    keys(): string[];
  }

  /** The calling visitor: a verified id and their private store. */
  export interface User {
    id: string;
    kv: {
      get<T = unknown>(key: string): T | null;
      set(key: string, value: unknown): void;
      remove(key: string): void;
      keys(): string[];
    };
  }

  export type SqlValue = null | boolean | number | bigint | string | Uint8Array;
  /** Values for `?`, or one array of them, or one object for `:name`. */
  export type SqlParams = SqlValue[] | [SqlValue[]] | [Record<string, SqlValue>];
  export interface SqlSummary {
    changes: number;
    lastInsertRowid: number | bigint;
  }
  export type SqlRow = Record<string, SqlValue>;

  /** The site's SQLite database. Synchronous; one statement per call. */
  export interface Sql {
    all<T = SqlRow>(sql: string, ...params: SqlParams): T[];
    get<T = SqlRow>(sql: string, ...params: SqlParams): T | null;
    run(sql: string, ...params: SqlParams): SqlSummary;
    /** A script of statements without parameters, in one transaction. */
    exec(script: string): void;
    /** Several statements in one transaction: `[sql, ...params]` or a string each. */
    batch(
      statements: Array<string | [string, ...SqlValue[]] | [string, SqlValue[]] | [string, Record<string, SqlValue>]>,
    ): Array<SqlSummary & { rows: SqlRow[] }>;
  }

  /** A stored file's metadata. */
  export interface FileInfo {
    key: string;
    /** Bytes. */
    size: number;
    /** Hex SHA-256 of the bytes; the object's ETag. */
    sha256: string;
    contentType: string;
    /** Served from `/__files/<key>` when true. */
    public: boolean;
    /** Milliseconds since the epoch. */
    modified: number;
  }

  export interface FilePutOptions {
    /** Default: guessed from the key (`text/plain; charset=utf-8` for string data). */
    contentType?: string;
    /** Default: the existing object's flag, else private. */
    public?: boolean;
    /** Write only if the current ETag matches (`"<sha256>"` or bare hex). */
    ifMatch?: string;
    /** `"*"`: write only if the key is new. */
    ifNoneMatch?: string;
  }

  export interface FileList {
    objects: FileInfo[];
    /** With a delimiter: the rolled-up "directories", e.g. `photos/2026/`. */
    prefixes: string[];
    /** Pass as `after` for the next page; `null` at the end. */
    next: string | null;
  }

  /** What `ctx.files.response` returns; return it from a handler. */
  export interface FileReply {
    readonly key: string;
  }

  /**
   * The site's stored files: private unless marked public. At most 16 MiB
   * moves per `put` or `get`; larger objects arrive with `singlepage files
   * put` and leave through `response`, `copy` or a ranged `get`.
   */
  export interface Files {
    put(key: string, data: Uint8Array | ArrayBuffer | ArrayBufferView | string, options?: FilePutOptions): FileInfo;
    /** `null` if there is no such object. */
    get(key: string, options?: { offset?: number; length?: number }): (FileInfo & { bytes: Uint8Array }) | null;
    head(key: string): FileInfo | null;
    /** Whether it existed. */
    delete(key: string): boolean;
    /** Key order; at most `limit` (1 to 1000, default 1000) objects and prefixes together. */
    list(options?: { prefix?: string; delimiter?: string; after?: string; limit?: number }): FileList;
    /** A new name for the same bytes: any size, no new disk. */
    copy(from: string, to: string, options?: FilePutOptions): FileInfo;
    /** Throws if there is no such object. */
    setPublic(key: string, isPublic: boolean): void;
    /** `/__files/<key>`, each segment percent-encoded; says nothing about whether it exists. */
    url(key: string): string;
    /**
     * A reply the server answers by streaming the object (Range, ETag, the
     * `/__files` serving rules), private or not; 404 if it doesn't exist.
     */
    response(key: string, options?: { status?: number; headers?: ReplyHeaders; download?: string }): FileReply;
  }

  export type ReplyHeaders =
    | Headers
    | Array<[string, string | number]>
    | Record<string, string | number | Array<string | number>>;

  export interface ReplyInit {
    /** 200 to 599; default 200. */
    status?: number;
    headers?: ReplyHeaders;
  }

  /** A response written as an object. */
  export interface Reply extends ReplyInit {
    /** A string, bytes (`ArrayBuffer` or typed array), or a value sent as JSON. */
    body?: unknown;
  }

  export interface Ctx {
    kv: Kv;
    sql: Sql;
    files: Files;
    /** Captured as the site's logs (`singlepage logs`). */
    console: Pick<Console, "log" | "info" | "warn" | "error">;
    /** Outbound HTTP to public hosts; the same function as the global `fetch`. */
    fetch: typeof fetch;
    json(data: unknown, init?: ReplyInit): Reply;
    text(body: unknown, init?: ReplyInit): Reply;
    html(body: unknown, init?: ReplyInit): Reply;
    /** Send the visitor to a path or URL; 302 unless given. */
    redirect(location: string | URL, status?: 301 | 302 | 303 | 307 | 308): Reply;
    /** `null` when there is no caller (cron). */
    user: User | null;
    /** The site's secrets, from `.env`. */
    env: Readonly<Record<string, string | undefined>>;
  }

  /**
   * A server function (`server/<name>`): what it returns becomes the response.
   * A `Reply`, a `Response`, or any other value, which is sent as JSON.
   */
  export type Handler = (req: Req, ctx: Ctx) => unknown;

  export interface CronEvent {
    /** The job's name in the `cron` map. */
    job: string;
    /** When this run started, in milliseconds since the epoch. */
    scheduledAt: number;
  }

  /** A cron job (`cron/<name>`). `ctx.user` is `null`. */
  export type CronHandler = (event: CronEvent, ctx: Ctx) => unknown;
}

/**
 * A `.wasm` file imported by server or cron code: its bytes, for
 * `WebAssembly.instantiate` or a package's init function.
 */
declare module "*.wasm" {
  const bytes: Uint8Array;
  export default bytes;
}
