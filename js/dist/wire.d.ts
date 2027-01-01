/**
 * The client side of the PostgreSQL v3.0 wire protocol: messages to the server, a reader for its
 * replies, and the conversion of values. It does no I/O and knows nothing about WebAssembly.
 *
 * @module
 */
/** OIDs of the types that are converted to and from something other than text. */
export declare const Oid: {
    readonly BOOL: 16;
    readonly BYTEA: 17;
    readonly CHAR: 18;
    readonly NAME: 19;
    readonly INT8: 20;
    readonly INT2: 21;
    readonly INT4: 23;
    readonly TEXT: 25;
    readonly OID: 26;
    readonly TID: 27;
    readonly XID: 28;
    readonly JSON: 114;
    readonly POINT: 600;
    readonly LSEG: 601;
    readonly PATH: 602;
    readonly BOX: 603;
    readonly POLYGON: 604;
    readonly LINE: 628;
    readonly CIDR: 650;
    readonly FLOAT4: 700;
    readonly FLOAT8: 701;
    readonly CIRCLE: 718;
    readonly MACADDR8: 774;
    readonly MONEY: 790;
    readonly MACADDR: 829;
    readonly INET: 869;
    readonly BPCHAR: 1042;
    readonly VARCHAR: 1043;
    readonly DATE: 1082;
    readonly TIME: 1083;
    readonly TIMESTAMP: 1114;
    readonly TIMESTAMPTZ: 1184;
    readonly INTERVAL: 1186;
    readonly BIT: 1560;
    readonly VARBIT: 1562;
    readonly NUMERIC: 1700;
    readonly UUID: 2950;
    readonly JSONB: 3802;
    readonly INT4RANGE: 3904;
    readonly NUMRANGE: 3906;
    readonly TSRANGE: 3908;
    readonly TSTZRANGE: 3910;
    readonly DATERANGE: 3912;
    readonly INT8RANGE: 3926;
    readonly INT4MULTIRANGE: 4451;
    readonly NUMMULTIRANGE: 4532;
    readonly TSMULTIRANGE: 4533;
    readonly TSTZMULTIRANGE: 4534;
    readonly DATEMULTIRANGE: 4535;
    readonly INT8MULTIRANGE: 4536;
    readonly VECTOR: 16385;
    readonly CITEXT: 16386;
    readonly HSTORE: 16400;
    readonly LTREE: 16402;
    readonly LQUERY: 16404;
    readonly LTXTQUERY: 16406;
};
/**
 * The format to ask for a result column of type `oid` in: `1` for binary if {@link decodeValue} knows
 * the binary form, otherwise `0` for text, which is readable for every type.
 */
export declare function resultFormat(oid: number): 0 | 1;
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
    /**
     * Bind parameters to a statement in the unnamed portal. `formats` has the format for each result
     * column, or a single one for all; by default that is binary.
     */
    bind(statement: string, params: readonly EncodedParam[], formats?: readonly (0 | 1)[]): this;
    /** Describe a statement (`"S"`) or a portal (`"P"`). */
    describe(kind: "S" | "P", name: string): this;
    /** Run the unnamed portal to its end. */
    execute(): this;
    /** Forget a prepared statement. */
    closeStatement(name: string): this;
    /** End a series of extended-protocol messages. */
    sync(): this;
    /** Abort an active COPY IN subprotocol with an error message. */
    copyFail(message: string): this;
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
    /** Wire format code: `0` for text, `1` for binary. */
    format?: 0 | 1;
}
/** An asynchronous notification received from `LISTEN` / `NOTIFY` (`NotificationResponse`, `'A'`). */
export interface PgNotification {
    /** Backend process ID of the notifying session. */
    pid: number;
    /** Notification channel name. */
    channel: string;
    /** Notification payload string (empty string if none was sent). */
    payload: string;
}
/** Read the body of an ErrorResponse (`E`). */
export declare function readError(body: Uint8Array): BloodgresError;
/** Read the body of a RowDescription (`T`). */
export declare function readFields(body: Uint8Array): FieldInfo[];
/** Read the body of a ParameterDescription (`t`). */
export declare function readParameterTypes(body: Uint8Array): number[];
/** Read the body of a DataRow (`D`), decoding each cell according to its field format (binary by default). */
export declare function readRow(body: Uint8Array, fields: readonly FieldInfo[]): Record<string, unknown>;
/** Read the body of a CommandComplete (`C`), such as `"INSERT 0 1"`. */
export declare function readCommandTag(body: Uint8Array): string;
/** Read the body of a NotificationResponse (`A`). */
export declare function readNotification(body: Uint8Array): PgNotification;
/**
 * Convert a value in wire form (`format = 1` binary by default, or `format = 0` text).
 *
 * | PostgreSQL | JavaScript (`format = 1` binary) | JavaScript (`format = 0` text) |
 * |---|---|---|
 * | `bool` | `boolean` | `boolean` |
 * | `int2`, `int4`, `float4`, `float8`, `oid`, `xid` | `number` | `number` |
 * | `int8` | `number`, or `bigint` beyond `Number.MAX_SAFE_INTEGER` | `number` or `bigint` |
 * | `numeric`, `uuid`, `text`, `time`, `inet`, `cidr`, `money`, `bit`, `macaddr`, `hstore`, `ltree`, geometric types, ranges, multiranges, everything else | `string` | `string` |
 * | `json`, `jsonb` | the parsed value | the parsed value |
 * | `bytea` | `Uint8Array` | `Uint8Array` |
 * | `vector` | `Float32Array` | `Float32Array` |
 * | `date`, `timestamp`, `timestamptz` | `Date` (UTC, whole milliseconds), or `±Infinity` | `string` |
 * | arrays | `Array`, nested if there are more dimensions | `string` |
 *
 * A string is what PostgreSQL writes for the value as text. For a type that is not listed in
 * {@link Oid}, such as a composite type, the binary form cannot be read: ask for text, see
 * {@link resultFormat}.
 */
export declare function decodeValue(bytes: Uint8Array, oid: number, format?: 0 | 1): unknown;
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
