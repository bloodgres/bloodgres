/**
 * Zero-dependency Node 18+ lifecycle manager for `bloodgres serve` and
 * pure-JS PostgreSQL v3.0 wire-protocol client (TCP + Unix domain sockets).
 *
 * Works standalone without `pg` or any npm package, and exposes connection
 * URLs compatible with Prisma, Drizzle ORM, TypeORM, NestJS, Express, and `pg`.
 */

import { spawn } from "node:child_process";
import fs from "node:fs";
import fsp from "node:fs/promises";
import net from "node:net";
import os from "node:os";
import path from "node:path";

const PROTOCOL_VERSION_3_0 = 196_608;
const SSL_REQUEST_CODE = 80_877_103;
const CANCEL_REQUEST_CODE = 80_877_102;
const MAX_FRAME_BYTES = 256 * 1024 * 1024;
const MAX_OUTBOUND_BYTES = 64 * 1024 * 1024;
const MAX_LOG_BYTES = 16 * 1024;
const SHUTDOWN_GRACE_MS = 5_000;

/**
 * Error raised when Bloodgres returns a PostgreSQL `ErrorResponse` or a wire error occurs.
 */
export class BloodgresError extends Error {
  /**
   * @param {string} code PostgreSQL 5-character SQLSTATE (e.g. "57014", "28P01")
   * @param {string} message Server error message
   * @param {{ detail?: string | null, hint?: string | null, severity?: string, routine?: string | null }} [meta]
   */
  constructor(code, message, meta = {}) {
    const sqlstate = code || "XX000";
    const msg = message || "Bloodgres error";
    const parts = [`[${sqlstate}] ${msg}`];
    if (meta.detail) parts.push(`(detail: ${meta.detail})`);
    if (meta.hint) parts.push(`(hint: ${meta.hint})`);
    super(parts.join(" "));
    this.name = "BloodgresError";
    this.code = sqlstate;
    this.sqlstate = sqlstate;
    this.serverMessage = msg;
    this.detail = meta.detail ?? null;
    this.hint = meta.hint ?? null;
    this.severity = meta.severity ?? "ERROR";
    this.routine = meta.routine ?? null;
  }
}

/**
 * O(N) chunk-queue byte/frame reader over a Node `net.Socket`.
 * Avoids O(N^2) `Buffer.concat` on large responses and copies frames out so
 * multi-MB socket buffers are never pinned by retained `subarray` slices.
 */
class SocketFrameReader {
  /** @param {net.Socket} socket */
  constructor(socket) {
    this.socket = socket;
    /** @type {Buffer[]} */
    this.chunks = [];
    this.headOffset = 0;
    this.bufferedBytes = 0;
    this.ended = false;
    /** @type {Error | null} */
    this.error = null;
    /** @type {Array<{ needed: number, resolve: () => void, reject: (err: Error) => void }>} */
    this.waiters = [];

    socket.on("data", (chunk) => {
      if (chunk.length === 0) return;
      this.chunks.push(chunk);
      this.bufferedBytes += chunk.length;
      this.#flushWaiters();
    });

    socket.on("error", (err) => {
      this.error = err;
      this.#failWaiters(err);
    });

    socket.on("close", () => {
      this.ended = true;
      this.#failWaiters(this.error ?? new Error("PostgreSQL connection closed unexpectedly"));
    });

    socket.on("end", () => {
      this.ended = true;
      this.#failWaiters(this.error ?? new Error("PostgreSQL connection reached EOF"));
    });
  }

  #flushWaiters() {
    while (this.waiters.length > 0 && this.bufferedBytes >= this.waiters[0].needed) {
      const w = this.waiters.shift();
      w.resolve();
    }
  }

  /** @param {Error} err */
  #failWaiters(err) {
    while (this.waiters.length > 0) {
      const w = this.waiters.shift();
      w.reject(err);
    }
  }

  /** @param {number} count @param {number | null} [deadlineMs] */
  async ensure(count, deadlineMs = null) {
    if (this.bufferedBytes >= count) return;
    if (this.error) throw this.error;
    if (this.ended) throw new Error("PostgreSQL connection closed unexpectedly");

    await new Promise((resolve, reject) => {
      let timer = null;
      const waiter = {
        needed: count,
        resolve: () => {
          if (timer) clearTimeout(timer);
          resolve();
        },
        reject: (err) => {
          if (timer) clearTimeout(timer);
          reject(err);
        },
      };
      if (deadlineMs !== null) {
        const remaining = deadlineMs - Date.now();
        if (remaining <= 0) {
          reject(new Error("PostgreSQL read timed out"));
          return;
        }
        timer = setTimeout(() => {
          const idx = this.waiters.indexOf(waiter);
          if (idx >= 0) this.waiters.splice(idx, 1);
          reject(new Error("PostgreSQL read timed out"));
        }, remaining);
        timer.unref();
      }
      this.waiters.push(waiter);
    });
  }

  /**
   * Consumes exactly `count` bytes into a freshly owned `Buffer` and releases
   * any fully drained backing chunks immediately.
   * @param {number} count
   * @returns {Buffer}
   */
  #consume(count) {
    if (count === 0) return Buffer.alloc(0);
    const out = Buffer.allocUnsafe(count);
    let written = 0;
    while (written < count) {
      const head = this.chunks[0];
      const avail = head.length - this.headOffset;
      const take = Math.min(avail, count - written);
      head.copy(out, written, this.headOffset, this.headOffset + take);
      written += take;
      this.headOffset += take;
      this.bufferedBytes -= take;
      if (this.headOffset === head.length) {
        this.chunks.shift();
        this.headOffset = 0;
      }
    }
    return out;
  }

  /** @param {number | null} [deadlineMs] @returns {Promise<number>} */
  async readByte(deadlineMs = null) {
    await this.ensure(1, deadlineMs);
    const head = this.chunks[0];
    const b = head[this.headOffset++];
    this.bufferedBytes--;
    if (this.headOffset === head.length) {
      this.chunks.shift();
      this.headOffset = 0;
    }
    return b;
  }

  /** @param {number | null} [deadlineMs] @returns {Promise<{ type: string, payload: Buffer }>} */
  async readFrame(deadlineMs = null) {
    await this.ensure(5, deadlineMs);
    const header = this.#consume(5);
    const type = String.fromCharCode(header[0]);
    const len = header.readInt32BE(1);
    if (len < 4 || len > MAX_FRAME_BYTES) {
      throw new BloodgresError("08P01", `Invalid PostgreSQL frame length: ${len}`);
    }
    const payloadLen = len - 4;
    await this.ensure(payloadLen, deadlineMs);
    const payload = this.#consume(payloadLen);
    return { type, payload };
  }
}

/**
 * Pure-JS PostgreSQL v3.0 wire-protocol client (zero external dependencies).
 */
export class PgWireClient {
  /**
   * @param {net.Socket} socket
   * @param {SocketFrameReader} reader
   * @param {{ host?: string, port?: number, path?: string }} endpoint
   */
  constructor(socket, reader, endpoint) {
    this.socket = socket;
    this.reader = reader;
    this.endpoint = endpoint;
    /** @type {Record<string, string>} */
    this.serverParameters = {};
    this.backendPid = 0;
    this.backendSecretKey = 0;
    this._hasBackendKey = false;
    this.transactionStatus = "I";
    this.closed = false;
    this._queue = Promise.resolve();
  }

  /**
   * Connects and completes the PostgreSQL v3.0 handshake.
   * Over TCP, sends `SSLRequest -> 'N'`, `StartupMessage`, and handles
   * `AuthenticationCleartextPassword` -> `PasswordMessage` -> `ReadyForQuery`.
   * Over Unix domain sockets (`path`), skips `SSLRequest` and authenticates by OS peer ownership.
   *
   * @param {{
   *   host?: string,
   *   port?: number,
   *   path?: string,
   *   user?: string,
   *   password?: string,
   *   database?: string,
   *   sslRequest?: boolean,
   *   connectTimeoutMs?: number,
   * }} options
   * @returns {Promise<PgWireClient>}
   */
  static async connect(options) {
    const isUds = Boolean(options.path);
    const host = options.host ?? "127.0.0.1";
    const port = options.port;
    const user = validateWireString(options.user ?? "postgres", "username");
    const password = validateWireString(options.password ?? "", "password");
    const database = validateWireString(options.database ?? "postgres", "database");
    const sendSsl = options.sslRequest ?? !isUds;
    const timeoutMs = options.connectTimeoutMs ?? 10_000;
    const deadlineMs = Date.now() + timeoutMs;

    // Attach SocketFrameReader synchronously inside "connect" BEFORE removing onError
    // so no post-connect "error", "data", "end", or "close" event can race or crash Node.
    const { socket, reader } = await new Promise((resolve, reject) => {
      const s = isUds
        ? net.createConnection({ path: options.path })
        : net.createConnection({ host, port });
      if (!isUds) s.setNoDelay(true);

      const timer = setTimeout(() => {
        s.destroy(new Error(`Timed out connecting to Bloodgres after ${timeoutMs} ms`));
      }, timeoutMs);
      timer.unref();

      const onError = (err) => {
        clearTimeout(timer);
        reject(err);
      };
      s.once("error", onError);
      s.once("connect", () => {
        clearTimeout(timer);
        const frameReader = new SocketFrameReader(s);
        s.removeListener("error", onError);
        resolve({ socket: s, reader: frameReader });
      });
    });

    const client = new PgWireClient(
      socket,
      reader,
      isUds ? { path: options.path } : { host, port },
    );

    try {
      await client.#handshake({ user, password, database, sendSsl, deadlineMs });
      return client;
    } catch (err) {
      client.#abort();
      throw err;
    }
  }

  /**
   * @param {{ user: string, password: string, database: string, sendSsl: boolean, deadlineMs: number }} cfg
   */
  async #handshake({ user, password, database, sendSsl, deadlineMs }) {
    if (sendSsl) {
      const sslBuf = Buffer.allocUnsafe(8);
      sslBuf.writeInt32BE(8, 0);
      sslBuf.writeInt32BE(SSL_REQUEST_CODE, 4);
      await writeBuffer(this.socket, sslBuf);

      const reply = await this.reader.readByte(deadlineMs);
      if (reply !== 0x4e /* 'N' */) {
        throw new BloodgresError(
          "0A000",
          `Unexpected SSLRequest response byte: ${String.fromCharCode(reply)} (${reply})`,
        );
      }
    }

    const startup = encodeStartupMessage(user, database);
    await writeBuffer(this.socket, startup);

    let passwordSent = false;
    while (true) {
      const { type, payload } = await this.reader.readFrame(deadlineMs);
      switch (type) {
        case "R": {
          if (payload.length < 4) {
            throw new BloodgresError("08P01", "Truncated Authentication message");
          }
          const authType = payload.readInt32BE(0);
          if (authType === 0) {
            // AuthenticationOk
          } else if (authType === 3) {
            // AuthenticationCleartextPassword
            if (passwordSent) {
              throw new BloodgresError("28P01", "Server requested password twice");
            }
            await writeBuffer(this.socket, encodePasswordMessage(password));
            passwordSent = true;
          } else {
            throw new BloodgresError("0A000", `Unsupported PostgreSQL auth method: ${authType}`);
          }
          break;
        }
        case "S":
          this.#recordParameterStatus(payload);
          break;
        case "K":
          if (payload.length < 8) {
            throw new BloodgresError("08P01", "Truncated BackendKeyData message");
          }
          this.backendPid = payload.readInt32BE(0);
          this.backendSecretKey = payload.readInt32BE(4);
          this._hasBackendKey = true;
          break;
        case "N":
          break;
        case "E":
          throw parseErrorResponse(payload);
        case "Z":
          if (payload.length < 1) {
            throw new BloodgresError("08P01", "Truncated ReadyForQuery message");
          }
          this.transactionStatus = String.fromCharCode(payload[0]);
          return;
        default:
          break;
      }
    }
  }

  /**
   * Executes a SQL statement (or batch) via the PostgreSQL Simple Query protocol.
   * For non-fatal errors, drains through `ReadyForQuery` so the connection stays usable.
   * On timeout, socket error, framing error (`08P01`), or `FATAL`/`PANIC`, invalidates and
   * closes the connection immediately so subsequent calls cannot read stale wire frames.
   *
   * @param {string} sql
   * @param {{ timeoutMs?: number }} [options]
   * @returns {Promise<{
   *   columns: string[],
   *   columnTypeOids: number[],
   *   rows: (string | null)[][],
   *   rowObjects: Record<string, string | null>[],
   *   commandTag: string,
   *   rowCount: number,
   *   scalar: () => string | null,
   * }>}
   */
  query(sql, options = {}) {
    const run = this._queue.then(() => this.#executeQuery(sql, options));
    this._queue = run.catch(() => {});
    return run;
  }

  /** @param {string} sql @param {{ timeoutMs?: number }} options */
  async #executeQuery(sql, options) {
    if (this.closed) {
      throw new Error("PgWireClient is closed");
    }
    const frame = encodeSimpleQuery(sql);
    const deadlineMs =
      typeof options.timeoutMs === "number" && options.timeoutMs > 0
        ? Date.now() + options.timeoutMs
        : null;

    /** @type {string[]} */
    let columns = [];
    /** @type {number[]} */
    let columnTypeOids = [];
    /** @type {(string | null)[][]} */
    let rows = [];
    let commandTag = "";
    /** @type {BloodgresError | null} */
    let pendingError = null;
    let synchronizedReady = false;

    try {
      await writeBuffer(this.socket, frame);

      while (true) {
        let msg;
        try {
          msg = await this.reader.readFrame(deadlineMs);
        } catch (err) {
          if (pendingError) throw pendingError;
          throw err;
        }
        const { type, payload } = msg;
        switch (type) {
          case "T": {
            const desc = parseRowDescription(payload);
            columns = desc.columns;
            columnTypeOids = desc.typeOids;
            rows = [];
            break;
          }
          case "D":
            rows.push(parseDataRow(payload));
            break;
          case "C":
            commandTag = readCString(payload, 0);
            break;
          case "I":
            commandTag = "";
            break;
          case "S":
            this.#recordParameterStatus(payload);
            break;
          case "N":
            break;
          case "E": {
            const err = parseErrorResponse(payload);
            if (!pendingError) {
              pendingError = err;
            }
            if (isFatalSeverity(err.severity)) {
              throw pendingError;
            }
            break;
          }
          case "G":
            // CopyInResponse: there is no data to send, and the server would wait for it.
            await writeBuffer(this.socket, encodeCopyFail("COPY FROM STDIN is not supported by this connector"));
            break;
          case "Z": {
            if (payload.length < 1) {
              throw new BloodgresError("08P01", "Truncated ReadyForQuery message");
            }
            this.transactionStatus = String.fromCharCode(payload[0]);
            synchronizedReady = true;
            if (pendingError) {
              throw pendingError;
            }
            const rowObjects = rows.map((r) => {
              /** @type {Record<string, string | null>} */
              const obj = {};
              for (let i = 0; i < columns.length && i < r.length; i++) {
                // Use Object.defineProperty so a column named "__proto__" is stored safely.
                Object.defineProperty(obj, columns[i], {
                  value: r[i],
                  enumerable: true,
                  writable: true,
                  configurable: true,
                });
              }
              return obj;
            });
            return {
              columns,
              columnTypeOids,
              rows,
              rowObjects,
              commandTag,
              rowCount: rows.length,
              scalar() {
                if (rows.length === 0 || rows[0].length === 0) {
                  throw new Error(`Query returned no scalar value (commandTag=${commandTag})`);
                }
                return rows[0][0];
              },
            };
          }
          default:
            break;
        }
      }
    } catch (err) {
      if (!synchronizedReady || (pendingError && isFatalSeverity(pendingError.severity))) {
        this.#abort();
      }
      throw err;
    }
  }

  /**
   * Executes a SQL statement and returns the PostgreSQL `CommandComplete` tag.
   * @param {string} sql
   * @param {{ timeoutMs?: number }} [options]
   * @returns {Promise<string>}
   */
  async execute(sql, options = {}) {
    const res = await this.query(sql, options);
    return res.commandTag;
  }

  /**
   * Sends an out-of-band PostgreSQL `CancelRequest` on a fresh socket using this
   * session's `BackendKeyData` (`backendPid`, `backendSecretKey`).
   * @param {{ timeoutMs?: number }} [options]
   */
  async cancelQuery(options = {}) {
    if (!this._hasBackendKey) {
      throw new Error("BackendKeyData not received; cannot send CancelRequest");
    }
    const timeoutMs = options.timeoutMs ?? 5_000;
    const frame = Buffer.allocUnsafe(16);
    frame.writeInt32BE(16, 0);
    frame.writeInt32BE(CANCEL_REQUEST_CODE, 4);
    frame.writeInt32BE(this.backendPid, 8);
    frame.writeInt32BE(this.backendSecretKey, 12);

    await new Promise((resolve, reject) => {
      let settled = false;
      const done = (err) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        if (err) reject(err);
        else resolve();
      };

      const s = this.endpoint.path
        ? net.createConnection({ path: this.endpoint.path })
        : net.createConnection({ host: this.endpoint.host, port: this.endpoint.port });

      const timer = setTimeout(() => {
        s.destroy(new Error(`CancelRequest timed out after ${timeoutMs} ms`));
      }, timeoutMs);
      timer.unref();

      s.once("error", (err) => done(err));
      s.once("connect", () => {
        s.end(frame, () => done(null));
      });
    });
  }

  /** Sends PostgreSQL `Terminate` ('X') and closes the socket cleanly. */
  async close() {
    if (this.closed) return;
    this.closed = true;
    try {
      if (!this.socket.destroyed && this.socket.writable && !this.socket.writableEnded) {
        const term = Buffer.from([0x58, 0x00, 0x00, 0x00, 0x04]);
        await new Promise((resolve) => {
          let finished = false;
          const finish = () => {
            if (finished) return;
            finished = true;
            resolve();
          };
          this.socket.once("close", finish);
          this.socket.once("error", finish);
          this.socket.end(term, finish);
        });
      }
    } catch {
      // Best-effort terminate.
    } finally {
      this.socket.destroy();
    }
  }

  #abort() {
    this.closed = true;
    this.socket.destroy();
  }

  /** @param {Buffer} payload */
  #recordParameterStatus(payload) {
    const nul = payload.indexOf(0);
    if (nul < 0) return;
    const key = payload.subarray(0, nul).toString("utf8");
    const val = readCString(payload, nul + 1);
    this.serverParameters[key] = val;
  }
}

/**
 * Lifecycle manager for a `bloodgres serve` subprocess.
 */
export class BloodgresServer {
  /**
   * @param {import("node:child_process").ChildProcess} child
   * @param {Promise<number | null>} exitPromise
   * @param {{
   *   host: string,
   *   port: number,
   *   username: string,
   *   password: string,
   *   database: string,
   *   tcpUrl: string,
   *   udsUrl: string,
   *   databaseUrl: string,
   *   socketDir: string | null,
   * }} info
   */
  constructor(child, exitPromise, info) {
    this._child = child;
    this._exitPromise = exitPromise;
    this._closed = false;
    this.host = info.host;
    this.port = info.port;
    this.username = info.username;
    this.password = info.password;
    this.database = info.database;
    this.tcpUrl = info.tcpUrl;
    this.udsUrl = info.udsUrl;
    this.databaseUrl = info.databaseUrl;
    this.socketDir = info.socketDir;
  }

  /**
   * Starts a `bloodgres serve` instance.
   *
   * @param {{
   *   memory?: boolean,
   *   dir?: string | null,
   *   database?: string | null,
   *   databases?: string[],
   *   binPath?: string | null,
   *   startupTimeoutMs?: number,
   * }} [options]
   * @returns {Promise<BloodgresServer>}
   */
  static async start(options = {}) {
    const bin = resolveBinary(options.binPath ?? null);
    const dir = options.dir ?? null;
    const dbs = [];
    if (options.database !== undefined && options.database !== null) {
      if (typeof options.database !== "string" || options.database === "" || options.database.includes("\0")) {
        throw new Error("Database name must be non-empty and must not contain NUL");
      }
      dbs.push(options.database);
    }
    if (Array.isArray(options.databases)) {
      for (const db of options.databases) {
        if (typeof db !== "string" || db === "" || db.includes("\0")) {
          throw new Error("Database name must be non-empty and must not contain NUL");
        }
        if (!dbs.includes(db)) dbs.push(db);
      }
    }

    const readyDir = await fsp.mkdtemp(path.join(os.tmpdir(), "bloodgres-js-"));
    const readyFile = path.join(readyDir, "ready.env");

    const args = ["serve"];
    if (dir) {
      args.push("--dir", path.resolve(dir));
    } else if (options.memory !== false) {
      args.push("--memory");
    }
    for (const db of dbs) {
      args.push("--db", db);
    }
    args.push("--ready-file", readyFile);

    const timeoutMs = options.startupTimeoutMs ?? 15_000;
    const deadline = Date.now() + timeoutMs;

    let child = null;
    let exited = false;
    let exitCode = null;
    let exitSignal = null;
    let spawnError = null;
    let exitPromise = Promise.resolve(null);
    let started = false;

    try {
      try {
        await fsp.chmod(readyDir, 0o700);
      } catch {
        // Windows does not enforce POSIX mode bits.
      }

      child = spawn(bin, args, {
        stdio: ["ignore", "pipe", "pipe"],
      });

      const logChunks = [];
      let logBytes = 0;
      const capture = (chunk) => {
        if (logBytes >= MAX_LOG_BYTES) return;
        const slice = chunk.subarray(0, MAX_LOG_BYTES - logBytes);
        logChunks.push(slice);
        logBytes += slice.length;
      };
      child.stdout?.on("data", capture);
      child.stderr?.on("data", capture);

      exitPromise = new Promise((resolve) => {
        child.once("error", (err) => {
          spawnError = err;
          exited = true;
          resolve(null);
        });
        child.once("exit", (code, signal) => {
          exited = true;
          exitCode = code;
          exitSignal = signal;
          resolve(code);
        });
      });

      let readyMap = null;
      while (Date.now() < deadline) {
        if (spawnError) {
          throw new Error(`Failed to spawn bloodgres (${bin}): ${spawnError.message}`);
        }
        if (fs.existsSync(readyFile)) {
          try {
            const text = await fsp.readFile(readyFile, "utf8");
            const parsed = parseKeyValues(text);
            if (parsed.TCP_URL && parsed.PORT) {
              readyMap = parsed;
              break;
            }
          } catch {
            // Retry transient readFile error during atomic ready-file rename.
          }
        }
        if (exited) {
          throw new Error(
            `bloodgres serve exited prematurely (code=${exitCode}, signal=${exitSignal})${formatLogs(logChunks)}`,
          );
        }
        await sleep(10);
      }

      if (!readyMap) {
        throw new Error(
          `Timed out after ${timeoutMs} ms waiting for bloodgres ready-file${formatLogs(logChunks)}`,
        );
      }

      const tcpUrl = readyMap.TCP_URL;
      const udsUrl = readyMap.UDS_URL || tcpUrl;
      const databaseUrl = readyMap.DATABASE_URL || udsUrl;
      const port = Number.parseInt(readyMap.PORT, 10);
      if (!Number.isInteger(port) || port < 1 || port > 65_535) {
        throw new Error(`Invalid PORT emitted in ready-file: ${readyMap.PORT}`);
      }

      const parsedTcp = new URL(tcpUrl);
      const username = decodeURIComponent(parsedTcp.username || "postgres");
      const password = decodeURIComponent(parsedTcp.password || "");
      const host = parsedTcp.hostname || "127.0.0.1";
      const parsedDb =
        parsedTcp.pathname && parsedTcp.pathname.length > 1
          ? decodeURIComponent(parsedTcp.pathname.slice(1))
          : dbs[0] || "postgres";

      let socketDir = null;
      try {
        const parsedUds = new URL(udsUrl);
        socketDir = parsedUds.searchParams.get("host");
      } catch {
        socketDir = null;
      }

      started = true;
      return new BloodgresServer(child, exitPromise, {
        host,
        port,
        username,
        password,
        database: parsedDb,
        tcpUrl,
        udsUrl,
        databaseUrl,
        socketDir,
      });
    } finally {
      if (!started && child && !exited) {
        child.kill("SIGKILL");
        await exitPromise;
      }
      await fsp.rm(readyDir, { recursive: true, force: true }).catch(() => {});
    }
  }

  /**
   * Starts an ephemeral in-memory Bloodgres server.
   * @param {string} [database="postgres"]
   * @param {Omit<Parameters<typeof BloodgresServer.start>[0], "memory" | "dir" | "database">} [options]
   */
  static inMemory(database = "postgres", options = {}) {
    return BloodgresServer.start({ ...options, memory: true, dir: null, database });
  }

  /**
   * Starts a durable Bloodgres server backed by `dir`.
   * @param {string} dir
   * @param {string} [database="postgres"]
   * @param {Omit<Parameters<typeof BloodgresServer.start>[0], "memory" | "dir" | "database">} [options]
   */
  static open(dir, database = "postgres", options = {}) {
    return BloodgresServer.start({ ...options, memory: false, dir, database });
  }

  /** Connection string recommended for Prisma (`DATABASE_URL`). */
  get prismaUrl() {
    return this.tcpUrl;
  }

  /** Connection string recommended for Drizzle ORM / `pg` / TypeORM. */
  get drizzleUrl() {
    return this.tcpUrl;
  }

  /** Whether the underlying `bloodgres serve` process is still running. */
  get isAlive() {
    return this._child.exitCode === null && this._child.signalCode === null;
  }

  /**
   * Opens an authenticated loopback TCP `PgWireClient`.
   * @param {string} [database]
   */
  connect(database = this.database) {
    return PgWireClient.connect({
      host: this.host,
      port: this.port,
      user: this.username,
      password: this.password,
      database,
      sslRequest: true,
    });
  }

  /**
   * Opens a Unix domain socket `PgWireClient` (Linux/macOS; falls back to TCP if unavailable).
   * @param {string} [database]
   */
  connectUds(database = this.database) {
    if (!this.socketDir || process.platform === "win32") {
      return this.connect(database);
    }
    const socketPath = path.join(this.socketDir, `.s.PGSQL.${this.port}`);
    return PgWireClient.connect({
      path: socketPath,
      user: this.username,
      database,
      sslRequest: false,
    });
  }

  /**
   * Gracefully shuts down `bloodgres serve` via `SIGTERM` (triggering a clean checkpoint for
   * `--dir` databases) and awaits process exit.
   */
  async close() {
    if (this._closed) return;
    this._closed = true;
    if (this._child.exitCode !== null || this._child.signalCode !== null) {
      await this._exitPromise;
      return;
    }

    this._child.kill("SIGTERM");
    let killTimer;
    const timeout = new Promise((resolve) => {
      killTimer = setTimeout(() => {
        if (this._child.exitCode === null && this._child.signalCode === null) {
          this._child.kill("SIGKILL");
        }
        resolve();
      }, SHUTDOWN_GRACE_MS);
      killTimer.unref();
    });

    await Promise.race([this._exitPromise, timeout]);
    clearTimeout(killTimer);
    await this._exitPromise;
  }

  /** Supports Node 20+ Explicit Resource Management (`await using bg = ...`). */
  async [Symbol.asyncDispose]() {
    await this.close();
  }

  /** Safe summary with credentials redacted. */
  toString() {
    return `BloodgresServer(host=${this.host}, port=${this.port}, database=${this.database}, alive=${this.isAlive})`;
  }
}

// --- Binary Resolution & Wire Encoding Helpers ---

/** @param {string} value @param {string} label */
function validateWireString(value, label) {
  if (typeof value !== "string") {
    throw new BloodgresError("22023", `Expected string for PostgreSQL ${label}`);
  }
  if (value.includes("\0")) {
    throw new BloodgresError("22021", `Embedded NUL byte not permitted in PostgreSQL ${label}`);
  }
  return value;
}

/** @param {string} severity */
function isFatalSeverity(severity) {
  return severity === "FATAL" || severity === "PANIC";
}

/** @param {string | null} explicitPath */
function resolveBinary(explicitPath) {
  if (explicitPath) {
    if (isExecutable(explicitPath)) return explicitPath;
    throw new Error(`Configured bloodgres binary is not executable: ${explicitPath}`);
  }
  const envBin = process.env.BLOODGRES_BIN?.trim();
  if (envBin) {
    if (isExecutable(envBin)) return envBin;
    throw new Error(`BLOODGRES_BIN points to a non-executable path: ${envBin}`);
  }
  const exe = process.platform === "win32" ? "bloodgres.exe" : "bloodgres";
  const pathDirs = (process.env.PATH || "").split(path.delimiter).filter(Boolean);
  for (const dir of pathDirs) {
    const candidate = path.join(dir, exe);
    if (isExecutable(candidate)) return candidate;
  }
  const fallbacks = [
    path.resolve("target/release", exe),
    path.resolve("target/debug", exe),
    path.resolve("../../target/release", exe),
    path.resolve("../../target/debug", exe),
  ];
  for (const candidate of fallbacks) {
    if (isExecutable(candidate)) return candidate;
  }
  throw new Error(
    "Could not locate 'bloodgres' binary. Set BLOODGRES_BIN, pass binPath, or add bloodgres to PATH.",
  );
}

/** @param {string} filePath */
function isExecutable(filePath) {
  try {
    const st = fs.statSync(filePath);
    if (!st.isFile()) return false;
    fs.accessSync(filePath, process.platform === "win32" ? fs.constants.F_OK : fs.constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

/** @param {string} text */
function parseKeyValues(text) {
  /** @type {Record<string, string>} */
  const map = {};
  for (const line of text.split(/\r?\n/)) {
    const eq = line.indexOf("=");
    if (eq > 0) {
      map[line.slice(0, eq).trim()] = line.slice(eq + 1).trim();
    }
  }
  return map;
}

/** @param {Buffer[]} chunks */
function formatLogs(chunks) {
  if (chunks.length === 0) return "";
  const raw = Buffer.concat(chunks).toString("utf8").trim();
  if (!raw) return "";
  const redacted = raw.replace(/(postgres:\/\/[^:\s]+:)[^@\s]+(@)/g, "$1***$2");
  return `\n--- bloodgres output ---\n${redacted}`;
}

/** @param {net.Socket} socket @param {Buffer} buf */
function writeBuffer(socket, buf) {
  return new Promise((resolve, reject) => {
    socket.write(buf, (err) => (err ? reject(err) : resolve()));
  });
}

/** @param {string} user @param {string} database */
function encodeStartupMessage(user, database) {
  validateWireString(user, "username");
  validateWireString(database, "database");
  const parts = [
    Buffer.from([0, 3, 0, 0]), // protocol 3.0 (196608)
    cstr("user"),
    cstr(user),
    cstr("database"),
    cstr(database),
    cstr("client_encoding"),
    cstr("UTF8"),
    Buffer.from([0]),
  ];
  const body = Buffer.concat(parts);
  if (body.length > MAX_OUTBOUND_BYTES - 4) {
    throw new BloodgresError("54000", "StartupMessage exceeds 64 MiB wire limit");
  }
  const frame = Buffer.allocUnsafe(4 + body.length);
  frame.writeInt32BE(4 + body.length, 0);
  body.copy(frame, 4);
  return frame;
}

/** @param {string} password */
function encodePasswordMessage(password) {
  validateWireString(password, "password");
  const pw = Buffer.from(password, "utf8");
  if (pw.length > MAX_OUTBOUND_BYTES - 5) {
    throw new BloodgresError("54000", "PasswordMessage exceeds 64 MiB wire limit");
  }
  const frame = Buffer.allocUnsafe(1 + 4 + pw.length + 1);
  frame[0] = 0x70; // 'p'
  frame.writeInt32BE(4 + pw.length + 1, 1);
  pw.copy(frame, 5);
  frame[frame.length - 1] = 0;
  return frame;
}

/** @param {string} sql */
function encodeSimpleQuery(sql) {
  validateWireString(sql, "sql");
  const body = Buffer.from(sql, "utf8");
  if (body.length > MAX_OUTBOUND_BYTES - 5) {
    throw new BloodgresError("54000", "Query exceeds 64 MiB wire limit");
  }
  const frame = Buffer.allocUnsafe(1 + 4 + body.length + 1);
  frame[0] = 0x51; // 'Q'
  frame.writeInt32BE(4 + body.length + 1, 1);
  body.copy(frame, 5);
  frame[frame.length - 1] = 0;
  return frame;
}

/** @param {string} reason */
function encodeCopyFail(reason) {
  const body = cstr(reason);
  const head = Buffer.allocUnsafe(5);
  head[0] = 0x66; // 'f'
  head.writeInt32BE(4 + body.length, 1);
  return Buffer.concat([head, body]);
}

/** @param {string} s */
function cstr(s) {
  const b = Buffer.from(s, "utf8");
  return Buffer.concat([b, Buffer.from([0])]);
}

/** @param {Buffer} buf @param {number} offset */
function readCString(buf, offset) {
  if (offset >= buf.length) return "";
  const nul = buf.indexOf(0, offset);
  const end = nul >= 0 ? nul : buf.length;
  return buf.subarray(offset, end).toString("utf8");
}

/** @param {Buffer} payload */
function parseRowDescription(payload) {
  if (payload.length < 2) {
    throw new BloodgresError("08P01", "Truncated RowDescription header");
  }
  const columns = [];
  const typeOids = [];
  const count = payload.readUInt16BE(0);
  let pos = 2;
  for (let i = 0; i < count; i++) {
    if (pos >= payload.length) {
      throw new BloodgresError("08P01", `Truncated RowDescription column list at index ${i}`);
    }
    const nul = payload.indexOf(0, pos);
    if (nul < 0 || payload.length - (nul + 1) < 18) {
      throw new BloodgresError("08P01", `Truncated RowDescription metadata at index ${i}`);
    }
    columns.push(payload.subarray(pos, nul).toString("utf8"));
    typeOids.push(payload.readUInt32BE(nul + 1 + 6));
    pos = nul + 1 + 18;
  }
  return { columns, typeOids };
}

/** @param {Buffer} payload */
function parseDataRow(payload) {
  if (payload.length < 2) {
    throw new BloodgresError("08P01", "Truncated DataRow header");
  }
  /** @type {(string | null)[]} */
  const row = [];
  const count = payload.readUInt16BE(0);
  let pos = 2;
  for (let i = 0; i < count; i++) {
    if (payload.length - pos < 4) {
      throw new BloodgresError("08P01", `Truncated DataRow field length at column ${i}`);
    }
    const len = payload.readInt32BE(pos);
    pos += 4;
    if (len === -1) {
      row.push(null);
    } else if (len < -1 || len > payload.length - pos) {
      throw new BloodgresError("08P01", `Invalid DataRow field length ${len} at column ${i}`);
    } else {
      row.push(payload.subarray(pos, pos + len).toString("utf8"));
      pos += len;
    }
  }
  return row;
}

/** @param {Buffer} payload */
function parseErrorResponse(payload) {
  let code = "XX000";
  let message = "Unknown PostgreSQL error";
  let detail = null;
  let hint = null;
  let severity = "ERROR";
  let routine = null;
  let sawNonLocalizedSeverity = false;

  let pos = 0;
  while (pos < payload.length) {
    const fieldType = payload[pos++];
    if (fieldType === 0) break;
    const nul = payload.indexOf(0, pos);
    if (nul < 0) break;
    const val = payload.subarray(pos, nul).toString("utf8");
    pos = nul + 1;
    switch (String.fromCharCode(fieldType)) {
      case "C":
        code = val;
        break;
      case "M":
        message = val;
        break;
      case "D":
        detail = val;
        break;
      case "H":
        hint = val;
        break;
      case "V":
        severity = val;
        sawNonLocalizedSeverity = true;
        break;
      case "S":
        if (!sawNonLocalizedSeverity) {
          severity = val;
        }
        break;
      case "R":
        routine = val;
        break;
      default:
        break;
    }
  }
  return new BloodgresError(code, message, { detail, hint, severity, routine });
}

/** @param {number} ms */
function sleep(ms) {
  return new Promise((resolve) => {
    const t = setTimeout(resolve, ms);
    t.unref();
  });
}

/** Internal wire decoders exported for unit/regression testing. */
export const _wireInternals = Object.freeze({
  parseRowDescription,
  parseDataRow,
  parseErrorResponse,
});
