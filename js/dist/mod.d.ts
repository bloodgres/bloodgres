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
/// <reference lib="esnext.disposable" preserve="true" />
import { BloodgresError, type FieldInfo, type PgNotification } from "./wire.js";
export { BloodgresError, type FieldInfo, type PgNotification };
export { openOpfs, OpfsBloodgres, OpfsPersistence, type OpfsCloseOptions, type OpfsDirectoryLike, type OpfsFileHandleLike, type OpfsFileLike, type OpfsMode, type OpfsOptions, type OpfsPersistenceOptions, type OpfsReadWriteOptions, type OpfsResolvedMode, type OpfsSyncAccessHandleLike, type OpfsWasmOption, type OpfsWritableStreamLike, } from "./opfs.js";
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
/**
 * A connection to a database, with a transaction and settings of its own. Sessions of one database
 * see each other's changes when they are committed, as in PostgreSQL.
 */
export declare class BloodgresSession {
    #private;
    /** The database this session is connected to. */
    readonly database: string;
    /** @internal Use {@link Bloodgres.openSession}. */
    constructor(instance: unknown, handle: bigint, database: string, onClose: (session: BloodgresSession) => void);
    /** @internal Whether this session is closed or terminated. */
    get closed(): boolean;
    /**
     * Send bytes of the PostgreSQL v3.0 wire protocol and return the reply, for drivers and adapters.
     *
     * A connection may begin with a StartupMessage; without one, the session starts itself. Messages
     * may be cut anywhere. If a statement has to wait for a lock the reply is empty: call again with no
     * bytes once the other session is done.
     */
    execProtocolRaw(input: Uint8Array): Uint8Array;
    /** Run one or more statements without parameters. Several run as one transaction. */
    exec(sql: string): void;
    /**
     * Run one statement with parameters for `$1`, `$2` and so on, and return its rows.
     * See `decodeValue` in `wire.ts` for how types are converted.
     */
    query<T = Record<string, unknown>>(sql: string, params?: readonly unknown[]): QueryResult<T>;
    /**
     * Register a listener for `LISTEN` / `NOTIFY` notifications (`NotificationResponse`, `'A'`)
     * received on this session. Returns an unsubscribe function.
     */
    onNotification(listener: (notification: PgNotification) => void): () => void;
    /**
     * Flush pending cross-session notifications by feeding an empty buffer to the WASM engine and
     * return any received `NotificationResponse` (`'A'`) frames. Registered listeners are also
     * notified of newly flushed frames.
     */
    pollNotifications(): PgNotification[];
    /** Roll back what is not committed and end the session. */
    close(): void;
}
/**
 * A database as it was at some point, made by {@link Bloodgres.snapshot} for {@link Bloodgres.branch}.
 *
 * {@link free} ends its use, and lets go of the database it belongs to; `using` does it at the end
 * of a block. What the engine keeps for a snapshot is a part of its database: the module has no
 * call to release one of them, so that memory is only given back when the database is closed.
 */
export declare class BloodgresSnapshot {
    #private;
    /** The number of the snapshot in its database. */
    readonly id: number;
    /** @internal Use {@link Bloodgres.snapshot}. */
    constructor(owner: Bloodgres, id: number);
    /** Whether {@link free} was called. */
    get freed(): boolean;
    /** End the use of the snapshot. Branches made from it stay as they are. Can be called again. */
    free(): void;
    /** The same as {@link free}. */
    dispose(): void;
    /** @internal Whether it can be used with a database. */
    belongsTo(db: Bloodgres): boolean;
    /** {@link id}, which is what {@link Bloodgres.snapshot} returned before 0.6.2. */
    valueOf(): number;
    /** {@link id}. */
    toJSON(): number;
    /** {@link id} as text. */
    toString(): string;
}
/** What `using` needs. */
interface UsingDisposable {
    /** The same as {@link BloodgresSnapshot.free}. */
    [Symbol.dispose](): void;
}
export interface BloodgresSnapshot extends UsingDisposable {
}
/** A database in memory, and a session connected to it. */
export declare class Bloodgres {
    #private;
    /** @internal Use {@link Bloodgres.create}. */
    constructor(instance: unknown, engine: bigint, database: string);
    /** Load the engine and create a database, empty or from an image. */
    static create(options?: BloodgresOptions): Promise<Bloodgres>;
    /**
     * Create a database from an image made by {@link dumpImage}. Fails with `XX001` if it is
     * damaged, or `0A000` if its format version is newer than supported.
     */
    static fromImage(image: Uint8Array, options?: Omit<BloodgresOptions, "image">): Promise<Bloodgres>;
    /** The database that queries go to. */
    get database(): string;
    /** See {@link BloodgresSession.execProtocolRaw}. */
    execProtocolRaw(input: Uint8Array): Uint8Array;
    /** See {@link BloodgresSession.exec}. */
    exec(sql: string): void;
    /** See {@link BloodgresSession.query}. */
    query<T = Record<string, unknown>>(sql: string, params?: readonly unknown[]): QueryResult<T>;
    /** See {@link BloodgresSession.onNotification}. */
    onNotification(listener: (notification: PgNotification) => void): () => void;
    /** See {@link BloodgresSession.pollNotifications}. */
    pollNotifications(): PgNotification[];
    /**
     * Run `fn` in a transaction, which is committed if it returns and rolled back if it throws.
     *
     * Use the session it is given: the transaction has one of its own, so what else happens to the
     * database while `fn` awaits something is not part of it.
     */
    transaction<T>(fn: (tx: BloodgresSession) => T | Promise<T>): Promise<T>;
    /**
     * Open another session. Sessions are independent: each can have a transaction open at the same
     * time as the others.
     */
    openSession(database?: string): BloodgresSession;
    /**
     * Remember everything committed now, for {@link branch}. Call {@link BloodgresSnapshot.free} when
     * it is no longer needed.
     */
    snapshot(): BloodgresSnapshot;
    /** @internal Release a snapshot's memory inside the engine. */
    releaseSnapshot(id: number): void;
    /**
     * An independent copy of the database as it was at a snapshot. It has to be closed on its own, and
     * neither database affects the other. A snapshot can be given by its number as well.
     */
    branch(snapshot: BloodgresSnapshot | number): Bloodgres;
    /**
     * Everything committed, in all databases, as bytes to keep in a file, OPFS or IndexedDB and give to
     * {@link fromImage}. They carry a checksum. Open transactions are left out.
     */
    dumpImage(): Uint8Array;
    /** Bytes of write-ahead log that all commits so far amount to. */
    walBytesWritten(): bigint;
    /** Close every session and free the database. Branches of it stay. */
    close(): void;
}
