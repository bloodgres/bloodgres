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
import { Bloodgres, } from "./mod.mjs";
import { BloodgresError } from "./wire.mjs";
function validateFilename(filename) {
    if (typeof filename !== "string" || filename.length === 0) {
        throw new TypeError("OPFS filename must be a non-empty string");
    }
    if (filename === "." ||
        filename === ".." ||
        filename.includes("/") ||
        filename.includes("\\") ||
        filename.includes("\0")) {
        throw new TypeError(`invalid OPFS filename: ${JSON.stringify(filename)}`);
    }
}
function isNotFoundError(err) {
    if (typeof err !== "object" || err === null)
        return false;
    const e = err;
    return e.name === "NotFoundError" || e.code === "ENOENT";
}
function detectMode(handle, requested) {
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
    if (hasSync)
        return "sync";
    if (hasWritable)
        return "writable";
    throw new Error("OPFS file handle implements neither createSyncAccessHandle() nor createWritable()");
}
async function defaultOpfsDirectory() {
    const nav = globalThis.navigator;
    const getDirectory = nav?.storage?.getDirectory;
    if (typeof getDirectory !== "function") {
        throw new Error("OPFS is unavailable in this environment (navigator.storage.getDirectory is missing); pass options.directory to supply a custom OpfsDirectoryLike");
    }
    return await getDirectory.call(nav.storage);
}
function toArrayBufferBytes(bytes) {
    if (bytes.buffer instanceof ArrayBuffer) {
        return bytes;
    }
    return new Uint8Array(bytes);
}
function resolveBloodgresOptions(options) {
    const out = {};
    const wasm = options.wasm;
    if (wasm !== undefined) {
        if (typeof wasm === "string" || wasm instanceof URL) {
            out.wasmUrl = wasm;
        }
        else if (wasm instanceof Uint8Array) {
            out.wasmBytes = wasm;
        }
        else if (wasm instanceof WebAssembly.Module) {
            out.wasmModule = wasm;
        }
        else {
            if (wasm.wasmUrl !== undefined)
                out.wasmUrl = wasm.wasmUrl;
            if (wasm.wasmBytes !== undefined)
                out.wasmBytes = wasm.wasmBytes;
            if (wasm.wasmModule !== undefined)
                out.wasmModule = wasm.wasmModule;
        }
    }
    if (options.wasmUrl !== undefined)
        out.wasmUrl = options.wasmUrl;
    if (options.wasmBytes !== undefined)
        out.wasmBytes = options.wasmBytes;
    if (options.wasmModule !== undefined)
        out.wasmModule = options.wasmModule;
    if (options.database !== undefined)
        out.database = options.database;
    return out;
}
async function writeSyncHandle(handle, bytes) {
    const sync = await handle.createSyncAccessHandle();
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
    }
    finally {
        await sync.close();
    }
}
async function readSyncHandle(handle, filename) {
    const sync = await handle.createSyncAccessHandle();
    try {
        const size = Number(await sync.getSize());
        if (size === 0)
            return new Uint8Array(0);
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
    }
    finally {
        await sync.close();
    }
}
async function openPersistence(filename, options = {}) {
    validateFilename(filename);
    const directory = options.directory ?? await defaultOpfsDirectory();
    let handle;
    let created = false;
    try {
        handle = await directory.getFileHandle(filename, { create: false });
    }
    catch (err) {
        if (!isNotFoundError(err))
            throw err;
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
    filename;
    /** Active OPFS I/O backend (`"sync"` or `"writable"`). */
    mode;
    #directory;
    #handle;
    #ioChain = Promise.resolve();
    /** @internal Use {@link OpfsPersistence.open}. */
    constructor(directory, handle, filename, mode) {
        this.#directory = directory;
        this.#handle = handle;
        this.filename = filename;
        this.mode = mode;
    }
    /** Open (or create) an OPFS file and detect its supported I/O mode. */
    static async open(filename, options = {}) {
        const { persistence } = await openPersistence(filename, options);
        return persistence;
    }
    /** Read the entire file as a `Uint8Array` (empty if 0 bytes). */
    read() {
        return this.#enqueue(async () => {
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
    write(bytes) {
        if (!(bytes instanceof Uint8Array)) {
            return Promise.reject(new TypeError("bytes must be a Uint8Array"));
        }
        const payload = toArrayBufferBytes(bytes);
        return this.#enqueue(async () => {
            if (this.mode === "writable") {
                const writable = await this.#handle.createWritable();
                try {
                    await writable.write(payload);
                    await writable.close();
                }
                catch (err) {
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
                    }
                    catch (err) {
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
    remove() {
        return this.#enqueue(async () => {
            if (typeof this.#directory.removeEntry !== "function") {
                throw new Error("OPFS directory handle does not implement removeEntry()");
            }
            await this.#directory.removeEntry(this.filename);
        });
    }
    #enqueue(fn) {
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
    db;
    /** The OPFS persistence adapter backing this database. */
    persistence;
    /** File name in OPFS. */
    filename;
    /** Selected OPFS I/O backend (`"sync"` or `"writable"`). */
    mode;
    /** `true` if loaded from an existing non-empty OPFS image. */
    restored;
    /** `true` if a corrupt image was replaced because `resetOnCorrupt: true` was set. */
    resetCorrupt;
    #saveChain = Promise.resolve();
    #closing = false;
    #closed = false;
    #closePromise;
    /** @internal Use {@link openOpfs} or {@link OpfsBloodgres.open}. */
    constructor(db, persistence, restored, resetCorrupt) {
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
    static async open(filename, options = {}) {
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
            }
            catch (err) {
                if (created)
                    await persistence.remove().catch(() => undefined);
                throw err;
            }
        }
        try {
            const db = await Bloodgres.fromImage(bytes, dbOptions);
            return new OpfsBloodgres(db, persistence, true, false);
        }
        catch (err) {
            if (err instanceof BloodgresError && err.code === "XX001" && options.resetOnCorrupt === true) {
                const db = await Bloodgres.create(dbOptions);
                try {
                    await persistence.write(db.dumpImage());
                }
                catch (writeErr) {
                    db.close();
                    throw writeErr;
                }
                return new OpfsBloodgres(db, persistence, false, true);
            }
            throw err;
        }
    }
    /** Whether {@link close} has completed. */
    get closed() {
        return this.#closed;
    }
    /** The default database name. */
    get database() {
        return this.db.database;
    }
    /** See {@link Bloodgres.execProtocolRaw}. */
    execProtocolRaw(input) {
        this.#checkOpen();
        return this.db.execProtocolRaw(input);
    }
    /** See {@link Bloodgres.exec}. */
    exec(sql) {
        this.#checkOpen();
        this.db.exec(sql);
    }
    /** See {@link Bloodgres.query}. */
    query(sql, params = []) {
        this.#checkOpen();
        return this.db.query(sql, params);
    }
    /** See {@link Bloodgres.transaction}. */
    transaction(fn) {
        this.#checkOpen();
        return this.db.transaction(fn);
    }
    /** See {@link Bloodgres.openSession}. */
    openSession(database) {
        this.#checkOpen();
        return this.db.openSession(database);
    }
    /** See {@link Bloodgres.snapshot}. */
    snapshot() {
        this.#checkOpen();
        return this.db.snapshot();
    }
    /** See {@link Bloodgres.branch}. */
    branch(snapshot) {
        this.#checkOpen();
        return this.db.branch(snapshot);
    }
    /** See {@link Bloodgres.dumpImage}. */
    dumpImage() {
        this.#checkOpen();
        return this.db.dumpImage();
    }
    /** See {@link Bloodgres.walBytesWritten}. */
    walBytesWritten() {
        this.#checkOpen();
        return this.db.walBytesWritten();
    }
    /**
     * Dump all committed state via {@link Bloodgres.dumpImage} and persist it to OPFS.
     *
     * Concurrent calls are serialized so two saves never interleave or overwrite newer data with
     * older bytes. Returns the number of bytes written.
     */
    save() {
        if (this.#closing || this.#closed) {
            return Promise.reject(new Error("the OPFS database is closed"));
        }
        return this.#enqueueSave();
    }
    /**
     * Wait for any in-flight saves (optionally performing a final {@link save} when
     * `options.save` is `true`) and close the underlying {@link Bloodgres} database.
     */
    close(options = {}) {
        if (this.#closePromise)
            return this.#closePromise;
        this.#closing = true;
        const pending = options.save ? this.#enqueueSave() : this.#saveChain;
        this.#closePromise = (async () => {
            try {
                await pending;
            }
            finally {
                this.#closed = true;
                this.db.close();
            }
        })();
        return this.#closePromise;
    }
    #enqueueSave() {
        const task = this.#saveChain.then(async () => {
            const image = this.db.dumpImage();
            return await this.persistence.write(image);
        });
        this.#saveChain = task.then(() => undefined, () => undefined);
        return task;
    }
    #checkOpen() {
        if (this.#closing || this.#closed) {
            throw new Error("the OPFS database is closed");
        }
    }
}
/**
 * Open a {@link Bloodgres} database backed by a file in the browser's Origin Private File System
 * (OPFS).
 */
export function openOpfs(filename, options = {}) {
    return OpfsBloodgres.open(filename, options);
}
