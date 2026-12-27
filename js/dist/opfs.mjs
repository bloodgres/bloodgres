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
const RESERVED_TMP_PREFIX = ".bloodgres-tmp-";
const RESERVED_SLOT_PREFIX = ".bloodgres-slot-";
const SLOT_MAGIC = [0x42, 0x47, 0x53, 0x4c, 0x30, 0x30, 0x30, 0x31]; // "BGSL0001"
const SLOT_HEADER_BYTES = 20; // 8 (magic) + 8 (generation u64 LE) + 4 (payload length u32 LE)
const SLOT_TRAILER_BYTES = 4; // 4 (crc32c u32 LE)
const SLOT_OVERHEAD_BYTES = SLOT_HEADER_BYTES + SLOT_TRAILER_BYTES;
const CRC32C_TABLE = (() => {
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
function crc32c(data) {
    let c = 0xffff_ffff;
    for (let i = 0; i < data.byteLength; i++) {
        c = CRC32C_TABLE[(c ^ data[i]) & 0xff] ^ (c >>> 8);
    }
    return (c ^ 0xffff_ffff) >>> 0;
}
function getWebLocks() {
    const nav = globalThis.navigator;
    const locks = nav?.locks;
    return typeof locks?.request === "function" ? locks : undefined;
}
function slotNameA(filename) {
    return `${RESERVED_SLOT_PREFIX}a-${filename}`;
}
function slotNameB(filename) {
    return `${RESERVED_SLOT_PREFIX}b-${filename}`;
}
function randomHex(byteCount = 12) {
    const buf = new Uint8Array(byteCount);
    const cryptoObj = globalThis.crypto;
    if (typeof cryptoObj?.getRandomValues === "function") {
        cryptoObj.getRandomValues(buf);
    }
    else {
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
function makeTempFilename(filename) {
    return `${RESERVED_TMP_PREFIX}${randomHex(12)}-${filename}`;
}
function encodeSlotEnvelope(generation, payload) {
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
function decodeSlotEnvelope(bytes) {
    if (bytes.byteLength < SLOT_OVERHEAD_BYTES)
        return null;
    for (let i = 0; i < SLOT_MAGIC.length; i++) {
        if (bytes[i] !== SLOT_MAGIC[i])
            return null;
    }
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    const generation = view.getBigUint64(8, true);
    if (generation === 0n)
        return null;
    const payloadLength = view.getUint32(16, true);
    if (bytes.byteLength !== SLOT_OVERHEAD_BYTES + payloadLength)
        return null;
    const crcAt = SLOT_HEADER_BYTES + payloadLength;
    const expected = view.getUint32(crcAt, true);
    if (crc32c(bytes.subarray(0, crcAt)) !== expected)
        return null;
    return {
        generation,
        payload: bytes.slice(SLOT_HEADER_BYTES, crcAt),
    };
}
function validateFilename(filename) {
    if (typeof filename !== "string" || filename.length === 0) {
        throw new TypeError("OPFS filename must be a non-empty string");
    }
    if (filename === "." ||
        filename === ".." ||
        filename.includes("/") ||
        filename.includes("\\") ||
        filename.includes("\0") ||
        filename.startsWith(RESERVED_TMP_PREFIX) ||
        filename.startsWith(RESERVED_SLOT_PREFIX)) {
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
function copyBytes(bytes) {
    const copy = new Uint8Array(bytes.byteLength);
    copy.set(bytes);
    return copy;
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
    catch (err) {
        try {
            await sync.truncate(0);
        }
        catch {
            // Best-effort invalidation of the failed temp/slot file.
        }
        throw err;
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
async function truncateSyncHandleIfNonEmpty(handle) {
    const sync = await handle.createSyncAccessHandle();
    try {
        const size = Number(await sync.getSize());
        if (size > 0) {
            await sync.truncate(0);
            await sync.flush();
        }
    }
    finally {
        await sync.close();
    }
}
async function readHandle(handle, mode, filename) {
    if (mode === "sync") {
        return await readSyncHandle(handle, filename);
    }
    if (typeof handle.getFile !== "function") {
        throw new Error("OPFS file handle does not implement getFile()");
    }
    const file = await handle.getFile();
    return new Uint8Array(await file.arrayBuffer());
}
async function tryReadOptionalFile(directory, name, mode) {
    let handle;
    try {
        handle = await directory.getFileHandle(name, { create: false });
    }
    catch (err) {
        if (isNotFoundError(err))
            return { exists: false, bytes: new Uint8Array(0) };
        throw err;
    }
    const bytes = await readHandle(handle, mode, name);
    return { exists: true, bytes };
}
async function scanSlots(directory, filename, mode) {
    const aRes = await tryReadOptionalFile(directory, slotNameA(filename), mode);
    const bRes = await tryReadOptionalFile(directory, slotNameB(filename), mode);
    const slotA = aRes.exists ? decodeSlotEnvelope(aRes.bytes) : null;
    const slotB = bRes.exists ? decodeSlotEnvelope(bRes.bytes) : null;
    let bestSlot = null;
    let best = null;
    if (slotA && slotB) {
        if (slotB.generation >= slotA.generation) {
            bestSlot = "b";
            best = slotB;
        }
        else {
            bestSlot = "a";
            best = slotA;
        }
    }
    else if (slotA) {
        bestSlot = "a";
        best = slotA;
    }
    else if (slotB) {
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
async function fileExists(directory, name) {
    try {
        await directory.getFileHandle(name, { create: false });
        return true;
    }
    catch (err) {
        if (isNotFoundError(err))
            return false;
        throw err;
    }
}
async function openPersistence(filename, options = {}) {
    validateFilename(filename);
    const directory = options.directory ?? await defaultOpfsDirectory();
    let handle;
    let created = false;
    let slotsExist = false;
    try {
        handle = await directory.getFileHandle(filename, { create: false });
    }
    catch (err) {
        if (!isNotFoundError(err))
            throw err;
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
    filename;
    /** Active OPFS I/O backend (`"sync"` or `"writable"`). */
    mode;
    #directory;
    #handle;
    #primaryMayHaveLegacyData;
    #slotsMayExist;
    #ioChain = Promise.resolve();
    /** @internal Use {@link OpfsPersistence.open}. */
    constructor(directory, handle, filename, mode, primaryMayHaveLegacyData = true, slotsMayExist = false) {
        this.#directory = directory;
        this.#handle = handle;
        this.filename = filename;
        this.mode = mode;
        this.#primaryMayHaveLegacyData = primaryMayHaveLegacyData;
        this.#slotsMayExist = slotsMayExist;
    }
    /** Open (or create) an OPFS file and detect its supported I/O mode. */
    static async open(filename, options = {}) {
        const { persistence } = await openPersistence(filename, options);
        return persistence;
    }
    /** Read the entire file as a `Uint8Array` (empty if 0 bytes). */
    read() {
        return this.#enqueue(() => this.#withLock(async () => {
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
    write(bytes) {
        if (!(bytes instanceof Uint8Array)) {
            return Promise.reject(new TypeError("bytes must be a Uint8Array"));
        }
        const payload = copyBytes(bytes);
        return this.#enqueue(() => this.#withLock(async () => {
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
                    }
                    catch (err) {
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
            }
            catch (err) {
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
    remove() {
        return this.#enqueue(() => this.#withLock(async () => {
            if (typeof this.#directory.removeEntry !== "function") {
                throw new Error("OPFS directory handle does not implement removeEntry()");
            }
            await this.#directory.removeEntry(slotNameA(this.filename)).catch((err) => {
                if (!isNotFoundError(err))
                    throw err;
            });
            await this.#directory.removeEntry(slotNameB(this.filename)).catch((err) => {
                if (!isNotFoundError(err))
                    throw err;
            });
            this.#slotsMayExist = false;
            await this.#directory.removeEntry(this.filename);
        }));
    }
    async #cleanupSlotsIfNeeded() {
        if (!this.#slotsMayExist || typeof this.#directory.removeEntry !== "function")
            return;
        await this.#directory.removeEntry(slotNameA(this.filename)).catch(() => undefined);
        await this.#directory.removeEntry(slotNameB(this.filename)).catch(() => undefined);
        this.#slotsMayExist = false;
    }
    #withLock(fn) {
        const locks = getWebLocks();
        if (!locks)
            return fn();
        return locks.request(`bloodgres:opfs:${this.filename}`, { mode: "exclusive" }, () => fn());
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
    #closeSaving = false;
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
     * - If the file did not previously exist, creates a fresh database with {@link Bloodgres.create}.
     * - If the file exists and is non-empty, loads it with {@link Bloodgres.fromImage}.
     * - If the file already exists and is 0 bytes or corrupt (SQLSTATE `XX001`), rejects with
     *   {@link BloodgresError} without modifying the file unless `options.resetOnCorrupt` is `true`.
     * - If the file was written by a newer format version (SQLSTATE `0A000`), always rejects without
     *   modifying the file, even when `options.resetOnCorrupt` is `true`.
     */
    static async open(filename, options = {}) {
        const { persistence, created } = await openPersistence(filename, {
            directory: options.directory,
            mode: options.mode,
        });
        const dbOptions = resolveBloodgresOptions(options);
        if (created) {
            try {
                const db = await Bloodgres.create(dbOptions);
                return new OpfsBloodgres(db, persistence, false, false);
            }
            catch (err) {
                await persistence.remove().catch(() => undefined);
                throw err;
            }
        }
        try {
            const bytes = await persistence.read();
            if (bytes.byteLength === 0) {
                throw new BloodgresError(`the OPFS database file "${filename}" is empty (0 bytes) and may have been truncated`, "XX001");
            }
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
    /** See {@link Bloodgres.onNotification}. */
    onNotification(listener) {
        this.#checkOpen();
        return this.db.onNotification(listener);
    }
    /** See {@link Bloodgres.pollNotifications}. */
    pollNotifications() {
        this.#checkOpen();
        return this.db.pollNotifications();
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
     *
     * If `options.save` is `true` and the save fails, the database remains open so the caller can
     * retry `save()`, call `dumpImage()`, or call `close({ save: false })`. Calling
     * `close({ save: true })` after an earlier `close()` rejects instead of silently skipping the
     * save.
     */
    close(options = {}) {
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
        this.#closePromise = (async () => {
            if (save) {
                try {
                    await this.#enqueueSave();
                }
                catch (err) {
                    this.#closing = false;
                    this.#closeSaving = false;
                    this.#closePromise = undefined;
                    throw err;
                }
            }
            else {
                await this.#saveChain;
            }
            this.#closed = true;
            this.#closing = false;
            this.db.close();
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
