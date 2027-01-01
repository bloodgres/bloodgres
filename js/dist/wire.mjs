/**
 * The client side of the PostgreSQL v3.0 wire protocol: messages to the server, a reader for its
 * replies, and the conversion of values. It does no I/O and knows nothing about WebAssembly.
 *
 * @module
 */
const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { ignoreBOM: true });
/** OIDs of the types that are converted to and from something other than text. */
export const Oid = {
    BOOL: 16,
    BYTEA: 17,
    CHAR: 18,
    NAME: 19,
    INT8: 20,
    INT2: 21,
    INT4: 23,
    TEXT: 25,
    OID: 26,
    TID: 27,
    XID: 28,
    JSON: 114,
    POINT: 600,
    LSEG: 601,
    PATH: 602,
    BOX: 603,
    POLYGON: 604,
    LINE: 628,
    CIDR: 650,
    FLOAT4: 700,
    FLOAT8: 701,
    CIRCLE: 718,
    MACADDR8: 774,
    MONEY: 790,
    MACADDR: 829,
    INET: 869,
    BPCHAR: 1042,
    VARCHAR: 1043,
    DATE: 1082,
    TIME: 1083,
    TIMESTAMP: 1114,
    TIMESTAMPTZ: 1184,
    INTERVAL: 1186,
    BIT: 1560,
    VARBIT: 1562,
    NUMERIC: 1700,
    UUID: 2950,
    JSONB: 3802,
    INT4RANGE: 3904,
    NUMRANGE: 3906,
    TSRANGE: 3908,
    TSTZRANGE: 3910,
    DATERANGE: 3912,
    INT8RANGE: 3926,
    INT4MULTIRANGE: 4451,
    NUMMULTIRANGE: 4532,
    TSMULTIRANGE: 4533,
    TSTZMULTIRANGE: 4534,
    DATEMULTIRANGE: 4535,
    INT8MULTIRANGE: 4536,
    // Types of extensions. PostgreSQL gives these any OID; Bloodgres always gives them these.
    VECTOR: 16385,
    CITEXT: 16386,
    HSTORE: 16400,
    LTREE: 16402,
    LQUERY: 16404,
    LTXTQUERY: 16406,
};
/** Array types and the types of their elements. */
const ARRAY_ELEMENT = new Map([
    [199, Oid.JSON],
    [629, Oid.LINE],
    [651, Oid.CIDR],
    [719, Oid.CIRCLE],
    [775, Oid.MACADDR8],
    [791, Oid.MONEY],
    [1000, Oid.BOOL],
    [1001, Oid.BYTEA],
    [1002, Oid.CHAR],
    [1003, Oid.NAME],
    [1005, Oid.INT2],
    [1007, Oid.INT4],
    [1009, Oid.TEXT],
    [1010, Oid.TID],
    [1011, Oid.XID],
    [1014, Oid.BPCHAR],
    [1015, Oid.VARCHAR],
    [1016, Oid.INT8],
    [1017, Oid.POINT],
    [1018, Oid.LSEG],
    [1019, Oid.PATH],
    [1020, Oid.BOX],
    [1021, Oid.FLOAT4],
    [1022, Oid.FLOAT8],
    [1027, Oid.POLYGON],
    [1028, Oid.OID],
    [1040, Oid.MACADDR],
    [1041, Oid.INET],
    [1115, Oid.TIMESTAMP],
    [1182, Oid.DATE],
    [1183, Oid.TIME],
    [1185, Oid.TIMESTAMPTZ],
    [1187, Oid.INTERVAL],
    [1231, Oid.NUMERIC],
    [1561, Oid.BIT],
    [1563, Oid.VARBIT],
    [2951, Oid.UUID],
    [3807, Oid.JSONB],
    [3905, Oid.INT4RANGE],
    [3907, Oid.NUMRANGE],
    [3909, Oid.TSRANGE],
    [3911, Oid.TSTZRANGE],
    [3913, Oid.DATERANGE],
    [3927, Oid.INT8RANGE],
    [6150, Oid.INT4MULTIRANGE],
    [6151, Oid.NUMMULTIRANGE],
    [6152, Oid.TSMULTIRANGE],
    [6153, Oid.TSTZMULTIRANGE],
    [6155, Oid.DATEMULTIRANGE],
    [6157, Oid.INT8MULTIRANGE],
    [16387, Oid.CITEXT],
    [16401, Oid.HSTORE],
    [16403, Oid.LTREE],
    [16405, Oid.LQUERY],
    [16407, Oid.LTXTQUERY],
]);
/** Range types and the types of their bounds. */
const RANGE_SUBTYPE = new Map([
    [Oid.INT4RANGE, Oid.INT4],
    [Oid.INT8RANGE, Oid.INT8],
    [Oid.NUMRANGE, Oid.NUMERIC],
    [Oid.DATERANGE, Oid.DATE],
    [Oid.TSRANGE, Oid.TIMESTAMP],
    [Oid.TSTZRANGE, Oid.TIMESTAMPTZ],
]);
/** Multirange types and the types of the bounds of their ranges. */
const MULTIRANGE_SUBTYPE = new Map([
    [Oid.INT4MULTIRANGE, Oid.INT4],
    [Oid.INT8MULTIRANGE, Oid.INT8],
    [Oid.NUMMULTIRANGE, Oid.NUMERIC],
    [Oid.DATEMULTIRANGE, Oid.DATE],
    [Oid.TSMULTIRANGE, Oid.TIMESTAMP],
    [Oid.TSTZMULTIRANGE, Oid.TIMESTAMPTZ],
]);
/** Length of a binary value, for types where that is always the same. */
const FIXED_LENGTH = new Map([
    [Oid.BOOL, 1],
    [Oid.INT2, 2],
    [Oid.INT4, 4],
    [Oid.OID, 4],
    [Oid.XID, 4],
    [Oid.FLOAT4, 4],
    [Oid.DATE, 4],
    [Oid.TID, 6],
    [Oid.MACADDR, 6],
    [Oid.INT8, 8],
    [Oid.FLOAT8, 8],
    [Oid.MONEY, 8],
    [Oid.TIME, 8],
    [Oid.TIMESTAMP, 8],
    [Oid.TIMESTAMPTZ, 8],
    [Oid.MACADDR8, 8],
    [Oid.UUID, 16],
    [Oid.INTERVAL, 16],
    [Oid.POINT, 16],
    [Oid.LINE, 24],
    [Oid.CIRCLE, 24],
    [Oid.LSEG, 32],
    [Oid.BOX, 32],
]);
/** Other types that {@link decodeValue} reads from binary form, besides ranges and arrays. */
const VARIABLE_LENGTH = new Set([
    Oid.BYTEA,
    Oid.NUMERIC,
    Oid.JSON,
    Oid.JSONB,
    Oid.INET,
    Oid.CIDR,
    Oid.BIT,
    Oid.VARBIT,
    Oid.PATH,
    Oid.POLYGON,
    Oid.VECTOR,
    Oid.HSTORE,
    Oid.LTREE,
    Oid.LQUERY,
    Oid.LTXTQUERY,
]);
/**
 * The format to ask for a result column of type `oid` in: `1` for binary if {@link decodeValue} knows
 * the binary form, otherwise `0` for text, which is readable for every type.
 */
export function resultFormat(oid) {
    const known = FIXED_LENGTH.has(oid) || VARIABLE_LENGTH.has(oid) || RANGE_SUBTYPE.has(oid) ||
        MULTIRANGE_SUBTYPE.has(oid) || ARRAY_ELEMENT.has(oid);
    return known ? 1 : 0;
}
/** 2000-01-01, where PostgreSQL's dates and timestamps start, in Unix milliseconds. */
const PG_EPOCH_MS = 946_684_800_000;
const DAY_MS = 86_400_000;
/** An error reported by the database. */
export class BloodgresError extends Error {
    /** The SQLSTATE, such as `"23505"` for a unique violation. */
    code;
    /** `"ERROR"`, or `"FATAL"` if the session is over. */
    severity;
    /** The routine that reported the error, such as `"RevalidateCachedQuery"`. */
    routine;
    constructor(message, code, routine = "", severity = "ERROR", options) {
        super(message, options);
        this.name = "BloodgresError";
        this.code = code;
        this.routine = routine;
        this.severity = severity;
    }
}
// --- Messages to the server ---
/** Several messages in one buffer, to be sent together. */
export class MessageWriter {
    #buf = new Uint8Array(256);
    #view = new DataView(this.#buf.buffer);
    #len = 0;
    #start = 0;
    #room(n) {
        if (this.#len + n <= this.#buf.length)
            return;
        const grown = new Uint8Array(Math.max(this.#buf.length * 2, this.#len + n));
        grown.set(this.#buf.subarray(0, this.#len));
        this.#buf = grown;
        this.#view = new DataView(grown.buffer);
    }
    #u8(v) {
        this.#room(1);
        this.#buf[this.#len++] = v;
    }
    #i16(v) {
        this.#room(2);
        this.#view.setInt16(this.#len, v);
        this.#len += 2;
    }
    #i32(v) {
        this.#room(4);
        this.#view.setInt32(this.#len, v);
        this.#len += 4;
    }
    #bytes(v) {
        this.#room(v.length);
        this.#buf.set(v, this.#len);
        this.#len += v.length;
    }
    #cstr(s) {
        if (s.includes("\0"))
            throw new TypeError("SQL and names cannot contain a NUL character");
        this.#bytes(encoder.encode(s));
        this.#u8(0);
    }
    #begin(tag) {
        if (tag)
            this.#u8(tag.charCodeAt(0));
        this.#start = this.#len;
        this.#i32(0);
    }
    #end() {
        const bodyLen = this.#len - this.#start;
        if (bodyLen > 67_108_864) {
            throw new BloodgresError("frontend message exceeds 64 MiB limit", "54000");
        }
        this.#view.setInt32(this.#start, bodyLen);
        return this;
    }
    /** The first message of a connection. */
    startup(user, database) {
        this.#begin("");
        this.#i32(196608); // protocol 3.0
        for (const s of ["user", user, "database", database])
            this.#cstr(s);
        this.#u8(0);
        return this.#end();
    }
    /** A simple query, which may hold several statements. */
    query(sql) {
        this.#begin("Q");
        this.#cstr(sql);
        return this.#end();
    }
    /** Prepare `sql` as statement `name`, leaving the types of its parameters to the server. */
    parse(name, sql) {
        this.#begin("P");
        this.#cstr(name);
        this.#cstr(sql);
        this.#i16(0);
        return this.#end();
    }
    /**
     * Bind parameters to a statement in the unnamed portal. `formats` has the format for each result
     * column, or a single one for all; by default that is binary.
     */
    bind(statement, params, formats = [1]) {
        this.#begin("B");
        this.#cstr("");
        this.#cstr(statement);
        this.#i16(params.length);
        for (const p of params)
            this.#i16(p !== null && p.binary ? 1 : 0);
        this.#i16(params.length);
        for (const p of params) {
            if (p === null) {
                this.#i32(-1);
            }
            else {
                this.#i32(p.data.length);
                this.#bytes(p.data);
            }
        }
        this.#i16(formats.length);
        for (const format of formats)
            this.#i16(format);
        return this.#end();
    }
    /** Describe a statement (`"S"`) or a portal (`"P"`). */
    describe(kind, name) {
        this.#begin("D");
        this.#u8(kind.charCodeAt(0));
        this.#cstr(name);
        return this.#end();
    }
    /** Run the unnamed portal to its end. */
    execute() {
        this.#begin("E");
        this.#cstr("");
        this.#i32(0);
        return this.#end();
    }
    /** Forget a prepared statement. */
    closeStatement(name) {
        this.#begin("C");
        this.#u8(83); // 'S'
        this.#cstr(name);
        return this.#end();
    }
    /** End a series of extended-protocol messages. */
    sync() {
        this.#begin("S");
        return this.#end();
    }
    /** Abort an active COPY IN subprotocol with an error message. */
    copyFail(message) {
        this.#begin("f");
        this.#cstr(message);
        return this.#end();
    }
    /** Everything written so far. */
    finish() {
        return this.#buf.subarray(0, this.#len);
    }
}
/** The messages in `bytes`, which must end with a whole one. */
export function* readMessages(bytes) {
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    let at = 0;
    while (at < bytes.length) {
        const length = at + 5 <= bytes.length ? view.getUint32(at + 1) : Infinity;
        if (length < 4)
            throw new RangeError("the server's reply has an invalid message length");
        const end = at + 1 + length;
        if (end > bytes.length)
            throw new RangeError("the server's reply is cut short");
        yield { tag: String.fromCharCode(bytes[at]), body: bytes.subarray(at + 5, end) };
        at = end;
    }
}
class BodyReader {
    #bytes;
    #view;
    #at = 0;
    constructor(bytes) {
        this.#bytes = bytes;
        this.#view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    }
    get done() {
        return this.#at >= this.#bytes.length;
    }
    get remaining() {
        return this.#bytes.length - this.#at;
    }
    u8() {
        return this.take(1)[0];
    }
    u16() {
        this.#at += 2;
        return this.#view.getUint16(this.#at - 2);
    }
    i32() {
        this.#at += 4;
        return this.#view.getInt32(this.#at - 4);
    }
    f64() {
        this.#at += 8;
        return this.#view.getFloat64(this.#at - 8);
    }
    take(n) {
        if (n < 0 || n > this.remaining)
            throw new RangeError("the value or message is cut short");
        this.#at += n;
        return this.#bytes.subarray(this.#at - n, this.#at);
    }
    cstr() {
        const end = this.#bytes.indexOf(0, this.#at);
        if (end === -1)
            throw new RangeError("unterminated C-string in wire message");
        const s = decoder.decode(this.#bytes.subarray(this.#at, end));
        this.#at = end + 1;
        return s;
    }
}
/** Read the body of an ErrorResponse (`E`). */
export function readError(body) {
    const r = new BodyReader(body);
    const fields = new Map();
    for (let kind = r.u8(); kind !== 0; kind = r.u8())
        fields.set(String.fromCharCode(kind), r.cstr());
    return new BloodgresError(fields.get("M") ?? "unknown error", fields.get("C") ?? "XX000", fields.get("R"), fields.get("V") ?? fields.get("S"));
}
/** Read the body of a RowDescription (`T`). */
export function readFields(body) {
    const r = new BodyReader(body);
    const out = [];
    for (let n = r.u16(); n > 0; n--) {
        const name = r.cstr();
        r.take(6); // table and column number
        const dataTypeID = r.i32() >>> 0;
        r.take(6); // size and modifier
        const format = r.u16() === 0 ? 0 : 1;
        out.push({ name, dataTypeID, format });
    }
    return out;
}
/** Read the body of a ParameterDescription (`t`). */
export function readParameterTypes(body) {
    const r = new BodyReader(body);
    const out = [];
    for (let n = r.u16(); n > 0; n--)
        out.push(r.i32() >>> 0);
    return out;
}
/** Read the body of a DataRow (`D`), decoding each cell according to its field format (binary by default). */
export function readRow(body, fields) {
    const r = new BodyReader(body);
    const row = {};
    const n = r.u16();
    for (let i = 0; i < n; i++) {
        const len = r.i32();
        const format = fields[i].format ?? 1;
        const value = len < 0 ? null : decodeValue(r.take(len), fields[i].dataTypeID, format);
        // Assigning to this name would set the prototype instead.
        if (fields[i].name === "__proto__") {
            Object.defineProperty(row, "__proto__", { value, enumerable: true, configurable: true, writable: true });
        }
        else {
            row[fields[i].name] = value;
        }
    }
    return row;
}
/** Read the body of a CommandComplete (`C`), such as `"INSERT 0 1"`. */
export function readCommandTag(body) {
    return new BodyReader(body).cstr();
}
/** Read the body of a NotificationResponse (`A`). */
export function readNotification(body) {
    if (body.length < 6)
        throw new RangeError("truncated NotificationResponse message");
    const r = new BodyReader(body);
    const pid = r.i32();
    const channel = r.cstr();
    const payload = r.cstr();
    if (!r.done)
        throw new RangeError("trailing bytes in NotificationResponse message");
    return { pid, channel, payload };
}
// --- Values from the server ---
/** A number if it can be one without loss. */
function exactNumber(v) {
    const n = Number(v);
    return Number.isSafeInteger(n) ? n : v;
}
/** The exact decimal text of a binary `numeric`: groups of four digits, the first worth 10000^weight. */
function decodeNumeric(view) {
    if (view.byteLength < 8)
        throw new RangeError("truncated binary numeric");
    const count = view.getUint16(0);
    if (view.byteLength !== 8 + count * 2)
        throw new RangeError("invalid binary numeric length");
    const weight = view.getInt16(2);
    const sign = view.getUint16(4);
    const scale = view.getUint16(6);
    if (sign === 0xc000 || sign === 0xd000 || sign === 0xf000) {
        if (count !== 0)
            throw new RangeError("invalid binary numeric special value");
        return sign === 0xc000 ? "NaN" : sign === 0xd000 ? "Infinity" : "-Infinity";
    }
    if (sign !== 0x0000 && sign !== 0x4000)
        throw new RangeError("invalid binary numeric sign");
    if ((scale & 0xc000) !== 0)
        throw new RangeError("invalid binary numeric scale");
    for (let i = 0; i < count; i++) {
        if (view.getUint16(8 + i * 2) >= 10000)
            throw new RangeError("invalid binary numeric digit");
    }
    const group = (i) => (i >= 0 && i < count ? String(view.getUint16(8 + i * 2)) : "0").padStart(4, "0");
    let whole = "";
    for (let i = 0; i <= weight; i++)
        whole += group(i);
    let fraction = "";
    for (let i = weight + 1; fraction.length < scale; i++)
        fraction += group(i);
    const text = whole.replace(/^0+(?=\d)/, "") || "0";
    return (sign === 0x4000 ? "-" : "") + text + (scale > 0 ? `.${fraction.slice(0, scale)}` : "");
}
const MICROS_PER_DAY = 86400000000n;
const RANGE_EMPTY = 0x01;
const RANGE_LB_INC = 0x02;
const RANGE_UB_INC = 0x04;
const RANGE_LB_INF = 0x08;
const RANGE_UB_INF = 0x10;
function floorDiv(a, b) {
    const q = a / b;
    return a % b < 0n ? q - 1n : q;
}
function floorMod(a, b) {
    const r = a % b;
    return r < 0n ? r + b : r;
}
function formatCivilDate(days) {
    const z = days + 10957n + 719468n; // days since 0000-03-01
    const era = floorDiv(z, 146097n);
    const doe = z - era * 146097n;
    const yoe = (doe - doe / 1460n + doe / 36524n - doe / 146096n) / 365n;
    const doy = doe - (365n * yoe + yoe / 4n - yoe / 100n);
    const mp = (5n * doy + 2n) / 153n;
    const month = mp < 10n ? mp + 3n : mp - 9n;
    const year = yoe + era * 400n + (month <= 2n ? 1n : 0n);
    const day = doy - (153n * mp + 2n) / 5n + 1n;
    const bc = year <= 0n;
    const displayYear = bc ? 1n - year : year;
    const y = String(displayYear).padStart(4, "0");
    const m = String(month).padStart(2, "0");
    const d = String(day).padStart(2, "0");
    return { text: `${y}-${m}-${d}`, bc };
}
function formatDateText(days) {
    if (days === 0x7fffffff)
        return "infinity";
    if (days === -0x80000000)
        return "-infinity";
    const { text, bc } = formatCivilDate(BigInt(days));
    return bc ? `${text} BC` : text;
}
/** A `timestamp`, or with `zone` after the time a `timestamptz`, as text. */
function formatTimestampText(us, zone) {
    if (us === 0x7fffffffffffffffn)
        return "infinity";
    if (us === -0x8000000000000000n)
        return "-infinity";
    const { text: date, bc } = formatCivilDate(floorDiv(us, MICROS_PER_DAY));
    const time = decodeTime(floorMod(us, MICROS_PER_DAY));
    return `${date} ${time}${zone}${bc ? " BC" : ""}`;
}
function quoteRangeBound(s) {
    if (s.length === 0 || /[ ,"\\()[\]]/.test(s)) {
        return `"${s.replace(/["\\]/g, "$&$&")}"`;
    }
    return s;
}
function decodeRangeBound(bytes, subtype) {
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    switch (subtype) {
        case Oid.INT4:
            if (bytes.length !== 4)
                throw new RangeError("invalid binary int4 range bound");
            return String(view.getInt32(0));
        case Oid.INT8:
            if (bytes.length !== 8)
                throw new RangeError("invalid binary int8 range bound");
            return String(view.getBigInt64(0));
        case Oid.NUMERIC:
            return decodeNumeric(view);
        case Oid.DATE:
            if (bytes.length !== 4)
                throw new RangeError("invalid binary date range bound");
            return formatDateText(view.getInt32(0));
        case Oid.TIMESTAMP:
        case Oid.TIMESTAMPTZ:
            if (bytes.length !== 8)
                throw new RangeError("invalid binary timestamp range bound");
            return formatTimestampText(view.getBigInt64(0), subtype === Oid.TIMESTAMPTZ ? "+00" : "");
        default:
            return decoder.decode(bytes);
    }
}
function decodeRange(bytes, subtype) {
    if (bytes.length < 1)
        throw new RangeError("invalid binary range");
    const flags = bytes[0];
    if ((flags & 0xe0) !== 0)
        throw new RangeError("invalid binary range flags");
    if ((flags & RANGE_EMPTY) !== 0) {
        if (flags !== RANGE_EMPTY || bytes.length !== 1)
            throw new RangeError("invalid binary empty range");
        return "empty";
    }
    const loInf = (flags & RANGE_LB_INF) !== 0;
    const hiInf = (flags & RANGE_UB_INF) !== 0;
    const loInc = (flags & RANGE_LB_INC) !== 0;
    const hiInc = (flags & RANGE_UB_INC) !== 0;
    if ((loInf && loInc) || (hiInf && hiInc)) {
        throw new RangeError("invalid binary range bound flags");
    }
    const r = new BodyReader(bytes);
    r.u8(); // flags
    let lo = "";
    if (!loInf) {
        if (r.remaining < 4)
            throw new RangeError("truncated binary range lower bound");
        const len = r.i32();
        if (len < 0 || r.remaining < len)
            throw new RangeError("invalid binary range lower bound");
        lo = quoteRangeBound(decodeRangeBound(r.take(len), subtype));
    }
    let hi = "";
    if (!hiInf) {
        if (r.remaining < 4)
            throw new RangeError("truncated binary range upper bound");
        const len = r.i32();
        if (len < 0 || r.remaining < len)
            throw new RangeError("invalid binary range upper bound");
        hi = quoteRangeBound(decodeRangeBound(r.take(len), subtype));
    }
    if (!r.done)
        throw new RangeError("trailing bytes in binary range");
    return `${loInc ? "[" : "("}${lo},${hi}${hiInc ? "]" : ")"}`;
}
function decodeMultirange(bytes, subtype) {
    // Engines up to 0.6.1 send the elements of multirange arrays as text, and give timestamps without
    // a time zone one. As a count, "{" would be more ranges than a message can hold.
    if (bytes[0] === 0x7b) {
        const text = decoder.decode(bytes);
        return subtype === Oid.TIMESTAMP ? text.replaceAll('+00"', '"') : text;
    }
    const r = new BodyReader(bytes);
    const ranges = [];
    for (let n = r.i32(); n > 0; n--)
        ranges.push(decodeRange(r.take(r.i32()), subtype));
    if (!r.done)
        throw new RangeError("trailing bytes in binary multirange");
    return `{${ranges.join(",")}}`;
}
/** A `float8` as PostgreSQL writes it: the shortest digits that read back as the same number. */
function formatFloat8(v) {
    if (Object.is(v, -0))
        return "-0";
    if (!Number.isFinite(v))
        return String(v);
    const [digits, exponent] = v.toExponential().split("e");
    const e = Number(exponent);
    if (e >= -4 && e < 15)
        return String(v);
    return `${digits}e${e < 0 ? "-" : "+"}${String(Math.abs(e)).padStart(2, "0")}`;
}
/** The binary form of every geometric type is a list of `float8`, after a count if it can vary. */
function decodeGeometry(bytes, oid) {
    const r = new BodyReader(bytes);
    const closed = oid !== Oid.PATH || r.u8() !== 0;
    if (oid === Oid.PATH || oid === Oid.POLYGON) {
        const count = r.i32();
        if (r.remaining !== count * 16)
            throw new RangeError("invalid binary path or polygon length");
    }
    const numbers = [];
    while (!r.done)
        numbers.push(formatFloat8(r.f64()));
    if (oid === Oid.LINE)
        return `{${numbers.join(",")}}`;
    const radius = oid === Oid.CIRCLE ? numbers.pop() : undefined;
    const points = [];
    for (let i = 0; i < numbers.length; i += 2)
        points.push(`(${numbers[i]},${numbers[i + 1]})`);
    const text = points.join(",");
    if (radius !== undefined)
        return `<${text},${radius}>`;
    if (oid === Oid.POINT || oid === Oid.BOX)
        return text;
    return oid === Oid.LSEG || !closed ? `[${text}]` : `(${text})`;
}
/** `money` is a number of cents. */
function decodeMoney(cents) {
    const abs = cents < 0n ? -cents : cents;
    const whole = String(abs / 100n).replace(/\B(?=(?:\d{3})+$)/g, ",");
    return `${cents < 0n ? "-" : ""}$${whole}.${String(abs % 100n).padStart(2, "0")}`;
}
function decodeBits(bytes) {
    const r = new BodyReader(bytes);
    const count = r.i32();
    if (count < 0 || r.remaining !== Math.ceil(count / 8))
        throw new RangeError("invalid binary bit string length");
    let out = "";
    for (const b of r.take(r.remaining))
        out += b.toString(2).padStart(8, "0");
    return out.slice(0, count);
}
function decodeHstore(bytes) {
    const r = new BodyReader(bytes);
    const text = (length) => `"${decoder.decode(r.take(length)).replace(/["\\]/g, "\\$&")}"`;
    const pairs = [];
    for (let n = r.i32(); n > 0; n--) {
        const key = text(r.i32());
        const length = r.i32();
        pairs.push(`${key}=>${length === -1 ? "NULL" : text(length)}`);
    }
    if (!r.done)
        throw new RangeError("trailing bytes in binary hstore");
    return pairs.join(", ");
}
/** The text after the version of a binary `ltree`, `lquery`, `ltxtquery` or `jsonb`. */
function decodeVersioned(bytes) {
    if (bytes[0] !== 1)
        throw new RangeError(`unknown version ${bytes[0]} of a binary value`);
    return decoder.decode(bytes.subarray(1));
}
function decodeInet(bytes, forceCidr) {
    if (bytes.length < 4)
        throw new RangeError("truncated binary inet");
    const family = bytes[0];
    const bits = bytes[1];
    const isCidr = forceCidr || bytes[2] !== 0;
    const addrLen = bytes[3];
    if (family === 2) {
        if (addrLen !== 4 || bytes.length !== 8 || bits > 32) {
            throw new RangeError("invalid binary IPv4 inet");
        }
        const host = `${bytes[4]}.${bytes[5]}.${bytes[6]}.${bytes[7]}`;
        return isCidr || bits !== 32 ? `${host}/${bits}` : host;
    }
    if (family === 3) {
        if (addrLen !== 16 || bytes.length !== 20 || bits > 128) {
            throw new RangeError("invalid binary IPv6 inet");
        }
        const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
        const groups = [];
        for (let i = 0; i < 8; i++)
            groups.push(view.getUint16(4 + i * 2));
        let bestStart = 8;
        let bestLen = 0;
        let curStart = 0;
        let curLen = 0;
        for (let i = 0; i < 8; i++) {
            if (groups[i] === 0) {
                if (curLen === 0)
                    curStart = i;
                curLen++;
                if (curLen > bestLen) {
                    bestLen = curLen;
                    bestStart = curStart;
                }
            }
            else {
                curLen = 0;
            }
        }
        if (bestLen < 2) {
            bestStart = 8;
            bestLen = 0;
        }
        let host = "";
        for (let i = 0; i < 8;) {
            if (i === bestStart) {
                host += "::";
                i += bestLen;
                continue;
            }
            if (i > 0 && i !== bestStart + bestLen)
                host += ":";
            // PostgreSQL writes an IPv4 address in an IPv6 one (::ffff:0:0/96 or ::/96) as such.
            if (i === 6 && bestStart === 0 && (bestLen === 6 || (bestLen === 5 && groups[5] === 0xffff))) {
                host += bytes.subarray(16).join(".");
                break;
            }
            host += groups[i].toString(16);
            i++;
        }
        return isCidr || bits !== 128 ? `${host}/${bits}` : host;
    }
    throw new RangeError(`unknown binary inet family ${family}`);
}
function hexNibble(code) {
    if (code >= 48 && code <= 57)
        return code - 48; // '0'-'9'
    if (code >= 97 && code <= 102)
        return code - 87; // 'a'-'f'
    if (code >= 65 && code <= 70)
        return code - 55; // 'A'-'F'
    return -1;
}
function decodeHexBytea(text) {
    const body = text.slice(2);
    if (body.length % 2 !== 0)
        throw new RangeError("invalid hex bytea length");
    const out = new Uint8Array(body.length / 2);
    for (let i = 0; i < out.length; i++) {
        const hi = hexNibble(body.charCodeAt(i * 2));
        const lo = hexNibble(body.charCodeAt(i * 2 + 1));
        if (hi < 0 || lo < 0)
            throw new RangeError("invalid hex bytea digit");
        out[i] = (hi << 4) | lo;
    }
    return out;
}
function decodeTextValue(bytes, oid) {
    const text = decoder.decode(bytes);
    switch (oid) {
        case Oid.BOOL:
            return text === "t" || text === "true";
        case Oid.INT2:
        case Oid.INT4:
        case Oid.OID:
        case Oid.XID:
        case Oid.FLOAT4:
        case Oid.FLOAT8:
            return Number(text);
        case Oid.INT8:
            return exactNumber(BigInt(text));
        case Oid.JSON:
        case Oid.JSONB:
            return JSON.parse(text);
        case Oid.BYTEA:
            return text.startsWith("\\x") ? decodeHexBytea(text) : bytes.slice();
        case Oid.VECTOR: {
            const inner = text.trim().slice(1, -1).trim();
            return inner.length === 0 ? new Float32Array(0) : Float32Array.from(inner.split(",").map(Number));
        }
        default:
            return text;
    }
}
/** An array of `count[0]` elements, each an array of `count[1]` elements, and so on. */
function decodeArray(bytes) {
    const r = new BodyReader(bytes);
    const dimensions = r.i32();
    r.i32(); // whether there are nulls
    const element = r.i32() >>> 0;
    if (dimensions < 0 || dimensions > 6)
        throw new RangeError(`invalid number of array dimensions ${dimensions}`);
    const counts = [];
    let total = dimensions === 0 ? 0 : 1;
    for (let i = 0; i < dimensions; i++) {
        const count = r.i32();
        r.i32(); // lower bound
        if (count < 0)
            throw new RangeError("invalid binary array dimension");
        counts.push(count);
        total *= count;
    }
    if (total * 4 > r.remaining)
        throw new RangeError("truncated binary array");
    const read = (dimension) => {
        const out = [];
        for (let i = 0; i < counts[dimension]; i++) {
            if (dimension < counts.length - 1) {
                out.push(read(dimension + 1));
            }
            else {
                const len = r.i32();
                out.push(len === -1 ? null : decodeValue(r.take(len), element));
            }
        }
        return out;
    };
    const out = total === 0 ? [] : read(0);
    if (!r.done)
        throw new RangeError("trailing bytes in binary array");
    return out;
}
function hex(bytes, separator = "") {
    return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join(separator);
}
function decodeTime(us) {
    const two = (v) => String(v).padStart(2, "0");
    const s = us / 1000000n;
    const rest = us % 1000000n;
    const fraction = rest === 0n ? "" : `.${String(rest).padStart(6, "0").replace(/0+$/, "")}`;
    return `${two(s / 3600n)}:${two((s / 60n) % 60n)}:${two(s % 60n)}${fraction}`;
}
function decodeInterval(view) {
    if (view.byteLength !== 16)
        throw new RangeError("invalid binary interval length");
    const us = view.getBigInt64(0);
    const days = view.getInt32(8);
    const months = view.getInt32(12);
    const parts = [];
    const years = Math.trunc(months / 12);
    const mons = months % 12;
    // PostgreSQL writes "1 day", but "-1 days".
    if (years !== 0)
        parts.push(`${years} ${years === 1 ? "year" : "years"}`);
    if (mons !== 0)
        parts.push(`${mons} ${mons === 1 ? "mon" : "mons"}`);
    if (days !== 0)
        parts.push(`${days} ${days === 1 ? "day" : "days"}`);
    if (us !== 0n || parts.length === 0) {
        const neg = us < 0n;
        const abs = neg ? -us : us;
        parts.push(`${neg ? "-" : ""}${decodeTime(abs)}`);
    }
    return parts.join(" ");
}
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
export function decodeValue(bytes, oid, format = 1) {
    if (format === 0)
        return decodeTextValue(bytes, oid);
    const length = FIXED_LENGTH.get(oid);
    if (length !== undefined && bytes.length !== length) {
        throw new RangeError(`a binary value of type ${oid} has ${bytes.length} bytes, not ${length}`);
    }
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    switch (oid) {
        case Oid.BOOL:
            return bytes[0] !== 0;
        case Oid.INT2:
            return view.getInt16(0);
        case Oid.INT4:
            return view.getInt32(0);
        case Oid.OID:
        case Oid.XID:
            return view.getUint32(0);
        case Oid.INT8:
            return exactNumber(view.getBigInt64(0));
        case Oid.FLOAT4:
            return view.getFloat32(0);
        case Oid.FLOAT8:
            return view.getFloat64(0);
        case Oid.NUMERIC:
            return decodeNumeric(view);
        case Oid.BYTEA:
            return bytes.slice();
        case Oid.UUID:
            return hex(bytes).replace(/^(.{8})(.{4})(.{4})(.{4})/, "$1-$2-$3-$4-");
        case Oid.JSON:
            return JSON.parse(decoder.decode(bytes));
        case Oid.JSONB:
            return JSON.parse(decodeVersioned(bytes));
        case Oid.LTREE:
        case Oid.LQUERY:
        case Oid.LTXTQUERY:
            return decodeVersioned(bytes);
        case Oid.HSTORE:
            return decodeHstore(bytes);
        case Oid.MONEY:
            return decodeMoney(view.getBigInt64(0));
        case Oid.BIT:
        case Oid.VARBIT:
            return decodeBits(bytes);
        case Oid.MACADDR:
        case Oid.MACADDR8:
            return hex(bytes, ":");
        case Oid.TID:
            return `(${view.getUint32(0)},${view.getUint16(4)})`;
        case Oid.POINT:
        case Oid.LSEG:
        case Oid.PATH:
        case Oid.BOX:
        case Oid.POLYGON:
        case Oid.LINE:
        case Oid.CIRCLE:
            return decodeGeometry(bytes, oid);
        case Oid.INET:
            return decodeInet(bytes, false);
        case Oid.CIDR:
            return decodeInet(bytes, true);
        case Oid.DATE: {
            const days = view.getInt32(0);
            if (days === 0x7fffffff)
                return Infinity;
            if (days === -0x80000000)
                return -Infinity;
            return new Date(PG_EPOCH_MS + days * DAY_MS);
        }
        case Oid.TIMESTAMP:
        case Oid.TIMESTAMPTZ: {
            const us = view.getBigInt64(0);
            if (us === 0x7fffffffffffffffn)
                return Infinity;
            if (us === -0x8000000000000000n)
                return -Infinity;
            return new Date(PG_EPOCH_MS + Number((us - (((us % 1000n) + 1000n) % 1000n)) / 1000n));
        }
        case Oid.TIME:
            return decodeTime(view.getBigInt64(0));
        case Oid.INTERVAL:
            return decodeInterval(view);
        case Oid.VECTOR: {
            const out = new Float32Array(view.getUint16(0));
            for (let i = 0; i < out.length; i++)
                out[i] = view.getFloat32(4 + i * 4);
            return out;
        }
    }
    const rangeSubtype = RANGE_SUBTYPE.get(oid);
    if (rangeSubtype !== undefined)
        return decodeRange(bytes, rangeSubtype);
    const multirangeSubtype = MULTIRANGE_SUBTYPE.get(oid);
    if (multirangeSubtype !== undefined)
        return decodeMultirange(bytes, multirangeSubtype);
    return ARRAY_ELEMENT.has(oid) ? decodeArray(bytes) : decoder.decode(bytes);
}
function asBytes(value) {
    if (value instanceof ArrayBuffer)
        return new Uint8Array(value);
    if (ArrayBuffer.isView(value))
        return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
    return undefined;
}
function encodeVector(values) {
    if (values.length > 0xffff)
        throw new RangeError(`vector has ${values.length} dimensions, max is 65535`);
    const out = new DataView(new ArrayBuffer(4 + values.length * 4));
    out.setUint16(0, values.length);
    for (let i = 0; i < values.length; i++)
        out.setFloat32(4 + i * 4, values[i]);
    return new Uint8Array(out.buffer);
}
function arrayText(items, element) {
    const cells = [];
    for (const item of items) {
        if (item === null || item === undefined)
            cells.push("NULL");
        else if (Array.isArray(item) && element !== Oid.JSON && element !== Oid.JSONB)
            cells.push(arrayText(item, element));
        else
            cells.push(`"${valueText(item, element).replace(/["\\]/g, "\\$&")}"`);
    }
    return `{${cells.join(",")}}`;
}
/** `value` as the text PostgreSQL reads for a parameter or array element of type `oid`. */
function valueText(value, oid) {
    if (oid === Oid.JSON || oid === Oid.JSONB) {
        if (typeof value === "string")
            return value;
        const text = JSON.stringify(value);
        if (text === undefined)
            throw new TypeError(`a ${typeof value} has no JSON form`);
        return text;
    }
    switch (typeof value) {
        case "string":
            return value;
        case "number":
        case "bigint":
            return String(value);
        case "boolean":
            return value ? "true" : "false";
        case "object":
            break;
        default:
            throw new TypeError(`a ${typeof value} cannot be a query parameter`);
    }
    if (value instanceof Date) {
        if (Number.isNaN(value.getTime()))
            throw new RangeError("an invalid Date cannot be a query parameter");
        return oid === Oid.DATE ? value.toISOString().slice(0, -14) : value.toISOString();
    }
    if (Array.isArray(value))
        return arrayText(value, ARRAY_ELEMENT.get(oid) ?? Oid.TEXT);
    const bytes = asBytes(value);
    return bytes ? `\\x${hex(bytes)}` : JSON.stringify(value);
}
/**
 * Convert `value` for a parameter the server has given type `oid`.
 *
 * Strings are passed on for PostgreSQL to read, also for `json` and `jsonb`, where a string is taken
 * to be JSON text already. Other values of these types are stringified.
 */
export function encodeParam(value, oid) {
    if (value === null || value === undefined)
        return null;
    if (oid === Oid.VECTOR && (Array.isArray(value) || value instanceof Float32Array || value instanceof Float64Array)) {
        return { data: encodeVector(value), binary: true };
    }
    if (oid === Oid.BYTEA) {
        const bytes = asBytes(value);
        if (bytes)
            return { data: bytes, binary: true };
    }
    const element = ARRAY_ELEMENT.get(oid);
    const typed = ArrayBuffer.isView(value) && !(value instanceof DataView);
    const text = element !== undefined && typed
        ? arrayText(value, element)
        : valueText(value, oid);
    if (text.includes("\0"))
        throw new TypeError("a text parameter cannot contain a NUL character");
    return { data: encoder.encode(text), binary: false };
}
