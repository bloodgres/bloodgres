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
import { BloodgresError, type PgNotification } from "./wire.ts";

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
   * If `true`, a corrupt database image (`BloodgresError` with SQLSTATE `XX001`, including an
   * existing 0-byte truncated file) is replaced with a fresh empty database instead of rejecting.
   * Newer format versions (`0A000`) are never reset. Defaults to `false`.
   */
  resetOnCorrupt?: boolean;
}

/** Options for {@link OpfsBloodgres.close}. */
export interface OpfsCloseOptions {
  /** Save a final snapshot image before closing the database. Defaults to `false`. */
  save?: boolean;
}

const RESERVED_TMP_PREFIX = ".bloodgres-tmp-";
const RESERVED_SLOT_PREFIX = ".bloodgres-slot-";

const SLOT_MAGIC = [0x42, 0x47, 0x53, 0x4c, 0x30, 0x30, 0x30, 0x31] as const; // "BGSL0001"
const SLOT_HEADER_BYTES = 20; // 8 (magic) + 8 (generation u64 LE) + 4 (payload length u32 LE)
const SLOT_TRAILER_BYTES = 4; // 4 (crc32c u32 LE)
const SLOT_OVERHEAD_BYTES = SLOT_HEADER_BYTES + SLOT_TRAILER_BYTES;

const CRC32C_TABLE: Uint32Array = (() => {
  const table = new Uint32Array(256);
  for (let i = 0; i < 256; i++) {
    let c = i;
    for (let j = 0; j < 8; j++) {
      c = (c & 1) !== 0 ? (0x82f63b78 ^ (c >>> 1)) : (c >>> 1);
    }
    table[i] = c >>> 0;
  }
  return table;
})();

function crc32c(data: Uint8Array): number {
  let c = 0xffff_ffff;
  for (let i = 0; i < data.byteLength; i++) {
    c = CRC32C_TABLE[(c ^ data[i]) & 0xff] ^ (c >>> 8);
  }
  return (c ^ 0xffff_ffff) >>> 0;
}

interface DecodedSlot {
  generation: bigint;
  payload: Uint8Array;
}

interface SlotScan {
  slotAExists: boolean;
  slotBExists: boolean;
  bestSlot: "a" | "b" | null;
  best: DecodedSlot | null;
}

interface WebLockManagerLike {
  request<T>(
    name: string,
    options: { mode?: "exclusive" | "shared" },
    callback: (lock: unknown) => Promise<T> | T,
  ): Promise<T>;
}

function getWebLocks(): WebLockManagerLike | undefined {
  const nav = (globalThis as { navigator?: { locks?: WebLockManagerLike } }).navigator;
  const locks = nav?.locks;
  return typeof locks?.request === "function" ? locks : undefined;
}

function slotNameA(filename: string): string {
  return `${RESERVED_SLOT_PREFIX}a-${filename}`;
}

function slotNameB(filename: string): string {
  return `${RESERVED_SLOT_PREFIX}b-${filename}`;
}

function randomHex(byteCount: number = 12): string {
  const buf = new Uint8Array(byteCount);
  const cryptoObj = (globalThis as { crypto?: { getRandomValues?: (a: Uint8Array) => Uint8Array } }).crypto;
  if (typeof cryptoObj?.getRandomValues === "function") {
    cryptoObj.getRandomValues(buf);
  } else {
    for (let i = 0; i < buf.length; i++) {
      buf[i] = Math.floor(Math.random() * 256);
    }
  }
  let hex = "";
  for (let i = 0; i < buf.length; i++) {
    hex += buf[i].toString(16).padStart(2, "0");
  }
  return hex;
}

function makeTempFilename(filename: string): string {
  return `${RESERVED_TMP_PREFIX}${randomHex(12)}-${filename}`;
}

function encodeSlotEnvelope(generation: bigint, payload: Uint8Array): Uint8Array<ArrayBuffer> {
  if (payload.byteLength > 0xffff_ffff) {
    throw new RangeError(`OPFS slot payload too large: ${payload.byteLength} bytes`);
  }
  const out = new Uint8Array(SLOT_OVERHEAD_BYTES + payload.byteLength);
  for (let i = 0; i < SLOT_MAGIC.length; i++) {
    out[i] = SLOT_MAGIC[i];
  }
  const view = new DataView(out.buffer);
  view.setBigUint64(8, generation, true);
  view.setUint32(16, payload.byteLength, true);
  out.set(payload, SLOT_HEADER_BYTES);
  const crcAt = SLOT_HEADER_BYTES + payload.byteLength;
  view.setUint32(crcAt, crc32c(out.subarray(0, crcAt)), true);
  return out;
}

function decodeSlotEnvelope(bytes: Uint8Array): DecodedSlot | null {
  if (bytes.byteLength < SLOT_OVERHEAD_BYTES) return null;
  for (let i = 0; i < SLOT_MAGIC.length; i++) {
    if (bytes[i] !== SLOT_MAGIC[i]) return null;
  }
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const generation = view.getBigUint64(8, true);
  if (generation === 0n) return null;
  const payloadLength = view.getUint32(16, true);
  if (bytes.byteLength !== SLOT_OVERHEAD_BYTES + payloadLength) return null;
  const crcAt = SLOT_HEADER_BYTES + payloadLength;
  const expected = view.getUint32(crcAt, true);
  if (crc32c(bytes.subarray(0, crcAt)) !== expected) return null;
  return {
    generation,
    payload: bytes.slice(SLOT_HEADER_BYTES, crcAt),
  };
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
    filename.includes("\0") ||
    filename.startsWith(RESERVED_TMP_PREFIX) ||
    filename.startsWith(RESERVED_SLOT_PREFIX)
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

function copyBytes(bytes: Uint8Array): Uint8Array<ArrayBuffer> {
  const copy = new Uint8Array(bytes.byteLength);
  copy.set(bytes);
  return copy;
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
  } catch (err) {
    try {
      await sync.truncate(0);
    } catch {
      // Best-effort invalidation of the failed temp/slot file.
    }
    throw err;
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

async function truncateSyncHandleIfNonEmpty(handle: OpfsFileHandleLike): Promise<void> {
  const sync = await handle.createSyncAccessHandle!();
  try {
    const size = Number(await sync.getSize());
    if (size > 0) {
      await sync.truncate(0);
      await sync.flush();
    }
  } finally {
    await sync.close();
  }
}

async function readHandle(
  handle: OpfsFileHandleLike,
  mode: OpfsResolvedMode,
  filename: string,
): Promise<Uint8Array> {
  if (mode === "sync") {
    return await readSyncHandle(handle, filename);
  }
  if (typeof handle.getFile !== "function") {
    throw new Error("OPFS file handle does not implement getFile()");
  }
  const file = await handle.getFile();
  return new Uint8Array(await file.arrayBuffer());
}

async function tryReadOptionalFile(
  directory: OpfsDirectoryLike,
  name: string,
  mode: OpfsResolvedMode,
): Promise<{ exists: boolean; bytes: Uint8Array }> {
  let handle: OpfsFileHandleLike;
  try {
    handle = await directory.getFileHandle(name, { create: false });
  } catch (err) {
    if (isNotFoundError(err)) return { exists: false, bytes: new Uint8Array(0) };
    throw err;
  }
  const bytes = await readHandle(handle, mode, name);
  return { exists: true, bytes };
}

async function scanSlots(
  directory: OpfsDirectoryLike,
  filename: string,
  mode: OpfsResolvedMode,
): Promise<SlotScan> {
  const aRes = await tryReadOptionalFile(directory, slotNameA(filename), mode);
  const bRes = await tryReadOptionalFile(directory, slotNameB(filename), mode);
  const slotA = aRes.exists ? decodeSlotEnvelope(aRes.bytes) : null;
  const slotB = bRes.exists ? decodeSlotEnvelope(bRes.bytes) : null;
  let bestSlot: "a" | "b" | null = null;
  let best: DecodedSlot | null = null;
  if (slotA && slotB) {
    if (slotB.generation >= slotA.generation) {
      bestSlot = "b";
      best = slotB;
    } else {
      bestSlot = "a";
      best = slotA;
    }
  } else if (slotA) {
    bestSlot = "a";
    best = slotA;
  } else if (slotB) {
    bestSlot = "b";
    best = slotB;
  }
  return {
    slotAExists: aRes.exists,
    slotBExists: bRes.exists,
    bestSlot,
    best,
  };
}

async function fileExists(directory: OpfsDirectoryLike, name: string): Promise<boolean> {
  try {
    await directory.getFileHandle(name, { create: false });
    return true;
  } catch (err) {
    if (isNotFoundError(err)) return false;
    throw err;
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
  let slotsExist = false;
  try {
    handle = await directory.getFileHandle(filename, { create: false });
  } catch (err) {
    if (!isNotFoundError(err)) throw err;
    const slotAExists = await fileExists(directory, slotNameA(filename));
    const slotBExists = await fileExists(directory, slotNameB(filename));
    slotsExist = slotAExists || slotBExists;
    handle = await directory.getFileHandle(filename, { create: true });
    created = !slotsExist;
  }
  const mode = detectMode(handle, options.mode ?? "auto");
  return {
    persistence: new OpfsPersistence(directory, handle, filename, mode, !created, slotsExist),
    created,
  };
}

/**
 * Low-level OPFS persistence adapter for a single snapshot file.
 *
 * Serializes concurrent reads and writes (within this instance and across tabs/instances via Web
 * Locks when `navigator.locks` is available) so overlapping calls never interleave or corrupt the
 * stored file, and uses atomic swap (private temp file + `move()` when available on Worker sync
 * handles, dual-slot A/B checksummed envelopes when `move()` is unavailable, or spec-atomic
 * `createWritable()` on the main thread).
 */
export class OpfsPersistence {
  /** File name within the OPFS directory. */
  readonly filename: string;
  /** Active OPFS I/O backend (`"sync"` or `"writable"`). */
  readonly mode: OpfsResolvedMode;
  readonly #directory: OpfsDirectoryLike;
  #handle: OpfsFileHandleLike;
  #primaryMayHaveLegacyData: boolean;
  #slotsMayExist: boolean;
  #ioChain: Promise<void> = Promise.resolve();

  /** @internal Use {@link OpfsPersistence.open}. */
  constructor(
    directory: OpfsDirectoryLike,
    handle: OpfsFileHandleLike,
    filename: string,
    mode: OpfsResolvedMode,
    primaryMayHaveLegacyData: boolean = true,
    slotsMayExist: boolean = false,
  ) {
    this.#directory = directory;
    this.#handle = handle;
    this.filename = filename;
    this.mode = mode;
    this.#primaryMayHaveLegacyData = primaryMayHaveLegacyData;
    this.#slotsMayExist = slotsMayExist;
  }

  /** Open (or create) an OPFS file and detect its supported I/O mode. */
  static async open(filename: string, options: OpfsPersistenceOptions = {}): Promise<OpfsPersistence> {
    const { persistence } = await openPersistence(filename, options);
    return persistence;
  }

  /** Read the entire file as a `Uint8Array` (empty if 0 bytes). */
  read(): Promise<Uint8Array> {
    return this.#enqueue(() => this.#withLock(async (): Promise<Uint8Array> => {
      const scan = await scanSlots(this.#directory, this.filename, this.mode);
      if (scan.slotAExists || scan.slotBExists) {
        this.#slotsMayExist = true;
      }
      if (scan.best) {
        return scan.best.payload;
      }
      const primary = await readHandle(this.#handle, this.mode, this.filename);
      if (primary.byteLength > 0) {
        return primary;
      }
      if (scan.slotAExists || scan.slotBExists) {
        throw new BloodgresError("OPFS persistence slot files are corrupted", "XX001");
      }
      return primary;
    }));
  }

  /**
   * Persist `bytes` atomically and return the number of bytes written.
   * The input buffer is copied synchronously before queueing, and concurrent calls are serialized
   * in FIFO order (and across tabs/instances via Web Locks when available).
   */
  write(bytes: Uint8Array): Promise<number> {
    if (!(bytes instanceof Uint8Array)) {
      return Promise.reject(new TypeError("bytes must be a Uint8Array"));
    }
    const payload = copyBytes(bytes);
    return this.#enqueue(() => this.#withLock(async (): Promise<number> => {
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
        await this.#cleanupSlotsIfNeeded();
        return payload.byteLength;
      }

      // Worker sync path: prefer unguessable private temp file + atomic `move()` when supported.
      if (typeof this.#handle.move === "function") {
        const tmpName = makeTempFilename(this.filename);
        const tmpHandle = await this.#directory.getFileHandle(tmpName, { create: true });
        if (typeof tmpHandle.createSyncAccessHandle === "function" && typeof tmpHandle.move === "function") {
          try {
            await writeSyncHandle(tmpHandle, payload);
            await tmpHandle.move(this.filename);
            this.#handle = await this.#directory.getFileHandle(this.filename, { create: true });
            await this.#cleanupSlotsIfNeeded();
            return payload.byteLength;
          } catch (err) {
            if (typeof this.#directory.removeEntry === "function") {
              await this.#directory.removeEntry(tmpName).catch(() => undefined);
            }
            throw err;
          }
        }
        if (typeof this.#directory.removeEntry === "function") {
          await this.#directory.removeEntry(tmpName).catch(() => undefined);
        }
      }

      // Worker sync path without `move()`: dual-slot (A/B) atomic persistence so a mid-write
      // failure or QuotaExceededError never destroys the last committed database.
      const scan = await scanSlots(this.#directory, this.filename, "sync");
      const nextGen = (scan.best ? scan.best.generation : 0n) + 1n;
      const targetName = scan.bestSlot === "a" ? slotNameB(this.filename) : slotNameA(this.filename);
      const envelope = encodeSlotEnvelope(nextGen, payload);
      const targetHandle = await this.#directory.getFileHandle(targetName, { create: true });
      try {
        await writeSyncHandle(targetHandle, envelope);
      } catch (err) {
        if (typeof this.#directory.removeEntry === "function") {
          await this.#directory.removeEntry(targetName).catch(() => undefined);
        }
        throw err;
      }
      this.#slotsMayExist = true;
      if (this.#primaryMayHaveLegacyData) {
        await truncateSyncHandleIfNonEmpty(this.#handle);
        this.#primaryMayHaveLegacyData = false;
      }
      return payload.byteLength;
    }));
  }

  /** Remove the underlying file (and any companion slot files) from the OPFS directory if `removeEntry` is supported. */
  remove(): Promise<void> {
    return this.#enqueue(() => this.#withLock(async (): Promise<void> => {
      if (typeof this.#directory.removeEntry !== "function") {
        throw new Error("OPFS directory handle does not implement removeEntry()");
      }
      await this.#directory.removeEntry(slotNameA(this.filename)).catch((err) => {
        if (!isNotFoundError(err)) throw err;
      });
      await this.#directory.removeEntry(slotNameB(this.filename)).catch((err) => {
        if (!isNotFoundError(err)) throw err;
      });
      this.#slotsMayExist = false;
      await this.#directory.removeEntry(this.filename);
    }));
  }

  async #cleanupSlotsIfNeeded(): Promise<void> {
    if (!this.#slotsMayExist || typeof this.#directory.removeEntry !== "function") return;
    await this.#directory.removeEntry(slotNameA(this.filename)).catch(() => undefined);
    await this.#directory.removeEntry(slotNameB(this.filename)).catch(() => undefined);
    this.#slotsMayExist = false;
  }

  #withLock<T>(fn: () => Promise<T>): Promise<T> {
    const locks = getWebLocks();
    if (!locks) return fn();
    return locks.request(`bloodgres:opfs:${this.filename}`, { mode: "exclusive" }, () => fn());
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
  #closeSaving = false;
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
   * - If the file did not previously exist, creates a fresh database with {@link Bloodgres.create}.
   * - If the file exists and is non-empty, loads it with {@link Bloodgres.fromImage}.
   * - If the file already exists and is 0 bytes or corrupt (SQLSTATE `XX001`), rejects with
   *   {@link BloodgresError} without modifying the file unless `options.resetOnCorrupt` is `true`.
   * - If the file was written by a newer format version (SQLSTATE `0A000`), always rejects without
   *   modifying the file, even when `options.resetOnCorrupt` is `true`.
   */
  static async open(filename: string, options: OpfsOptions = {}): Promise<OpfsBloodgres> {
    const { persistence, created } = await openPersistence(filename, {
      directory: options.directory,
      mode: options.mode,
    });
    const dbOptions = resolveBloodgresOptions(options);

    if (created) {
      try {
        const db = await Bloodgres.create(dbOptions);
        return new OpfsBloodgres(db, persistence, false, false);
      } catch (err) {
        await persistence.remove().catch(() => undefined);
        throw err;
      }
    }

    try {
      const bytes = await persistence.read();
      if (bytes.byteLength === 0) {
        throw new BloodgresError(
          `the OPFS database file "${filename}" is empty (0 bytes) and may have been truncated`,
          "XX001",
        );
      }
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

  /** See {@link Bloodgres.onNotification}. */
  onNotification(listener: (notification: PgNotification) => void): () => void {
    this.#checkOpen();
    return this.db.onNotification(listener);
  }

  /** See {@link Bloodgres.pollNotifications}. */
  pollNotifications(): PgNotification[] {
    this.#checkOpen();
    return this.db.pollNotifications();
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
   *
   * If `options.save` is `true` and the save fails, the database remains open so the caller can
   * retry `save()`, call `dumpImage()`, or call `close({ save: false })`. Calling
   * `close({ save: true })` after an earlier `close()` rejects instead of silently skipping the
   * save.
   */
  close(options: OpfsCloseOptions = {}): Promise<void> {
    const save = options.save === true;
    if (this.#closed) {
      if (save) {
        return Promise.reject(new Error("the OPFS database is closed"));
      }
      return Promise.resolve();
    }
    if (this.#closePromise) {
      if (save && !this.#closeSaving) {
        return Promise.reject(new Error("the OPFS database is closed"));
      }
      return this.#closePromise;
    }
    this.#closing = true;
    this.#closeSaving = save;
    this.#closePromise = (async (): Promise<void> => {
      if (save) {
        try {
          await this.#enqueueSave();
        } catch (err) {
          this.#closing = false;
          this.#closeSaving = false;
          this.#closePromise = undefined;
          throw err;
        }
      } else {
        await this.#saveChain;
      }
      this.#closed = true;
      this.#closing = false;
      this.db.close();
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
