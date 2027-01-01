/// <reference lib="esnext.disposable" preserve="true" />
/**
 * Bloodgres: an embedded PostgreSQL-compatible database in one WebAssembly module, for browsers,
 * Node and Deno.
 *
 * ```ts
 * import { Bloodgres } from "@bloodgres/bloodgres";
 *
 * const db = await Bloodgres.create();
 * db.exec("CREATE TABLE users (id BIGSERIAL PRIMARY KEY, name TEXT NOT NULL)");
 * db.query("INSERT INTO users (name) VALUES ($1)", ["Ada"]);
 * const { rows } = db.query<{ id: number; name: string }>("SELECT * FROM users WHERE id = $1", [1]);
 * db.close();
 * ```
 *
 * Calls run to completion on the calling thread, so a statement that would have to wait for another
 * session's lock cannot: it fails at once with SQLSTATE `55P03`.
 *
 * @module
 */

import {
  BloodgresError,
  encodeParam,
  type FieldInfo,
  MessageWriter,
  type PgNotification,
  readCommandTag,
  readError,
  readFields,
  readMessages,
  readNotification,
  readParameterTypes,
  readRow,
  resultFormat,
} from "./wire.ts";

export { BloodgresError, type FieldInfo, type PgNotification };
export {
  openOpfs,
  OpfsBloodgres,
  OpfsPersistence,
  type OpfsCloseOptions,
  type OpfsDirectoryLike,
  type OpfsFileHandleLike,
  type OpfsFileLike,
  type OpfsMode,
  type OpfsOptions,
  type OpfsPersistenceOptions,
  type OpfsReadWriteOptions,
  type OpfsResolvedMode,
  type OpfsSyncAccessHandleLike,
  type OpfsWasmOption,
  type OpfsWritableStreamLike,
} from "./opfs.ts";

/** Options of {@link Bloodgres.create}. */
export interface BloodgresOptions {
  /** Where to load the WebAssembly module from. By default it is the one in this package. */
  wasmUrl?: URL | string;
  /** The WebAssembly module bytes itself, for environments that cannot load it from a URL. */
  wasmBytes?: Uint8Array;
  /** A pre-compiled WebAssembly module, for runtimes that restrict dynamic compilation. */
  wasmModule?: WebAssembly.Module;
  /** The database to connect to, created if it does not exist. By default `"postgres"`. */
  database?: string;
  /** An image made by {@link Bloodgres.dumpImage} to start from, instead of an empty database. */
  image?: Uint8Array;
}

/** What a query returned. */
export interface QueryResult<T = Record<string, unknown>> {
  rows: T[];
  fields: FieldInfo[];
  /** Rows an INSERT, UPDATE, DELETE or MERGE changed. */
  affectedRows?: number;
  /** The command tag, such as `"SELECT 3"`. */
  command: string;
}

// --- The WebAssembly instance ---

/** The exports of the module. Pointers and lengths are i32, handles and counts i64. */
interface Exports {
  memory: WebAssembly.Memory;
  __wasm_call_ctors(): void;
  __blood_last_trap_ptr(): number;
  blood_alloc(size: number, align: number): number;
  blood_free(ptr: number, size: number): void;
  bloodgres_abi_version(): number;
  bloodgres_wasm_set_time_ns(ns: bigint): void;
  bloodgres_engine_open(path: number, pathLen: number, out: number): number;
  bloodgres_engine_close(engine: bigint): number;
  bloodgres_engine_snapshot(engine: bigint, out: number): number;
  bloodgres_engine_snapshot_free?(engine: bigint, snap: bigint): number;
  bloodgres_engine_branch(engine: bigint, snap: bigint, out: number): number;
  bloodgres_engine_wal_bytes(engine: bigint): bigint;
  bloodgres_engine_dump_image(engine: bigint, buf: number, len: number, needed: number): number;
  bloodgres_engine_load_image(img: number, len: number, out: number): number;
  bloodgres_session_open(engine: bigint, out: number): number;
  bloodgres_session_feed(session: bigint, input: number, len: number, out: number, cap: number, needed: number): number;
  bloodgres_session_cancel(session: bigint, out: number, cap: number, needed: number): number;
  bloodgres_session_close(session: bigint): number;
}

const ABI_VERSION = 1;
const OK = 1;
const NEED_MORE = 2;
const BUF_SMALL = 3;
const WOULD_BLOCK = 4;
const TERMINATED = 5;
const EMPTY = new Uint8Array(0);
const MAX_WASM_ALLOC = 0x7fff_ffff;
const DB_MAGIC_PREFIX = [0x42, 0x47, 0x44, 0x42] as const; // "BGDB"
const SUPPORTED_IMAGE_VERSION = 1;

function unsupportedImageFormatError(image: Uint8Array): BloodgresError | undefined {
  if (image.byteLength < 8) return undefined;
  for (let i = 0; i < 4; i++) {
    if (image[i] !== DB_MAGIC_PREFIX[i]) return undefined;
  }
  let magicRev = 0;
  for (let i = 4; i < 8; i++) {
    const b = image[i];
    if (b < 0x30 || b > 0x39) return undefined;
    magicRev = magicRev * 10 + (b - 0x30);
  }
  if (magicRev > 1) {
    return new BloodgresError(
      `unsupported snapshot image format version (magic BGDB${String(magicRev).padStart(4, "0")})`,
      "0A000",
    );
  }
  if (magicRev === 1 && image.byteLength >= 12) {
    const version = new DataView(image.buffer, image.byteOffset, image.byteLength).getUint32(8, true);
    if (version > SUPPORTED_IMAGE_VERSION) {
      return new BloodgresError(
        `unsupported snapshot image format version ${version}`,
        "0A000",
      );
    }
  }
  return undefined;
}

/** Buffers begin with this size, and are given back after use if they have grown beyond the other. */
const FIRST_BYTES = 1 << 16;
const KEEP_BYTES = 1 << 20;

/** Room in linear memory that grows with what it has to hold. */
interface WasmBuffer {
  ptr: number;
  size: number;
}

/** One instance of the module, shared by a database, its branches and all their sessions. */
class Instance {
  readonly #wasm: Exports;
  readonly #cell: number;
  readonly #input: WasmBuffer = { ptr: 0, size: 0 };
  readonly #output: WasmBuffer = { ptr: 0, size: 0 };
  #dead: Error | undefined;
  /** Goes up whenever tables may have changed, so that sessions prepare their statements anew. */
  catalogVersion = 0;

  constructor(wasmInstance: WebAssembly.Instance) {
    this.#wasm = wasmInstance.exports as unknown as Exports;
    this.#wasm.__wasm_call_ctors();
    const abi = this.#wasm.bloodgres_abi_version();
    if (abi !== ABI_VERSION) throw new Error(`the WebAssembly module has ABI version ${abi}, not ${ABI_VERSION}`);
    this.#cell = this.#wasm.blood_alloc(8, 8) >>> 0;
    this.#reserve(this.#input, FIRST_BYTES);
    this.#reserve(this.#output, FIRST_BYTES);
  }

  static async instantiate(module: WebAssembly.Module): Promise<Instance> {
    return new Instance(await WebAssembly.instantiate(module, {}));
  }

  /**
   * Call into the module. When that throws, the engine trapped or ran out of stack halfway through
   * something, and nothing in its memory can be trusted any more.
   */
  #call<T>(f: (wasm: Exports) => T): T {
    if (this.#dead) throw this.#dead;
    try {
      return f(this.#wasm);
    } catch (cause) {
      this.#dead = new Error("the database engine crashed; every database and session of this instance is lost", { cause });
      throw this.#dead;
    }
  }

  #reserve(buf: WasmBuffer, size: number): void {
    if (size <= buf.size) return;
    if (!Number.isSafeInteger(size) || size < 0 || size > MAX_WASM_ALLOC) {
      throw new RangeError(`invalid WebAssembly buffer size ${size}`);
    }
    const ptr = this.#call((w) => w.blood_alloc(size, 16)) >>> 0;
    if (ptr === 0) throw new RangeError(`out of WebAssembly memory for ${size} bytes`);
    this.#release(buf);
    buf.ptr = ptr;
    buf.size = size;
  }

  #release(buf: WasmBuffer): void {
    if (buf.size === 0) return;
    const { ptr, size } = buf;
    buf.ptr = buf.size = 0;
    this.#call((w) => w.blood_free(ptr, size));
  }

  /** Give back buffers that something large has blown up. */
  #shrink(): void {
    for (const buf of [this.#input, this.#output]) {
      if (buf.size <= KEEP_BYTES) continue;
      this.#release(buf);
      this.#reserve(buf, FIRST_BYTES);
    }
  }

  // Memory may move whenever the module runs, so no view of it is ever kept.
  #put(bytes: Uint8Array): void {
    this.#reserve(this.#input, bytes.length);
    new Uint8Array(this.#wasm.memory.buffer).set(bytes, this.#input.ptr);
  }

  #get(length: number): Uint8Array<ArrayBuffer> {
    return new Uint8Array(this.#wasm.memory.buffer).slice(this.#output.ptr, this.#output.ptr + length);
  }

  #count(): bigint {
    return new DataView(this.#wasm.memory.buffer).getBigUint64(this.#cell, true);
  }

  /** Call something that returns a handle or a number through a pointer; undefined if it fails. */
  #fetch(f: (wasm: Exports, out: number) => number): bigint | undefined {
    return this.#call((w) => f(w, this.#cell)) === OK ? this.#count() : undefined;
  }

  openEngine(): bigint {
    const engine = this.#fetch((w, out) => w.bloodgres_engine_open(0, 0, out));
    if (engine === undefined) throw new Error("the database could not be opened");
    return engine;
  }

  loadEngine(image: Uint8Array): bigint {
    const unsupported = unsupportedImageFormatError(image);
    if (unsupported) throw unsupported;
    this.#put(image);
    const engine = this.#fetch((w, out) => w.bloodgres_engine_load_image(this.#input.ptr, image.length, out));
    this.#shrink();
    if (engine === undefined) throw new BloodgresError("the database image is damaged", "XX001");
    return engine;
  }

  closeEngine(engine: bigint): void {
    if (!this.#dead) this.#call((w) => w.bloodgres_engine_close(engine));
  }

  snapshot(engine: bigint): number {
    return Number(this.#fetch((w, out) => w.bloodgres_engine_snapshot(engine, out)));
  }

  freeSnapshot(engine: bigint, snap: number): void {
    if (!this.#dead) this.#call((w) => w.bloodgres_engine_snapshot_free?.(engine, BigInt(snap)) ?? OK);
  }

  branch(engine: bigint, snap: number): bigint | undefined {
    return this.#fetch((w, out) => w.bloodgres_engine_branch(engine, BigInt(snap), out));
  }

  walBytes(engine: bigint): bigint {
    return BigInt.asUintN(64, this.#call((w) => w.bloodgres_engine_wal_bytes(engine)));
  }

  dumpImage(engine: bigint): Uint8Array {
    for (;;) {
      const { ptr, size } = this.#output;
      const status = this.#call((w) => w.bloodgres_engine_dump_image(engine, ptr, size, this.#cell));
      const length = Number(this.#count());
      if (status === BUF_SMALL) {
        this.#reserve(this.#output, length);
        continue;
      }
      if (status !== OK) throw new Error(`the database image could not be made (${status})`);
      const image = this.#get(length);
      this.#shrink();
      return image;
    }
  }

  openSession(engine: bigint): bigint {
    const session = this.#fetch((w, out) => w.bloodgres_session_open(engine, out));
    if (session === undefined) throw new Error("the session could not be opened");
    return session;
  }

  closeSession(session: bigint): void {
    if (!this.#dead) this.#call((w) => w.bloodgres_session_close(session));
  }

  /** Pass `input` to a session, or with `null` give up its wait for a lock, and collect the reply. */
  feed(session: bigint, input: Uint8Array | null): { status: number; output: Uint8Array } {
    let length = 0;
    if (input) {
      this.#put(input);
      length = input.length;
    }
    let cancel = input === null;
    const now = BigInt(Date.now()) * 1_000_000n;
    for (;;) {
      const status = this.#call((w) => {
        w.bloodgres_wasm_set_time_ns(now);
        const { ptr, size } = this.#output;
        return cancel
          ? w.bloodgres_session_cancel(session, ptr, size, this.#cell)
          : w.bloodgres_session_feed(session, this.#input.ptr, length, ptr, size, this.#cell);
      });
      if (status <= 0) throw new Error(`the session does not exist (${status})`);
      const count = Number(this.#count());
      if (status === BUF_SMALL) {
        // The input has been handled; only its reply is still to be fetched. If reserving the
        // output buffer fails now, the caller MUST close the session so stale reply bytes in
        // `tx_buf` can never merge into a subsequent query.
        try {
          this.#reserve(this.#output, count);
        } catch (cause) {
          throw new BloodgresError(
            `out of WebAssembly memory for ${count}-byte reply`,
            "53200",
            undefined,
            "ERROR",
            { cause },
          );
        }
        length = 0;
        cancel = false;
        continue;
      }
      const output = count > 0 ? this.#get(count) : EMPTY;
      this.#shrink();
      return { status, output };
    }
  }
}

// --- Loading the module ---

const DEFAULT_WASM_URL = new URL("../dist/bloodgres.oz.wasm", import.meta.url);

/** Modules compiled so far, by URL. An instance costs far less than compiling. */
const compiled = new Map<string, Promise<WebAssembly.Module>>();

async function compileUrl(url: URL): Promise<WebAssembly.Module> {
  if (url.protocol === "file:") {
    // Node's fetch does not read files. The name is kept from bundlers, which cannot resolve it for
    // a browser.
    const name = "node:fs/promises";
    const fs: { readFile(url: URL): Promise<Uint8Array<ArrayBuffer>> } = await import(name);
    return await WebAssembly.compile(await fs.readFile(url));
  }
  const response = await fetch(url);
  if (!response.ok) throw new Error(`cannot load ${url}: HTTP ${response.status}`);
  return await WebAssembly.compile(await response.arrayBuffer());
}

function loadModule(options: BloodgresOptions): Promise<WebAssembly.Module> {
  if (options.wasmModule) return Promise.resolve(options.wasmModule);
  if (options.wasmBytes) return WebAssembly.compile(options.wasmBytes as Uint8Array<ArrayBuffer>);
  const base = options.wasmUrl === undefined ? import.meta.url : (globalThis.location?.href ?? import.meta.url);
  const url = options.wasmUrl instanceof URL ? options.wasmUrl : new URL(options.wasmUrl ?? DEFAULT_WASM_URL, base);
  let module = compiled.get(url.href);
  if (!module) {
    module = compileUrl(url);
    compiled.set(url.href, module);
    module.catch(() => compiled.delete(url.href));
  }
  return module;
}

// --- Sessions ---

/** Statements a session keeps prepared. */
const MAX_STATEMENTS = 100;
/** Maximum unread notifications buffered per session when no listener is registered. */
const MAX_PENDING_NOTIFICATIONS = 10_000;

function reportListenerError(err: unknown): void {
  const report = (globalThis as { reportError?: (error: unknown) => void }).reportError;
  if (typeof report === "function") {
    report(err);
  } else {
    queueMicrotask(() => {
      throw err;
    });
  }
}

interface Statement {
  name: string;
  paramTypes: number[];
  /** The format to ask for each result column in. */
  formats: (0 | 1)[];
  /** {@link Instance.catalogVersion} when it was prepared. */
  catalogVersion: number;
}

/** Command tags of statements that change no definition of a table or type. */
const PLAIN_COMMAND = /^(?:SELECT|INSERT|UPDATE|DELETE|MERGE|BEGIN|START|COMMIT|ROLLBACK|SAVEPOINT|RELEASE|SET|SHOW|LISTEN|UNLISTEN|NOTIFY)\b/;

/** What a series of messages came to. */
interface Reply {
  fields: FieldInfo[];
  rows: Record<string, unknown>[];
  paramTypes: number[];
  command: string;
}

/**
 * A connection to a database, with a transaction and settings of its own. Sessions of one database
 * see each other's changes when they are committed, as in PostgreSQL.
 */
export class BloodgresSession {
  /** The database this session is connected to. */
  readonly database: string;
  readonly #instance: Instance;
  readonly #handle: bigint;
  readonly #onClose: (session: BloodgresSession) => void;
  readonly #statements: Map<string, Statement> = new Map();
  readonly #listeners: Set<(notification: PgNotification) => void> = new Set();
  readonly #pendingNotifications: PgNotification[] = [];
  #closingListeners: Set<(notification: PgNotification) => void> | undefined;
  #statementCount = 0;
  #state: "new" | "connecting" | "ready" | "closed" = "new";
  /** The reply to {@link execProtocolRaw} was empty because a statement waits for a lock. */
  #waiting = false;
  #partial = false;
  /** The open transaction may have changed tables. */
  #changesCatalog = false;

  /** @internal Use {@link Bloodgres.openSession}. */
  constructor(instance: unknown, handle: bigint, database: string, onClose: (session: BloodgresSession) => void) {
    this.#instance = instance as Instance;
    this.#handle = handle;
    this.database = database;
    this.#onClose = onClose;
  }

  /** @internal Whether this session is closed or terminated. */
  get closed(): boolean {
    return this.#state === "closed";
  }

  /**
   * Send bytes of the PostgreSQL v3.0 wire protocol and return the reply, for drivers and adapters.
   *
   * A connection may begin with a StartupMessage; without one, the session starts itself. Messages
   * may be cut anywhere. If a statement has to wait for a lock the reply is empty: call again with no
   * bytes once the other session is done.
   */
  execProtocolRaw(input: Uint8Array): Uint8Array {
    if (!(input instanceof Uint8Array)) throw new TypeError("execProtocolRaw expects a Uint8Array");
    // Only the messages before a session has started have no tag, and so begin with a zero.
    if (this.#state === "new" && input.length > 0) {
      if (input[0] === 0) this.#state = "connecting";
      else this.#connect();
    }
    const { status, output } = this.#feed(input);
    this.#waiting = status === WOULD_BLOCK;
    this.#partial = status === NEED_MORE;
    this.#instance.catalogVersion++; // whatever that was
    if (this.#state === "connecting" && output[0] === 82) this.#state = "ready"; // 'R', AuthenticationOk
    return output;
  }

  /** Run one or more statements without parameters. Several run as one transaction. */
  exec(sql: string): void {
    this.#connect();
    this.#run(new MessageWriter().query(sql), false);
  }

  /**
   * Run one statement with parameters for `$1`, `$2` and so on, and return its rows.
   * See `decodeValue` in `wire.ts` for how types are converted.
   */
  query<T = Record<string, unknown>>(sql: string, params: readonly unknown[] = []): QueryResult<T> {
    this.#connect();
    const statement = this.#prepare(sql);
    if (params.length !== statement.paramTypes.length) {
      throw new BloodgresError(`the statement takes ${statement.paramTypes.length} parameters, not ${params.length}`, "08P01");
    }
    const encoded = params.map((value, i) => encodeParam(value, statement.paramTypes[i]));
    const messages = new MessageWriter().bind(statement.name, encoded, statement.formats).describe("P", "").execute().sync();
    const { rows, fields, command } = this.#run(messages, true);
    const result: QueryResult<T> = { rows: rows as T[], fields, command };
    const changed = /^(?:INSERT \d+|UPDATE|DELETE|MERGE) (\d+)$/.exec(command);
    if (changed) result.affectedRows = Number(changed[1]);
    return result;
  }

  /**
   * Register a listener for `LISTEN` / `NOTIFY` notifications (`NotificationResponse`, `'A'`)
   * received on this session. Returns an unsubscribe function.
   */
  onNotification(listener: (notification: PgNotification) => void): () => void {
    if (typeof listener !== "function") throw new TypeError("onNotification listener must be a function");
    this.#listeners.add(listener);
    return () => {
      this.#listeners.delete(listener);
      this.#closingListeners?.delete(listener);
    };
  }

  /**
   * Flush pending cross-session notifications by feeding an empty buffer to the WASM engine and
   * return any received `NotificationResponse` (`'A'`) frames. Registered listeners are also
   * notified of newly flushed frames.
   */
  pollNotifications(): PgNotification[] {
    this.#connect();
    const { status, output } = this.#feed(EMPTY);
    const flushed: PgNotification[] = [];
    let error: BloodgresError | undefined;
    for (const { tag, body } of readMessages(output)) {
      if (tag === "A") {
        flushed.push(readNotification(body));
      } else if (tag === "E") {
        error ??= readError(body);
      }
    }
    if (status === TERMINATED) {
      this.#closeAndDeliverFinal(flushed);
      if (error) throw error;
      throw new Error("the session has been terminated");
    }
    const hadListeners = this.#listeners.size > 0;
    if (flushed.length > 0 && hadListeners) {
      this.#deliverNotifications(flushed);
    }
    if (error) {
      if (flushed.length > 0 && !hadListeners) {
        this.#enqueuePendingNotifications(flushed);
      }
      throw error;
    }
    const drained = this.#pendingNotifications.length > 0 ? this.#pendingNotifications.splice(0) : [];
    if (drained.length === 0) return flushed;
    for (let i = 0; i < flushed.length; i++) drained.push(flushed[i]);
    return drained;
  }

  /** Roll back what is not committed and end the session. */
  close(): void {
    if (this.#state === "closed") return;
    this.#state = "closed";
    this.#listeners.clear();
    this.#pendingNotifications.length = 0;
    this.#onClose(this);
    this.#instance.closeSession(this.#handle);
  }

  #enqueuePendingNotifications(notifications: readonly PgNotification[]): void {
    if (notifications.length === 0) return;
    if (notifications.length >= MAX_PENDING_NOTIFICATIONS) {
      this.#pendingNotifications.length = 0;
      for (let i = notifications.length - MAX_PENDING_NOTIFICATIONS; i < notifications.length; i++) {
        this.#pendingNotifications.push(notifications[i]);
      }
      return;
    }
    const overflow = this.#pendingNotifications.length + notifications.length - MAX_PENDING_NOTIFICATIONS;
    if (overflow > 0) this.#pendingNotifications.splice(0, overflow);
    for (let i = 0; i < notifications.length; i++) {
      this.#pendingNotifications.push(notifications[i]);
    }
  }

  #deliverNotifications(notifications: readonly PgNotification[]): void {
    for (let i = 0; i < notifications.length; i++) {
      if (this.closed) break;
      const notification = notifications[i];
      for (const listener of [...this.#listeners]) {
        if (this.closed) break;
        if (!this.#listeners.has(listener)) continue;
        try {
          listener(notification);
        } catch (err) {
          reportListenerError(err);
        }
      }
    }
  }

  #closeAndDeliverFinal(notifications: readonly PgNotification[]): void {
    const finalListeners = notifications.length > 0 && this.#listeners.size > 0
      ? new Set(this.#listeners)
      : undefined;
    this.#closingListeners = finalListeners;
    this.close();
    if (!finalListeners) {
      this.#closingListeners = undefined;
      return;
    }
    try {
      for (let i = 0; i < notifications.length; i++) {
        if (finalListeners.size === 0) break;
        const notification = notifications[i];
        for (const listener of [...finalListeners]) {
          if (!finalListeners.has(listener)) continue;
          try {
            listener(notification);
          } catch (err) {
            reportListenerError(err);
          }
        }
      }
    } finally {
      this.#closingListeners = undefined;
    }
  }

  #feed(input: Uint8Array | null): { status: number; output: Uint8Array } {
    if (this.#state === "closed") throw new Error("the session is closed");
    try {
      return this.#instance.feed(this.#handle, input);
    } catch (err) {
      // Output-buffer OOM after the engine consumed the input leaves an undrained reply in
      // `tx_buf`: close the session cleanly (rolling back uncommitted work) so it can never merge
      // into a subsequent query.
      if (err instanceof BloodgresError && err.code === "53200") this.close();
      throw err;
    }
  }

  #connect(): void {
    if (this.#state === "closed") throw new Error("the session is closed");
    if (this.#state === "connecting") throw new Error("the connection begun with execProtocolRaw has not been completed");
    if (this.#waiting) throw new Error("the statement sent with execProtocolRaw is still waiting for a lock");
    if (this.#partial) throw new Error("an incomplete message sent with execProtocolRaw is still pending");
    if (this.#state === "ready") return;
    this.#state = "ready";
    this.#run(new MessageWriter().startup("postgres", this.database), false);
  }

  #prepare(sql: string): Statement {
    let statement = this.#statements.get(sql);
    // Taken out and put back at the end, so that the one used longest ago comes first.
    this.#statements.delete(sql);
    if (statement?.catalogVersion !== this.#instance.catalogVersion) {
      const name = statement?.name ?? `s${++this.#statementCount}`;
      const catalogVersion = this.#instance.catalogVersion;
      const { paramTypes, fields } = this.#run(new MessageWriter().parse(name, sql).describe("S", name).sync(), false);
      statement = { name, paramTypes, formats: fields.map((f) => resultFormat(f.dataTypeID)), catalogVersion };
    }
    this.#statements.set(sql, statement);
    if (this.#statements.size > MAX_STATEMENTS) {
      const [[oldest, { name }]] = this.#statements;
      this.#statements.delete(oldest);
      this.#run(new MessageWriter().closeStatement(name).sync(), false);
    }
    return statement;
  }

  /**
   * Send messages that end in ReadyForQuery and read the reply, throwing the first error in it.
   */
  #run(messages: MessageWriter, readRows: boolean): Reply {
    let { status, output } = this.#feed(messages.finish());
    // Nobody else can run and give up a lock while this call lasts.
    while (status === WOULD_BLOCK) ({ status, output } = this.#feed(null));
    const reply: Reply = { fields: [], rows: [], paramTypes: [], command: "" };
    const notifications: PgNotification[] = [];
    let error: BloodgresError | undefined;
    let ready = false;
    let copyIn = false;
    for (const { tag, body } of readMessages(output)) {
      switch (tag) {
        case "A":
          notifications.push(readNotification(body));
          break;
        case "T":
          reply.fields = readFields(body);
          break;
        case "D":
          if (readRows) reply.rows.push(readRow(body, reply.fields));
          break;
        case "t":
          reply.paramTypes = readParameterTypes(body);
          break;
        case "C":
          reply.command = readCommandTag(body);
          if (!PLAIN_COMMAND.test(reply.command)) this.#changesCatalog = true;
          break;
        case "G":
          copyIn = true;
          break;
        case "E":
          error ??= readError(body);
          break;
        case "Z":
          ready = true;
          // Others see the changes when the transaction is over, and that counts as one more.
          if (this.#changesCatalog) this.#instance.catalogVersion++;
          if (body[0] === 73) this.#changesCatalog = false; // 'I', idle
          break;
      }
    }
    if (copyIn && !ready && status !== TERMINATED) {
      const failMsg = "COPY FROM STDIN is not supported by exec() or query(); use execProtocolRaw()";
      // During a COPY the server ignores Sync, so that of the extended protocol has to be sent again.
      for (const message of [new MessageWriter().copyFail(failMsg), new MessageWriter().sync()]) {
        if (ready || status === TERMINATED) break;
        const abort = this.#feed(message.finish());
        status = abort.status;
        for (const { tag, body } of readMessages(abort.output)) {
          if (tag === "A") notifications.push(readNotification(body));
          else if (tag === "Z") {
            ready = true;
            if (body[0] === 73) this.#changesCatalog = false;
          }
        }
      }
      error ??= new BloodgresError(failMsg, "0A000");
    }
    if (status === TERMINATED) {
      this.#closeAndDeliverFinal(notifications);
      if (error) throw error;
      throw new Error("the session has been terminated");
    }
    if (notifications.length > 0) {
      if (this.#listeners.size > 0) {
        this.#deliverNotifications(notifications);
      } else {
        this.#enqueuePendingNotifications(notifications);
      }
    }
    if (error) throw error;
    if (!ready) throw new Error("incomplete PostgreSQL wire reply (missing ReadyForQuery)");
    return reply;
  }
}

// --- Databases ---

/**
 * A database as it was at some point, made by {@link Bloodgres.snapshot} for {@link Bloodgres.branch}.
 *
 * {@link free} ends its use, and lets go of the database it belongs to; `using` does it at the end
 * of a block. What the engine keeps for a snapshot is a part of its database: the module has no
 * call to release one of them, so that memory is only given back when the database is closed.
 */
export class BloodgresSnapshot {
  /** The number of the snapshot in its database. */
  readonly id: number;
  #owner: Bloodgres | undefined;

  static {
    // Early versions of Node 18 do not have the symbol.
    if (typeof Symbol.dispose === "symbol") {
      Object.defineProperty(this.prototype, Symbol.dispose, { configurable: true, writable: true, value: this.prototype.free });
    }
  }

  /** @internal Use {@link Bloodgres.snapshot}. */
  constructor(owner: Bloodgres, id: number) {
    this.#owner = owner;
    this.id = id;
  }

  /** Whether {@link free} was called. */
  get freed(): boolean {
    return this.#owner === undefined;
  }

  /** End the use of the snapshot. Branches made from it stay as they are. Can be called again. */
  free(): void {
    const owner = this.#owner;
    if (owner === undefined) return;
    this.#owner = undefined;
    owner.releaseSnapshot(this.id);
  }

  /** The same as {@link free}. */
  dispose(): void {
    this.free();
  }

  /** @internal Whether it can be used with a database. */
  belongsTo(db: Bloodgres): boolean {
    return this.#owner === db;
  }

  /** {@link id}, which is what {@link Bloodgres.snapshot} returned before 0.6.2. */
  valueOf(): number {
    return this.id;
  }

  /** {@link id}. */
  toJSON(): number {
    return this.id;
  }

  /** {@link id} as text. */
  toString(): string {
    return String(this.id);
  }
}

/** What `using` needs. */
interface UsingDisposable {
  /** The same as {@link BloodgresSnapshot.free}. */
  [Symbol.dispose](): void;
}

// Not a member of the class itself, which TypeScript 5.9 would declare twice in mod.d.ts.
export interface BloodgresSnapshot extends UsingDisposable {}

/** A database in memory, and a session connected to it. */
export class Bloodgres {
  readonly #instance: Instance;
  readonly #engine: bigint;
  readonly #database: string;
  readonly #sessions: Set<BloodgresSession> = new Set();
  #main: BloodgresSession;
  #closed = false;

  /** @internal Use {@link Bloodgres.create}. */
  constructor(instance: unknown, engine: bigint, database: string) {
    this.#instance = instance as Instance;
    this.#engine = engine;
    this.#database = database;
    this.#main = this.openSession(database);
  }

  /** Load the engine and create a database, empty or from an image. */
  static async create(options: BloodgresOptions = {}): Promise<Bloodgres> {
    if (options.image !== undefined && !(options.image instanceof Uint8Array)) {
      throw new TypeError("image must be a Uint8Array");
    }
    const instance = await Instance.instantiate(await loadModule(options));
    const engine = options.image ? instance.loadEngine(options.image) : instance.openEngine();
    return new Bloodgres(instance, engine, options.database ?? "postgres");
  }

  /**
   * Create a database from an image made by {@link dumpImage}. Fails with `XX001` if it is
   * damaged, or `0A000` if its format version is newer than supported.
   */
  static fromImage(image: Uint8Array, options: Omit<BloodgresOptions, "image"> = {}): Promise<Bloodgres> {
    if (!(image instanceof Uint8Array)) return Promise.reject(new TypeError("image must be a Uint8Array"));
    return Bloodgres.create({ ...options, image });
  }

  #activeMain(): BloodgresSession {
    this.#check();
    if (this.#main.closed) this.#main = this.openSession(this.#database);
    return this.#main;
  }

  /** The database that queries go to. */
  get database(): string {
    return this.#database;
  }

  /** See {@link BloodgresSession.execProtocolRaw}. */
  execProtocolRaw(input: Uint8Array): Uint8Array {
    return this.#activeMain().execProtocolRaw(input);
  }

  /** See {@link BloodgresSession.exec}. */
  exec(sql: string): void {
    this.#activeMain().exec(sql);
  }

  /** See {@link BloodgresSession.query}. */
  query<T = Record<string, unknown>>(sql: string, params: readonly unknown[] = []): QueryResult<T> {
    return this.#activeMain().query<T>(sql, params);
  }

  /** See {@link BloodgresSession.onNotification}. */
  onNotification(listener: (notification: PgNotification) => void): () => void {
    return this.#activeMain().onNotification(listener);
  }

  /** See {@link BloodgresSession.pollNotifications}. */
  pollNotifications(): PgNotification[] {
    return this.#activeMain().pollNotifications();
  }

  /**
   * Run `fn` in a transaction, which is committed if it returns and rolled back if it throws.
   *
   * Use the session it is given: the transaction has one of its own, so what else happens to the
   * database while `fn` awaits something is not part of it.
   */
  async transaction<T>(fn: (tx: BloodgresSession) => T | Promise<T>): Promise<T> {
    const tx = this.openSession();
    try {
      tx.exec("BEGIN");
      const result = await fn(tx);
      if (tx.query("COMMIT").command !== "COMMIT") {
        throw new BloodgresError("the transaction was rolled back because one of its statements had failed", "25P02");
      }
      return result;
    } finally {
      // This also rolls back whatever has not been committed.
      tx.close();
    }
  }

  /**
   * Open another session. Sessions are independent: each can have a transaction open at the same
   * time as the others.
   */
  openSession(database: string = this.database): BloodgresSession {
    this.#check();
    const handle = this.#instance.openSession(this.#engine);
    const session = new BloodgresSession(this.#instance, handle, database, (s) => this.#sessions.delete(s));
    this.#sessions.add(session);
    return session;
  }

  /**
   * Remember everything committed now, for {@link branch}. Call {@link BloodgresSnapshot.free} when
   * it is no longer needed.
   */
  snapshot(): BloodgresSnapshot {
    this.#check();
    return new BloodgresSnapshot(this, this.#instance.snapshot(this.#engine));
  }

  /** @internal Release a snapshot's memory inside the engine. */
  releaseSnapshot(id: number): void {
    if (!this.#closed) this.#instance.freeSnapshot(this.#engine, id);
  }

  /**
   * An independent copy of the database as it was at a snapshot. It has to be closed on its own, and
   * neither database affects the other. A snapshot can be given by its number as well.
   */
  branch(snapshot: BloodgresSnapshot | number): Bloodgres {
    this.#check();
    let id = snapshot as number;
    if (snapshot instanceof BloodgresSnapshot) {
      if (snapshot.freed) throw new Error(`snapshot ${snapshot.id} has been freed`);
      if (!snapshot.belongsTo(this)) throw new RangeError(`snapshot ${snapshot.id} is of another database`);
      id = snapshot.id;
    }
    const engine = Number.isSafeInteger(id) && id >= 0 ? this.#instance.branch(this.#engine, id) : undefined;
    if (engine === undefined) throw new RangeError(`there is no snapshot ${id}`);
    return new Bloodgres(this.#instance, engine, this.database);
  }

  /**
   * Everything committed, in all databases, as bytes to keep in a file, OPFS or IndexedDB and give to
   * {@link fromImage}. They carry a checksum. Open transactions are left out.
   */
  dumpImage(): Uint8Array {
    this.#check();
    return this.#instance.dumpImage(this.#engine);
  }

  /** Bytes of write-ahead log that all commits so far amount to. */
  walBytesWritten(): bigint {
    this.#check();
    return this.#instance.walBytes(this.#engine);
  }

  /** Close every session and free the database. Branches of it stay. */
  close(): void {
    if (this.#closed) return;
    this.#closed = true;
    for (const session of [...this.#sessions]) session.close();
    this.#instance.closeEngine(this.#engine);
  }

  #check(): void {
    if (this.#closed) throw new Error("the database is closed");
  }
}
