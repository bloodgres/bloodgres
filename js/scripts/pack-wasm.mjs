// Rearrange a WebAssembly module so that it compresses better, without changing what it does.
//
//   node js/scripts/pack-wasm.mjs IN.wasm OUT.wasm
//
// wasm-opt makes the module small; this makes it small after gzip, which sees only the last 32 KiB:
//
//   - The functions called most often get the indices 0 to 127, which take one byte in a call. The
//     others are put behind functions that they have much in common with.
//   - In each function the locals used most often come first among those of their type, and every load
//     and store has the alignment of its width, which is only a hint. So like code has like bytes.
//   - Data segments less than MAX_GAP bytes apart are joined. wasm-opt splits data at every run of
//     zeros, and the segment headers cost more than the zeros do.
//
// Anything in the module this does not know is an error, never a guess. The result depends on the
// input alone.
import { readFileSync, writeFileSync } from "node:fs";

const HOT = 128;
const MAX_GAP = 256;
const GRAM = 6;
const WINDOW = 32000;
const MAX_HOLDERS = 400;

// log2 of the width of the instructions 0x28 (i32.load) to 0x3e (i64.store32).
const WIDTH = [2, 3, 2, 3, 0, 0, 1, 1, 0, 0, 1, 1, 2, 2, 2, 3, 2, 3, 0, 1, 0, 1, 2];
const VALUE_TYPES = [0x7f, 0x7e, 0x7d, 0x7c, 0x7b]; // i32, i64, f32, f64, v128

const SECTION = { custom: 0, type: 1, import: 2, func: 3, global: 6, export: 7, start: 8, elem: 9, dataCount: 12, code: 10, data: 11 };

class Reader {
  constructor(bytes, at = 0, end = bytes.length) {
    this.bytes = bytes;
    this.at = at;
    this.end = end;
  }

  byte() {
    if (this.at >= this.end) throw new Error(`unexpected end at ${this.at}`);
    return this.bytes[this.at++];
  }

  u32() {
    let value = 0;
    for (let shift = 0; shift < 35; shift += 7) {
      const b = this.byte();
      value += (b & 0x7f) * 2 ** shift;
      if (b < 0x80) {
        if (value > 0xffffffff) break;
        return value;
      }
    }
    throw new Error(`bad LEB128 number before ${this.at}`);
  }

  /** A signed number of up to 64 bits, as a BigInt. */
  signed() {
    let value = 0n;
    for (let shift = 0n; shift < 70n; shift += 7n) {
      const b = this.byte();
      value |= BigInt(b & 0x7f) << shift;
      if (b < 0x80) return BigInt.asIntN(Number(shift) + 7, value);
    }
    throw new Error(`bad LEB128 number before ${this.at}`);
  }

  skip(n) {
    this.at += n;
    if (this.at > this.end) throw new Error(`unexpected end at ${this.end}`);
  }

  take(n) {
    this.skip(n);
    return this.bytes.subarray(this.at - n, this.at);
  }
}

class Writer {
  constructor() {
    this.chunks = [];
    this.length = 0;
  }

  raw(bytes) {
    this.chunks.push(bytes);
    this.length += bytes.length;
    return this;
  }

  u32(value) {
    const out = [];
    do {
      const low = value % 128;
      value = Math.floor(value / 128);
      out.push(value > 0 ? low | 0x80 : low);
    } while (value > 0);
    return this.raw(Uint8Array.from(out));
  }

  i32(value) {
    const out = [];
    for (;;) {
      const low = value & 0x7f;
      value >>= 7;
      const last = (value === 0 && (low & 0x40) === 0) || (value === -1 && (low & 0x40) !== 0);
      out.push(last ? low : low | 0x80);
      if (last) return this.raw(Uint8Array.from(out));
    }
  }

  finish() {
    const out = new Uint8Array(this.length);
    let at = 0;
    for (const chunk of this.chunks) {
      out.set(chunk, at);
      at += chunk.length;
    }
    return out;
  }
}

/** Skip the immediates of the instruction `op`, reporting function indices with `onFunc(start, index)`. */
function skipImmediates(r, op, onFunc) {
  const memarg = () => {
    if (r.u32() >= 64) throw new Error("multiple memories are not supported");
    r.u32();
  };
  if (op === 0x10 || op === 0x12 || op === 0xd2) { // call, return_call, ref.func
    const start = r.at;
    onFunc(start, r.u32());
  } else if (op >= 0x02 && op <= 0x04) r.signed(); // block, loop, if
  else if (op === 0x0c || op === 0x0d || (op >= 0x20 && op <= 0x26)) r.u32(); // br, br_if, variables, table.get/set
  else if (op === 0x0e) for (let n = r.u32() + 1; n > 0; n--) r.u32(); // br_table
  else if (op === 0x11 || op === 0x13) r.u32(), r.u32(); // call_indirect, return_call_indirect
  else if (op === 0x1c) for (let n = r.u32(); n > 0; n--) r.signed(); // select with types
  else if (op >= 0x28 && op <= 0x3e) memarg();
  else if (op === 0x3f || op === 0x40 || op === 0x41 || op === 0x42 || op === 0xd0) r.signed(); // memory.size/grow, constants, ref.null
  else if (op === 0x43) r.skip(4);
  else if (op === 0x44) r.skip(8);
  else if (op === 0xfc) {
    const sub = r.u32();
    if (sub === 8 || sub === 9) throw new Error("memory.init and data.drop are not supported");
    if (sub > 17) throw new Error(`unknown instruction 0xfc ${sub}`);
    if (sub === 10 || sub === 12 || sub === 14) r.u32(), r.u32(); // memory.copy, table.init, table.copy
    else if (sub >= 11) r.u32(); // memory.fill, elem.drop, table.grow/size/fill
  } else if (op === 0xfd) {
    const sub = r.u32();
    if (sub > 255) throw new Error(`unknown instruction 0xfd ${sub}`);
    if (sub <= 11 || sub === 92 || sub === 93) memarg();
    else if (sub === 12 || sub === 13) r.skip(16); // v128.const, i8x16.shuffle
    else if (sub >= 21 && sub <= 34) r.skip(1); // extract and replace lanes
    else if (sub >= 84 && sub <= 91) memarg(), r.skip(1); // load and store lanes
  } else if (!(op <= 0x01 || op === 0x05 || op === 0x0b || op === 0x0f || op === 0x1a || op === 0x1b || (op >= 0x45 && op <= 0xc4) || op === 0xd1)) {
    throw new Error(`unknown instruction 0x${op.toString(16)} before ${r.at}`);
  }
}

/** Read one expression to its end and return where function indices are in it: `[start, end, index]`. */
function readExpression(r) {
  const refs = [];
  for (let depth = 1; depth > 0;) {
    const op = r.byte();
    if (op >= 0x02 && op <= 0x04) depth++;
    else if (op === 0x0b) depth--;
    skipImmediates(r, op, (start, index) => refs.push([start, r.at, index]));
  }
  return refs;
}

/** How many parameters each function type has. */
function paramCounts(bytes) {
  const r = new Reader(bytes);
  return Array.from({ length: r.u32() }, () => {
    if (r.byte() !== 0x60) throw new Error("only function types are supported");
    const count = r.u32();
    r.skip(count);
    r.skip(r.u32());
    return count;
  });
}

/** A function body with its locals in the order of how often they are used, and plain alignments. */
function tidyBody(bytes, params) {
  const r = new Reader(bytes);
  const types = [];
  for (let n = r.u32(); n > 0; n--) {
    const count = r.u32();
    const type = VALUE_TYPES.indexOf(r.byte());
    if (type < 0) throw new Error("a local of an unknown type");
    for (let i = 0; i < count; i++) types.push(type);
  }
  const start = r.at;
  const uses = new Array(types.length).fill(0);
  const first = new Array(types.length).fill(0);
  const edits = []; // [start, end, local or -1, alignment]
  for (let depth = 1; depth > 0;) {
    const op = r.byte();
    if (op >= 0x02 && op <= 0x04) depth++;
    else if (op === 0x0b) depth--;
    const at = r.at;
    if (op >= 0x20 && op <= 0x22) { // local.get, local.set, local.tee
      const local = r.u32() - params;
      if (local < 0) continue;
      if (uses[local]++ === 0) first[local] = at;
      edits.push([at, r.at, local, 0]);
    } else if (op >= 0x28 && op <= 0x3e) {
      if (r.u32() >= 64) throw new Error("multiple memories are not supported");
      edits.push([at, r.at, -1, WIDTH[op - 0x28]]);
      r.u32();
    } else skipImmediates(r, op, () => {});
  }
  const order = types.map((_, i) => i)
    .sort((a, b) => types[a] - types[b] || uses[b] - uses[a] || first[a] - first[b] || a - b);
  const newLocal = new Array(types.length);
  order.forEach((old, i) => newLocal[old] = i + params);

  const groups = VALUE_TYPES.map((type, i) => [types.filter((t) => t === i).length, type]).filter(([count]) => count > 0);
  const out = new Writer().u32(groups.length);
  for (const [count, type] of groups) out.u32(count).raw(Uint8Array.of(type));
  let from = start;
  for (const [at, end, local, align] of edits) {
    out.raw(bytes.subarray(from, at)).u32(local < 0 ? align : newLocal[local]);
    from = end;
  }
  return out.raw(bytes.subarray(from)).finish();
}

/** Copy bytes `from` to `to`, with the function indices at `refs` replaced. */
function copyRenumbered(out, bytes, from, to, refs, newIndex) {
  for (const [start, end, index] of refs) {
    out.raw(bytes.subarray(from, start)).u32(newIndex[index]);
    from = end;
  }
  out.raw(bytes.subarray(from, to));
}

function compareBytes(a, b, n) {
  for (let i = 0; i < n; i++) {
    const d = (a[i] ?? -1) - (b[i] ?? -1);
    if (d !== 0) return d;
  }
  return 0;
}

/**
 * The functions in their new order, as old indices. Always next is the one that shares the most with
 * what gzip still sees then: the runs of GRAM bytes that it has in common with the last WINDOW bytes,
 * for its length. Runs found in only one function or in very many say nothing.
 */
function orderFunctions(bodies, calls) {
  const byCalls = bodies.map((_, i) => i).sort((a, b) => calls[b] - calls[a] || a - b);
  const order = byCalls.slice(0, HOT);
  const left = new Set(byCalls.slice(HOT).sort((a, b) => a - b));

  const grams = bodies.map(({ bytes }) => {
    const found = new Set();
    for (let i = 0; i + GRAM <= bytes.length; i++) {
      let hash = 0x811c9dc5;
      for (let k = 0; k < GRAM; k++) hash = Math.imul(hash ^ bytes[i + k], 0x01000193);
      found.add(hash >>> 0);
    }
    return found;
  });
  const holders = new Map(); // gram -> the functions in `left` with it
  for (const f of left) {
    for (const gram of grams[f]) {
      if (holders.has(gram)) holders.get(gram).push(f);
      else holders.set(gram, [f]);
    }
  }
  for (const [gram, list] of holders) if (list.length < 2 || list.length > MAX_HOLDERS) holders.delete(gram);
  const telling = grams.map((found) => [...found].filter((gram) => holders.has(gram)));

  const shared = new Int32Array(bodies.length); // how many grams of the function are in the window
  const weight = bodies.map(({ bytes }) => Math.round((bytes.length + 30) ** 0.8));
  const inWindow = new Map(); // gram -> how many functions of the window have it
  const window = [];
  let size = 0;
  const count = (f, by) => {
    size += by * bodies[f].bytes.length;
    for (const gram of telling[f]) {
      const before = inWindow.get(gram) ?? 0;
      inWindow.set(gram, before + by);
      if (before === 0 || before + by === 0) for (const other of holders.get(gram)) shared[other] += by;
    }
  };
  const enter = (f) => {
    window.push(f);
    count(f, 1);
    while (size > WINDOW && window.length > 1) count(window.shift(), -1);
  };

  order.forEach(enter);
  while (left.size > 0) {
    let best = -1;
    let bestScore = -1;
    for (const f of left) {
      const score = shared[f] / weight[f];
      if (score > bestScore) best = f, bestScore = score;
    }
    left.delete(best);
    order.push(best);
    enter(best);
  }
  return order;
}

function joinData(r) {
  const segments = [];
  for (let n = r.u32(); n > 0; n--) {
    if (r.u32() !== 0) throw new Error("only active data segments of memory 0 are supported");
    if (r.byte() !== 0x41) throw new Error("only data segments at constant addresses are supported");
    const at = Number(r.signed()) >>> 0;
    if (r.byte() !== 0x0b) throw new Error("only data segments at constant addresses are supported");
    const bytes = r.take(r.u32());
    if (bytes.length > 0) segments.push({ at, bytes });
  }
  segments.sort((a, b) => a.at - b.at);
  const joined = [];
  for (const { at, bytes } of segments) {
    const last = joined.at(-1);
    const gap = last ? at - (last.at + last.bytes.length) : Infinity;
    if (gap < 0) throw new Error("data segments overlap");
    // Memory is zero until data is put there, so zeros can go in between.
    if (gap <= MAX_GAP) last.bytes.raw(new Uint8Array(gap)).raw(bytes);
    else joined.push({ at, bytes: new Writer().raw(bytes) });
  }
  const out = new Writer().u32(joined.length);
  for (const { at, bytes } of joined) {
    out.u32(0).raw(Uint8Array.of(0x41)).i32(at | 0).raw(Uint8Array.of(0x0b)).u32(bytes.length).raw(bytes.finish());
  }
  return { body: out.finish(), count: joined.length };
}

function packWasm(input) {
  const r = new Reader(input);
  const header = r.take(8);
  if (compareBytes(header, [0, 0x61, 0x73, 0x6d, 1, 0, 0, 0], 8) !== 0) throw new Error("not a WebAssembly module");
  const sections = [];
  while (r.at < r.end) {
    const id = r.byte();
    const body = r.take(r.u32());
    if (id === SECTION.custom) continue; // names and such, which mean nothing to the engine
    if (id > 12) throw new Error(`unknown section ${id}`);
    if (sections.some((s) => s.id === id)) throw new Error(`section ${id} appears twice`);
    sections.push({ id, body });
  }
  const section = (id) => sections.find((s) => s.id === id);
  if (section(SECTION.import)) throw new Error("the module has imports");

  const funcReader = new Reader(section(SECTION.func).body);
  const types = Array.from({ length: funcReader.u32() }, () => funcReader.u32());
  const codeReader = new Reader(section(SECTION.code).body);
  if (codeReader.u32() !== types.length) throw new Error("the function and code sections differ in length");
  const calls = new Array(types.length).fill(0);
  const params = paramCounts(section(SECTION.type).body);
  const bodies = types.map((type) => {
    const bytes = tidyBody(codeReader.take(codeReader.u32()), params[type]);
    const b = new Reader(bytes);
    for (let n = b.u32(); n > 0; n--) b.u32(), b.byte(); // locals
    const refs = readExpression(b);
    if (b.at !== b.end) throw new Error("a function goes on after its end");
    for (const [, , index] of refs) calls[index]++;
    return { bytes, refs };
  });

  const order = orderFunctions(bodies, calls);
  const newIndex = new Array(order.length);
  order.forEach((old, index) => newIndex[old] = index);

  const data = section(SECTION.data) && joinData(new Reader(section(SECTION.data).body));

  const rewrite = {
    [SECTION.func]: () => {
      const out = new Writer().u32(order.length);
      for (const old of order) out.u32(types[old]);
      return out.finish();
    },
    [SECTION.code]: () => {
      const out = new Writer().u32(order.length);
      for (const old of order) {
        const { bytes, refs } = bodies[old];
        const body = new Writer();
        copyRenumbered(body, bytes, 0, bytes.length, refs, newIndex);
        out.u32(body.length).raw(body.finish());
      }
      return out.finish();
    },
    [SECTION.global]: (bytes) => {
      const g = new Reader(bytes);
      const refs = [];
      for (let n = g.u32(); n > 0; n--) {
        g.signed(); // type
        g.byte(); // mutability
        refs.push(...readExpression(g));
      }
      const out = new Writer();
      copyRenumbered(out, bytes, 0, bytes.length, refs, newIndex);
      return out.finish();
    },
    [SECTION.export]: (bytes) => {
      const e = new Reader(bytes);
      const refs = [];
      for (let n = e.u32(); n > 0; n--) {
        e.skip(e.u32()); // name
        const isFunc = e.byte() === 0;
        const start = e.at;
        const index = e.u32();
        if (isFunc) refs.push([start, e.at, index]);
      }
      const out = new Writer();
      copyRenumbered(out, bytes, 0, bytes.length, refs, newIndex);
      return out.finish();
    },
    [SECTION.start]: (bytes) => new Writer().u32(newIndex[new Reader(bytes).u32()]).finish(),
    [SECTION.elem]: (bytes) => {
      const e = new Reader(bytes);
      const refs = [];
      for (let n = e.u32(); n > 0; n--) {
        const flags = e.u32();
        if (flags > 3) throw new Error("element segments of expressions are not supported");
        if (flags === 2) e.u32(); // table
        if ((flags & 1) === 0) refs.push(...readExpression(e)); // offset
        if (flags !== 0 && e.byte() !== 0) throw new Error("unknown kind of element segment");
        for (let m = e.u32(); m > 0; m--) {
          const start = e.at;
          refs.push([start, 0, e.u32()]);
          refs.at(-1)[1] = e.at;
        }
      }
      const out = new Writer();
      copyRenumbered(out, bytes, 0, bytes.length, refs, newIndex);
      return out.finish();
    },
    [SECTION.dataCount]: () => new Writer().u32(data.count).finish(),
    [SECTION.data]: () => data.body,
  };

  const out = new Writer().raw(header);
  for (const { id, body } of sections) {
    const bytes = rewrite[id] ? rewrite[id](body) : body;
    out.raw(Uint8Array.of(id)).u32(bytes.length).raw(bytes);
  }
  return out.finish();
}

const [input, output] = process.argv.slice(2);
if (!input || !output) {
  console.error("usage: pack-wasm.mjs IN.wasm OUT.wasm");
  process.exit(2);
}
const packed = packWasm(readFileSync(input));
if (!WebAssembly.validate(packed)) throw new Error("the packed module is not valid");
writeFileSync(output, packed);
