/**
 * Browser Origin Private File System (OPFS) persistence adapter for Bloodgres.
 *
 * Supports both the Dedicated Worker synchronous path (`FileSystemSyncAccessHandle`) and the
 * main-thread async path (`FileSystemFileHandle.createWritable()`), using narrow structural types
 * so TypeScript compiles cleanly on Node, Deno and browser targets without DOM lib globals.
 *
 * ```ts
 * import { openOpfs } from "@bloodgres/bloodgres";
 *
 * const opfs = await openOpfs("app.bloodgres");
 * opfs.exec("CREATE TABLE IF NOT EXISTS notes (id BIGSERIAL PRIMARY KEY, body TEXT)");
 * opfs.query("INSERT INTO notes (body) VALUES ($1)", ["hello"]);
 * await opfs.save();
 * await opfs.close();
 * ```
 *
 * @module
 */

import {
  Bloodgres,
  type BloodgresOptions,
  type BloodgresSession,
  type QueryResult,
} from "./mod.ts";
import { BloodgresError } from "./wire.ts";

/** Narrow structural subset of a browser `File` / `Blob`. */
export interface OpfsFileLike {
  readonly size?: number;
  arrayBuffer(): Promise<ArrayBuffer>;
}

/** Narrow structural subset of `FileSystemWritableFileStream`. */
export interface OpfsWritableStreamLike {
  write(data: Uint8Array<ArrayBuffer>): Promise<void>;
  close(): Promise<void>;
  abort?(reason?: unknown): Promise<void>;
}

/** Options accepted by `FileSystemSyncAccessHandle.read` and `write`. */
export interface OpfsReadWriteOptions {
  at?: number;
}

/** Narrow structural subset of Worker `FileSystemSyncAccessHandle`. */
export interface OpfsSyncAccessHandleLike {
  getSize(): number | Promise<number>;
  read(buffer: Uint8Array, options?: OpfsReadWriteOptions): number | Promise<number>;
  write(buffer: Uint8Array, options?: OpfsReadWriteOptions): number | Promise<number>;
  truncate(newSize: number): void | Promise<void>;
  flush(): void | Promise<void>;
  close(): void | Promise<void>;
}

/** Narrow structural subset of `FileSystemFileHandle`. */
export interface OpfsFileHandleLike {
  readonly name?: string;
  getFile?(): Promise<OpfsFileLike>;
  createWritable?(options?: { keepExistingData?: boolean }): Promise<OpfsWritableStreamLike>;
  createSyncAccessHandle?(): Promise<OpfsSyncAccessHandleLike>;
  /** Atomic in-directory rename (supported in Chromium OPFS). */
  move?(newName: string): Promise<void>;
}

/** Narrow structural subset of `FileSystemDirectoryHandle`. */
export interface OpfsDirectoryLike {
  getFileHandle(name: string, options?: { create?: boolean }): Promise<OpfsFileHandleLike>;
  removeEntry?(name: string, options?: { recursive?: boolean }): Promise<void>;
}

/** Requested OPFS write strategy. */
export type OpfsMode = "auto" | "sync" | "writable";

/** Concrete OPFS write strategy selected for a file handle. */
export type OpfsResolvedMode = "sync" | "writable";

/** Shorthand for passing WebAssembly module loading options to {@link openOpfs}. */
export type OpfsWasmOption =
  | Pick<BloodgresOptions, "wasmUrl" | "wasmBytes" | "wasmModule">
  | URL
  | string
  | Uint8Array
  | WebAssembly.Module;

/** Options for {@link OpfsPersistence.open}. */
export interface OpfsPersistenceOptions {
  /** Target OPFS directory. Defaults to `await navigator.storage.getDirectory()`. */
  directory?: OpfsDirectoryLike;
  /**
   * Which OPFS write backend to use:
   * - `"auto"` (default): uses `createSyncAccessHandle` when available, otherwise `createWritable`.
   * - `"sync"`: requires `FileSystemSyncAccessHandle`.
   * - `"writable"`: requires `FileSystemWritableFileStream`.
   */
  mode?: OpfsMode;
}

/** Options for {@link openOpfs} and {@link OpfsBloodgres.open}. */
export interface OpfsOptions extends Omit<BloodgresOptions, "image">, OpfsPersistenceOptions {
  /** Shorthand for WebAssembly loading options (merged with `wasmUrl`, `wasmBytes`, `wasmModule`). */
  wasm?: OpfsWasmOption;
  /**
   * If `true`, a corrupt database image (`BloodgresError` with SQLSTATE `XX001`) is replaced with
   * a fresh empty database instead of rejecting. Defaults to `false`.
   */
  resetOnCorrupt?: boolean;
}

/** Options for {@link OpfsBloodgres.close}. */
export interface OpfsCloseOptions {
  /** Save a final snapshot image before closing the database. Defaults to `false`. */
  save?: boolean;
}

function validateFilename(filename: string): void {
  if (typeof filename !== "string" || filename.length === 0) {
    throw new TypeError("OPFS filename must be a non-empty string");
  }
  if (
    filename === "." ||
    filename === ".." ||
    filename.includes("/") ||
    filename.includes("\\") ||
    filename.includes("\0")
  ) {
    throw new TypeError(`invalid OPFS filename: ${JSON.stringify(filename)}`);
  }
}

function isNotFoundError(err: unknown): boolean {
  if (typeof err !== "object" || err === null) return false;
  const e = err as { name?: unknown; code?: unknown };
  return e.name === "NotFoundError" || e.code === "ENOENT";
}

function detectMode(handle: OpfsFileHandleLike, requested: OpfsMode): OpfsResolvedMode {
  const hasSync = typeof handle.createSyncAccessHandle === "function";
  const hasWritable = typeof handle.createWritable === "function";
  if (requested === "sync") {
    if (!hasSync) {
      throw new Error("OPFS sync mode requested, but file handle does not implement createSyncAccessHandle()");
    }
    return "sync";
  }
  if (requested === "writable") {
    if (!hasWritable) {
      throw new Error("OPFS writable mode requested, but file handle does not implement createWritable()");
    }
    return "writable";
  }
  if (hasSync) return "sync";
  if (hasWritable) return "writable";
  throw new Error("OPFS file handle implements neither createSyncAccessHandle() nor createWritable()");
}

async function defaultOpfsDirectory(): Promise<OpfsDirectoryLike> {
  const nav = (globalThis as {
    navigator?: { storage?: { getDirectory?: () => Promise<OpfsDirectoryLike> } };
  }).navigator;
  const getDirectory = nav?.storage?.getDirectory;
  if (typeof getDirectory !== "function") {
    throw new Error(
      "OPFS is unavailable in this environment (navigator.storage.getDirectory is missing); pass options.directory to supply a custom OpfsDirectoryLike",
    );
  }
  return await getDirectory.call(nav!.storage);
}

function toArrayBufferBytes(bytes: Uint8Array): Uint8Array<ArrayBuffer> {
  if (bytes.buffer instanceof ArrayBuffer) {
    return bytes as Uint8Array<ArrayBuffer>;
  }
  return new Uint8Array(bytes);
}

function resolveBloodgresOptions(options: OpfsOptions): Omit<BloodgresOptions, "image"> {
  const out: Omit<BloodgresOptions, "image"> = {};
  const wasm = options.wasm;
  if (wasm !== undefined) {
    if (typeof wasm === "string" || wasm instanceof URL) {
      out.wasmUrl = wasm;
    } else if (wasm instanceof Uint8Array) {
      out.wasmBytes = wasm;
    } else if (wasm instanceof WebAssembly.Module) {
      out.wasmModule = wasm;
    } else {
      if (wasm.wasmUrl !== undefined) out.wasmUrl = wasm.wasmUrl;
      if (wasm.wasmBytes !== undefined) out.wasmBytes = wasm.wasmBytes;
      if (wasm.wasmModule !== undefined) out.wasmModule = wasm.wasmModule;
    }
  }
  if (options.wasmUrl !== undefined) out.wasmUrl = options.wasmUrl;
  if (options.wasmBytes !== undefined) out.wasmBytes = options.wasmBytes;
  if (options.wasmModule !== undefined) out.wasmModule = options.wasmModule;
  if (options.database !== undefined) out.database = options.database;
  return out;
}

async function writeSyncHandle(handle: OpfsFileHandleLike, bytes: Uint8Array<ArrayBuffer>): Promise<void> {
  const sync = await handle.createSyncAccessHandle!();
  try {
    await sync.truncate(0);
    let at = 0;
    while (at < bytes.byteLength) {
      const written = Number(await sync.write(bytes.subarray(at), { at }));
      if (!Number.isFinite(written) || written <= 0) {
        throw new Error(`OPFS sync write made no progress at byte ${at} of ${bytes.byteLength}`);
      }
      at += written;
    }
    await sync.flush();
  } finally {
    await sync.close();
  }
}

async function readSyncHandle(handle: OpfsFileHandleLike, filename: string): Promise<Uint8Array> {
  const sync = await handle.createSyncAccessHandle!();
  try {
    const size = Number(await sync.getSize());
    if (size === 0) return new Uint8Array(0);
    const out = new Uint8Array(size);
    let at = 0;
    while (at < size) {
      const read = Number(await sync.read(out.subarray(at), { at }));
      if (!Number.isFinite(read) || read <= 0) {
        throw new Error(`unexpected EOF reading OPFS file "${filename}" at byte ${at} of ${size}`);
      }
      at += read;
    }
    return out;
  } finally {
    await sync.close();
  }
}

async function openPersistence(
  filename: string,
  options: OpfsPersistenceOptions = {},
): Promise<{ persistence: OpfsPersistence; created: boolean }> {
  validateFilename(filename);
  const directory = options.directory ?? await defaultOpfsDirectory();
  let handle: OpfsFileHandleLike;
  let created = false;
  try {
    handle = await directory.getFileHandle(filename, { create: false });
  } catch (err) {
    if (!isNotFoundError(err)) throw err;
    handle = await directory.getFileHandle(filename, { create: true });
    created = true;
  }
  const mode = detectMode(handle, options.mode ?? "auto");
  return { persistence: new OpfsPersistence(directory, handle, filename, mode), created };
}

/**
 * Low-level OPFS persistence adapter for a single snapshot file.
 *
 * Serializes concurrent reads and writes so overlapping calls never interleave or corrupt the
 * stored file, and uses atomic swap (`<name>.tmp` + `move()` when available on Worker sync
 * handles, or spec-atomic `createWritable()` on the main thread).
 */
export class OpfsPersistence {
  /** File name within the OPFS directory. */
  readonly filename: string;
  /** Active OPFS I/O backend (`"sync"` or `"writable"`). */
  readonly mode: OpfsResolvedMode;
  readonly #directory: OpfsDirectoryLike;
  #handle: OpfsFileHandleLike;
  #ioChain: Promise<void> = Promise.resolve();

  /** @internal Use {@link OpfsPersistence.open}. */
  constructor(
    directory: OpfsDirectoryLike,
    handle: OpfsFileHandleLike,
    filename: string,
    mode: OpfsResolvedMode,
  ) {
    this.#directory = directory;
    this.#handle = handle;
    this.filename = filename;
    this.mode = mode;
  }

  /** Open (or create) an OPFS file and detect its supported I/O mode. */
  static async open(filename: string, options: OpfsPersistenceOptions = {}): Promise<OpfsPersistence> {
    const { persistence } = await openPersistence(filename, options);
    return persistence;
  }

  /** Read the entire file as a `Uint8Array` (empty if 0 bytes). */
  read(): Promise<Uint8Array> {
    return this.#enqueue(async (): Promise<Uint8Array> => {
      if (this.mode === "sync") {
        return await readSyncHandle(this.#handle, this.filename);
      }
      if (typeof this.#handle.getFile !== "function") {
        throw new Error("OPFS file handle does not implement getFile()");
      }
      const file = await this.#handle.getFile();
      return new Uint8Array(await file.arrayBuffer());
    });
  }

  /**
   * Persist `bytes` atomically and return the number of bytes written.
   * Concurrent calls are serialized in FIFO order.
   */
  write(bytes: Uint8Array): Promise<number> {
    if (!(bytes instanceof Uint8Array)) {
      return Promise.reject(new TypeError("bytes must be a Uint8Array"));
    }
    const payload = toArrayBufferBytes(bytes);
    return this.#enqueue(async (): Promise<number> => {
      if (this.mode === "writable") {
        const writable = await this.#handle.createWritable!();
        try {
          await writable.write(payload);
          await writable.close();
        } catch (err) {
          if (typeof writable.abort === "function") {
            await writable.abort(err).catch(() => undefined);
          }
          throw err;
        }
        return payload.byteLength;
      }

      // Worker sync path: prefer `<name>.tmp` + atomic `move()` when supported.
      if (typeof this.#handle.move === "function") {
        const tmpName = `${this.filename}.tmp`;
        const tmpHandle = await this.#directory.getFileHandle(tmpName, { create: true });
        if (typeof tmpHandle.createSyncAccessHandle === "function" && typeof tmpHandle.move === "function") {
          try {
            await writeSyncHandle(tmpHandle, payload);
            await tmpHandle.move(this.filename);
            this.#handle = await this.#directory.getFileHandle(this.filename, { create: true });
            return payload.byteLength;
          } catch (err) {
            if (typeof this.#directory.removeEntry === "function") {
              await this.#directory.removeEntry(tmpName).catch(() => undefined);
            }
            throw err;
          }
        }
      }

      await writeSyncHandle(this.#handle, payload);
      return payload.byteLength;
    });
  }

  /** Remove the underlying file from the OPFS directory if `removeEntry` is supported. */
  remove(): Promise<void> {
    return this.#enqueue(async (): Promise<void> => {
      if (typeof this.#directory.removeEntry !== "function") {
        throw new Error("OPFS directory handle does not implement removeEntry()");
      }
      await this.#directory.removeEntry(this.filename);
    });
  }

  #enqueue<T>(fn: () => Promise<T>): Promise<T> {
    const task = this.#ioChain.then(fn);
    this.#ioChain = task.then(() => undefined, () => undefined);
    return task;
  }
}

/**
 * A {@link Bloodgres} database paired with an {@link OpfsPersistence} file handle.
 *
 * Query methods delegate directly to {@link db}; call {@link save} to snapshot and persist all
 * committed changes, and {@link close} when finished.
 */
export class OpfsBloodgres {
  /** The underlying in-memory Bloodgres database instance. */
  readonly db: Bloodgres;
  /** The OPFS persistence adapter backing this database. */
  readonly persistence: OpfsPersistence;
  /** File name in OPFS. */
  readonly filename: string;
  /** Selected OPFS I/O backend (`"sync"` or `"writable"`). */
  readonly mode: OpfsResolvedMode;
  /** `true` if loaded from an existing non-empty OPFS image. */
  readonly restored: boolean;
  /** `true` if a corrupt image was replaced because `resetOnCorrupt: true` was set. */
  readonly resetCorrupt: boolean;
  #saveChain: Promise<void> = Promise.resolve();
  #closing = false;
  #closed = false;
  #closePromise: Promise<void> | undefined;

  /** @internal Use {@link openOpfs} or {@link OpfsBloodgres.open}. */
  constructor(
    db: Bloodgres,
    persistence: OpfsPersistence,
    restored: boolean,
    resetCorrupt: boolean,
  ) {
    this.db = db;
    this.persistence = persistence;
    this.filename = persistence.filename;
    this.mode = persistence.mode;
    this.restored = restored;
    this.resetCorrupt = resetCorrupt;
  }

  /**
   * Open a Bloodgres database backed by an OPFS file.
   *
   * - If the file exists and is non-empty, loads it with {@link Bloodgres.fromImage}.
   * - If the file is missing or empty, creates a fresh database with {@link Bloodgres.create}.
   * - If the file is corrupt (SQLSTATE `XX001`), rejects with {@link BloodgresError} without
   *   modifying the file unless `options.resetOnCorrupt` is `true`.
   */
  static async open(filename: string, options: OpfsOptions = {}): Promise<OpfsBloodgres> {
    const { persistence, created } = await openPersistence(filename, {
      directory: options.directory,
      mode: options.mode,
    });
    const dbOptions = resolveBloodgresOptions(options);
    const bytes = created ? new Uint8Array(0) : await persistence.read();

    if (bytes.byteLength === 0) {
      try {
        const db = await Bloodgres.create(dbOptions);
        return new OpfsBloodgres(db, persistence, false, false);
      } catch (err) {
        if (created) await persistence.remove().catch(() => undefined);
        throw err;
      }
    }

    try {
      const db = await Bloodgres.fromImage(bytes, dbOptions);
      return new OpfsBloodgres(db, persistence, true, false);
    } catch (err) {
      if (err instanceof BloodgresError && err.code === "XX001" && options.resetOnCorrupt === true) {
        const db = await Bloodgres.create(dbOptions);
        try {
          await persistence.write(db.dumpImage());
        } catch (writeErr) {
          db.close();
          throw writeErr;
        }
        return new OpfsBloodgres(db, persistence, false, true);
      }
      throw err;
    }
  }

  /** Whether {@link close} has completed. */
  get closed(): boolean {
    return this.#closed;
  }

  /** The default database name. */
  get database(): string {
    return this.db.database;
  }

  /** See {@link Bloodgres.execProtocolRaw}. */
  execProtocolRaw(input: Uint8Array): Uint8Array {
    this.#checkOpen();
    return this.db.execProtocolRaw(input);
  }

  /** See {@link Bloodgres.exec}. */
  exec(sql: string): void {
    this.#checkOpen();
    this.db.exec(sql);
  }

  /** See {@link Bloodgres.query}. */
  query<T = Record<string, unknown>>(sql: string, params: readonly unknown[] = []): QueryResult<T> {
    this.#checkOpen();
    return this.db.query<T>(sql, params);
  }

  /** See {@link Bloodgres.transaction}. */
  transaction<T>(fn: (tx: BloodgresSession) => T | Promise<T>): Promise<T> {
    this.#checkOpen();
    return this.db.transaction(fn);
  }

  /** See {@link Bloodgres.openSession}. */
  openSession(database?: string): BloodgresSession {
    this.#checkOpen();
    return this.db.openSession(database);
  }

  /** See {@link Bloodgres.snapshot}. */
  snapshot(): number {
    this.#checkOpen();
    return this.db.snapshot();
  }

  /** See {@link Bloodgres.branch}. */
  branch(snapshot: number): Bloodgres {
    this.#checkOpen();
    return this.db.branch(snapshot);
  }

  /** See {@link Bloodgres.dumpImage}. */
  dumpImage(): Uint8Array {
    this.#checkOpen();
    return this.db.dumpImage();
  }

  /** See {@link Bloodgres.walBytesWritten}. */
  walBytesWritten(): bigint {
    this.#checkOpen();
    return this.db.walBytesWritten();
  }

  /**
   * Dump all committed state via {@link Bloodgres.dumpImage} and persist it to OPFS.
   *
   * Concurrent calls are serialized so two saves never interleave or overwrite newer data with
   * older bytes. Returns the number of bytes written.
   */
  save(): Promise<number> {
    if (this.#closing || this.#closed) {
      return Promise.reject(new Error("the OPFS database is closed"));
    }
    return this.#enqueueSave();
  }

  /**
   * Wait for any in-flight saves (optionally performing a final {@link save} when
   * `options.save` is `true`) and close the underlying {@link Bloodgres} database.
   */
  close(options: OpfsCloseOptions = {}): Promise<void> {
    if (this.#closePromise) return this.#closePromise;
    this.#closing = true;
    const pending = options.save ? this.#enqueueSave() : this.#saveChain;
    this.#closePromise = (async (): Promise<void> => {
      try {
        await pending;
      } finally {
        this.#closed = true;
        this.db.close();
      }
    })();
    return this.#closePromise;
  }

  #enqueueSave(): Promise<number> {
    const task = this.#saveChain.then(async (): Promise<number> => {
      const image = this.db.dumpImage();
      return await this.persistence.write(image);
    });
    this.#saveChain = task.then(() => undefined, () => undefined);
    return task;
  }

  #checkOpen(): void {
    if (this.#closing || this.#closed) {
      throw new Error("the OPFS database is closed");
    }
  }
}

/**
 * Open a {@link Bloodgres} database backed by a file in the browser's Origin Private File System
 * (OPFS).
 */
export function openOpfs(filename: string, options: OpfsOptions = {}): Promise<OpfsBloodgres> {
  return OpfsBloodgres.open(filename, options);
}
