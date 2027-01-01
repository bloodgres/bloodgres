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
import { Bloodgres, type BloodgresOptions, type BloodgresSession, type BloodgresSnapshot, type QueryResult } from "./mod.js";
import { type PgNotification } from "./wire.js";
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
    createWritable?(options?: {
        keepExistingData?: boolean;
    }): Promise<OpfsWritableStreamLike>;
    createSyncAccessHandle?(): Promise<OpfsSyncAccessHandleLike>;
    /** Atomic in-directory rename (supported in Chromium OPFS). */
    move?(newName: string): Promise<void>;
}
/** Narrow structural subset of `FileSystemDirectoryHandle`. */
export interface OpfsDirectoryLike {
    getFileHandle(name: string, options?: {
        create?: boolean;
    }): Promise<OpfsFileHandleLike>;
    removeEntry?(name: string, options?: {
        recursive?: boolean;
    }): Promise<void>;
}
/** Requested OPFS write strategy. */
export type OpfsMode = "auto" | "sync" | "writable";
/** Concrete OPFS write strategy selected for a file handle. */
export type OpfsResolvedMode = "sync" | "writable";
/** Shorthand for passing WebAssembly module loading options to {@link openOpfs}. */
export type OpfsWasmOption = Pick<BloodgresOptions, "wasmUrl" | "wasmBytes" | "wasmModule"> | URL | string | Uint8Array | WebAssembly.Module;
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
/**
 * Low-level OPFS persistence adapter for a single snapshot file.
 *
 * Serializes concurrent reads and writes (within this instance and across tabs/instances via Web
 * Locks when `navigator.locks` is available) so overlapping calls never interleave or corrupt the
 * stored file.
 *
 * An image is stored in the file itself when it can be replaced atomically: with a private temp
 * file and `move()` on Worker sync handles, or with the swap `createWritable()` does on the main
 * thread. Otherwise it is stored in one of two checksummed slot files, written in turn, of which
 * the one with the higher generation counts. A valid slot always takes precedence over the file, so
 * as long as there are any (or the file could be left empty by a first save that is cut short), a
 * write commits to a slot first, and only then updates the file and removes the slots, the newest
 * one last. Whatever step fails or is cut short, the database is the old one or the new one.
 */
export declare class OpfsPersistence {
    #private;
    /** File name within the OPFS directory. */
    readonly filename: string;
    /** Active OPFS I/O backend (`"sync"` or `"writable"`). */
    readonly mode: OpfsResolvedMode;
    /** @internal Use {@link OpfsPersistence.open}. */
    constructor(directory: OpfsDirectoryLike, filename: string, mode: OpfsResolvedMode);
    /** Detect the supported I/O mode for an OPFS file. The file is not created before the first {@link write}. */
    static open(filename: string, options?: OpfsPersistenceOptions): Promise<OpfsPersistence>;
    /** Read the entire file as a `Uint8Array` (empty if it is 0 bytes or was never written). */
    read(): Promise<Uint8Array>;
    /** Like {@link read}, but `null` if nothing was ever written, to tell that from a 0-byte file. */
    readIfExists(): Promise<Uint8Array | null>;
    /**
     * Persist `bytes` atomically and return the number of bytes written.
     * The input buffer is copied synchronously before queueing, and concurrent calls are serialized
     * in FIFO order (and across tabs/instances via Web Locks when available).
     */
    write(bytes: Uint8Array): Promise<number>;
    /** Remove the underlying file (and any companion slot files) from the OPFS directory if `removeEntry` is supported. */
    remove(): Promise<void>;
}
/**
 * A {@link Bloodgres} database paired with an {@link OpfsPersistence} file handle.
 *
 * Query methods delegate directly to {@link db}; call {@link save} to snapshot and persist all
 * committed changes, and {@link close} when finished.
 */
export declare class OpfsBloodgres {
    #private;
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
    /** @internal Use {@link openOpfs} or {@link OpfsBloodgres.open}. */
    constructor(db: Bloodgres, persistence: OpfsPersistence, restored: boolean, resetCorrupt: boolean);
    /**
     * Open a Bloodgres database backed by an OPFS file.
     *
     * - If nothing was ever saved to the file, creates a fresh database with {@link Bloodgres.create}.
     *   The file is not created before the first {@link save}.
     * - If the file exists and is non-empty, loads it with {@link Bloodgres.fromImage}.
     * - If the file already exists and is 0 bytes or corrupt (SQLSTATE `XX001`), rejects with
     *   {@link BloodgresError} without modifying the file unless `options.resetOnCorrupt` is `true`.
     * - If the file was written by a newer format version (SQLSTATE `0A000`), always rejects without
     *   modifying the file, even when `options.resetOnCorrupt` is `true`.
     */
    static open(filename: string, options?: OpfsOptions): Promise<OpfsBloodgres>;
    /** Whether {@link close} has completed. */
    get closed(): boolean;
    /** The default database name. */
    get database(): string;
    /** See {@link Bloodgres.execProtocolRaw}. */
    execProtocolRaw(input: Uint8Array): Uint8Array;
    /** See {@link Bloodgres.exec}. */
    exec(sql: string): void;
    /** See {@link Bloodgres.query}. */
    query<T = Record<string, unknown>>(sql: string, params?: readonly unknown[]): QueryResult<T>;
    /** See {@link Bloodgres.onNotification}. */
    onNotification(listener: (notification: PgNotification) => void): () => void;
    /** See {@link Bloodgres.pollNotifications}. */
    pollNotifications(): PgNotification[];
    /** See {@link Bloodgres.transaction}. */
    transaction<T>(fn: (tx: BloodgresSession) => T | Promise<T>): Promise<T>;
    /** See {@link Bloodgres.openSession}. */
    openSession(database?: string): BloodgresSession;
    /** See {@link Bloodgres.snapshot}. */
    snapshot(): BloodgresSnapshot;
    /** See {@link Bloodgres.branch}. */
    branch(snapshot: BloodgresSnapshot | number): Bloodgres;
    /** See {@link Bloodgres.dumpImage}. */
    dumpImage(): Uint8Array;
    /** See {@link Bloodgres.walBytesWritten}. */
    walBytesWritten(): bigint;
    /**
     * Dump all committed state via {@link Bloodgres.dumpImage} and persist it to OPFS.
     *
     * Concurrent calls are serialized so two saves never interleave or overwrite newer data with
     * older bytes. Returns the number of bytes written.
     */
    save(): Promise<number>;
    /**
     * Wait for any in-flight saves (optionally performing a final {@link save} when
     * `options.save` is `true`) and close the underlying {@link Bloodgres} database.
     *
     * If `options.save` is `true` and the save fails, the database remains open so the caller can
     * retry `save()`, call `dumpImage()`, or call `close({ save: false })`. Calling
     * `close({ save: true })` after an earlier `close()` rejects instead of silently skipping the
     * save.
     */
    close(options?: OpfsCloseOptions): Promise<void>;
}
/**
 * Open a {@link Bloodgres} database backed by a file in the browser's Origin Private File System
 * (OPFS).
 */
export declare function openOpfs(filename: string, options?: OpfsOptions): Promise<OpfsBloodgres>;
