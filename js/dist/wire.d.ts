/**
 * The client side of the PostgreSQL v3.0 wire protocol: messages to the server, a reader for its
 * replies, and the conversion of values. It does no I/O and knows nothing about WebAssembly.
 *
 * @module
 */
/** OIDs of the built-in types that are converted to and from something other than text. */
export declare const Oid: {
    readonly BOOL: 16;
    readonly BYTEA: 17;
    readonly INT8: 20;
    readonly INT2: 21;
    readonly INT4: 23;
    readonly TEXT: 25;
    readonly OID: 26;
    readonly JSON: 114;
    readonly FLOAT4: 700;
    readonly FLOAT8: 701;
    readonly DATE: 1082;
    readonly TIME: 1083;
    readonly TIMESTAMP: 1114;
    readonly TIMESTAMPTZ: 1184;
    readonly NUMERIC: 1700;
    readonly UUID: 2950;
    readonly JSONB: 3802;
    readonly VECTOR: 16385;
};
/** An error reported by the database. */
export declare class BloodgresError extends Error {
    /** The SQLSTATE, such as `"23505"` for a unique violation. */
    readonly code: string;
    /** `"ERROR"`, or `"FATAL"` if the session is over. */
    readonly severity: string;
    /** The routine that reported the error, such as `"RevalidateCachedQuery"`. */
    readonly routine: string;
    constructor(message: string, code: string, routine?: string, severity?: string, options?: ErrorOptions);
}
/** Several messages in one buffer, to be sent together. */
export declare class MessageWriter {
    #private;
    /** The first message of a connection. */
    startup(user: string, database: string): this;
    /** A simple query, which may hold several statements. */
    query(sql: string): this;
    /** Prepare `sql` as statement `name`, leaving the types of its parameters to the server. */
    parse(name: string, sql: string): this;
    /** Bind parameters to a statement in the unnamed portal, asking for results in binary form. */
    bind(statement: string, params: readonly EncodedParam[]): this;
    /** Describe a statement (`"S"`) or a portal (`"P"`). */
    describe(kind: "S" | "P", name: string): this;
    /** Run the unnamed portal to its end. */
    execute(): this;
    /** Forget a prepared statement. */
    closeStatement(name: string): this;
    /** End a series of extended-protocol messages. */
    sync(): this;
    /** Everything written so far. */
    finish(): Uint8Array;
}
/** One message of the server: its tag as a character, and what follows the length. */
export interface BackendMessage {
    tag: string;
    body: Uint8Array;
}
/** The messages in `bytes`, which must end with a whole one. */
export declare function readMessages(bytes: Uint8Array): Generator<BackendMessage>;
/** A column of a result. */
export interface FieldInfo {
    name: string;
    /** OID of the column's type. */
    dataTypeID: number;
}
/** Read the body of an ErrorResponse (`E`). */
export declare function readError(body: Uint8Array): BloodgresError;
/** Read the body of a RowDescription (`T`). */
export declare function readFields(body: Uint8Array): FieldInfo[];
/** Read the body of a ParameterDescription (`t`). */
export declare function readParameterTypes(body: Uint8Array): number[];
/** Read the body of a DataRow (`D`) whose cells are in binary form. */
export declare function readRow(body: Uint8Array, fields: readonly FieldInfo[]): Record<string, unknown>;
/** Read the body of a CommandComplete (`C`), such as `"INSERT 0 1"`. */
export declare function readCommandTag(body: Uint8Array): string;
/**
 * Convert a value in binary form.
 *
 * | PostgreSQL | JavaScript |
 * |---|---|
 * | `bool` | `boolean` |
 * | `int2`, `int4`, `float4`, `float8`, `oid` | `number` |
 * | `int8` | `number`, or `bigint` beyond `Number.MAX_SAFE_INTEGER` |
 * | `numeric`, `uuid`, `text`, `time`, everything else | `string` |
 * | `json`, `jsonb` | the parsed value |
 * | `bytea` | `Uint8Array` |
 * | `vector` | `Float32Array` |
 * | `date`, `timestamp`, `timestamptz` | `Date` (UTC, whole milliseconds), or `±Infinity` |
 * | arrays | `Array` |
 */
export declare function decodeValue(bytes: Uint8Array, oid: number): unknown;
/** A parameter in wire form; `null` is SQL's NULL. */
export type EncodedParam = {
    data: Uint8Array;
    binary: boolean;
} | null;
/**
 * Convert `value` for a parameter the server has given type `oid`.
 *
 * Strings are passed on for PostgreSQL to read, also for `json` and `jsonb`, where a string is taken
 * to be JSON text already. Other values of these types are stringified.
 */
export declare function encodeParam(value: unknown, oid: number): EncodedParam;
