#!/usr/bin/env node
// The Bloodgres mark, drawn from one definition.
//
// The mark is two red blood cells, the smaller lying on the larger, so that together they read
// as a B. Each cell is drawn on a dot matrix, the way a terminal would draw it. Everything that
// shows the mark gets it from this file, so the favicon, the header, the PNG icons and the social
// card cannot drift apart:
//
//   iconSvg()          the framed icon as a standalone SVG file  (favicon.svg, assets/logo.svg)
//   markSvg()          the mark without its frame                (assets/logo-mark.svg)
//   inlineMark(cls)    that bare mark as inline markup for a page (the header)
//   lockupSvg()        the icon beside the dot-matrix wordmark   (assets/logo-lockup.svg)
//   iconPng(size)      the framed icon as PNG bytes              (apple-touch-icon.png, favicon-96.png)
//   socialCardPng()    the 1200 x 630 link preview               (og.png)
//
//   node site/logo.mjs --write-assets    refresh assets/logo*.svg from this definition
//
// No dependencies: the PNG files come from a small rasteriser and encoder below. The demo film
// keeps its own copy of MARK in video/film.js; change both together.

import fs from "node:fs";
import path from "node:path";
import zlib from "node:zlib";
import { fileURLToPath } from "node:url";

// 4 highlight, 3 rim, 2 slopes, 1 shade (the dimples and the undersides).
export const MARK = [
  "..33333....",
  ".3433333...",
  "342111233..",
  "332111233..",
  "333333333..",
  "123333321..",
  ".1122211...",
  ".341113333.",
  "34321112333",
  "33211111233",
  "33321112333",
  "23333333332",
  "12333333321",
  ".112222211.",
  "...11111...",
];
const FILL = { 1: "#7f1d1d", 2: "#dc2626", 3: "#ff2a3c", 4: "#ff8a96" };
const SIZE = { 1: 0.27, 2: 0.35, 3: 0.41, 4: 0.41 };      // dot radius, in grid pitches
const NOTE = { 1: "shade: the dimples and the undersides", 2: "the slopes", 3: "the rims", 4: "the highlights" };
const PITCH = 3.4;                                        // px between dots in the 64 px icon
const FRAME = { fill: "#090405", stroke: "#dc2626", inset: 2, radius: 12, width: 2, dash: 3 };
const ABOUT = "Bloodgres mark: two red blood cells, the smaller lying on the larger, read as a B. Drawn on a dot matrix, as a terminal would.";

// A 5x7 dot-matrix alphabet, for the wordmark and the social card.
const FONT = Object.fromEntries(
  Object.entries({
    A: "01110 10001 10001 11111 10001 10001 10001", B: "11110 10001 10001 11110 10001 10001 11110",
    C: "01110 10001 10000 10000 10000 10001 01110", D: "11110 10001 10001 10001 10001 10001 11110",
    E: "11111 10000 10000 11110 10000 10000 11111", F: "11111 10000 10000 11110 10000 10000 10000",
    G: "01110 10001 10000 10111 10001 10001 01111", H: "10001 10001 10001 11111 10001 10001 10001",
    I: "01110 00100 00100 00100 00100 00100 01110", J: "00111 00010 00010 00010 00010 10010 01100",
    K: "10001 10010 10100 11000 10100 10010 10001", L: "10000 10000 10000 10000 10000 10000 11111",
    M: "10001 11011 10101 10101 10001 10001 10001", N: "10001 11001 10101 10011 10001 10001 10001",
    O: "01110 10001 10001 10001 10001 10001 01110", P: "11110 10001 10001 11110 10000 10000 10000",
    Q: "01110 10001 10001 10001 10101 10010 01101", R: "11110 10001 10001 11110 10100 10010 10001",
    S: "01111 10000 10000 01110 00001 00001 11110", T: "11111 00100 00100 00100 00100 00100 00100",
    U: "10001 10001 10001 10001 10001 10001 01110", V: "10001 10001 10001 10001 10001 01010 00100",
    W: "10001 10001 10001 10101 10101 11011 10001", X: "10001 10001 01010 00100 01010 10001 10001",
    Y: "10001 10001 01010 00100 00100 00100 00100", Z: "11111 00001 00010 00100 01000 10000 11111",
    ",": "00000 00000 00000 00000 01100 00100 01000", ".": "00000 00000 00000 00000 00000 01100 01100",
    "/": "00001 00010 00010 00100 01000 01000 10000", "-": "00000 00000 00000 01110 00000 00000 00000",
    " ": "00000 00000 00000 00000 00000 00000 00000",
  }).map(([ch, rows]) => [ch, rows.split(" ")]),
);

const num = (v) => String(Math.round(v * 100) / 100);

// Every dot of the mark, centred on (cx, cy): { x, y, r, level }.
function markDots(cx, cy, pitch) {
  const dots = [];
  MARK.forEach((row, r) => {
    [...row].forEach((lv, c) => {
      if (lv === ".") return;
      dots.push({
        x: cx + (c - (row.length - 1) / 2) * pitch,
        y: cy + (r - (MARK.length - 1) / 2) * pitch,
        r: SIZE[lv] * pitch,
        level: lv,
      });
    });
  });
  return dots;
}

// Every lit dot of a line of dot-matrix text whose top-left dot is at (x, y).
function textDots(text, x, y, pitch) {
  const dots = [];
  [...text.toUpperCase()].forEach((ch, i) => {
    const glyph = FONT[ch];
    if (!glyph) throw new Error(`logo: no dot-matrix glyph for "${ch}"`);
    glyph.forEach((row, r) => {
      [...row].forEach((bit, c) => {
        if (bit === "1") dots.push({ x: x + (i * 6 + c) * pitch, y: y + r * pitch });
      });
    });
  });
  return dots;
}
const textWidth = (text, pitch) => (text.length * 6 - 2) * pitch;

// --------------------------------------------------------------------------------------------
// SVG
// --------------------------------------------------------------------------------------------

function markBody(indent = "  ") {
  const dots = markDots(32, 32, PITCH);
  const out = [];
  for (const lv of ["1", "2", "3", "4"]) {
    const items = dots
      .filter((d) => d.level === lv)
      .map((d) => `<circle cx="${num(d.x)}" cy="${num(d.y)}" r="${num(d.r)}"/>`);
    out.push(`${indent}<!-- ${NOTE[lv]} -->`, `${indent}<g fill="${FILL[lv]}">`);
    for (let i = 0; i < items.length; i += 4) out.push(`${indent}  ${items.slice(i, i + 4).join("")}`);
    out.push(`${indent}</g>`);
  }
  return out.join("\n");
}

function frameBody(indent = "  ") {
  const { fill, stroke, inset, radius, width, dash } = FRAME;
  return (
    `${indent}<rect width="64" height="64" rx="${radius + inset}" fill="${fill}"/>\n` +
    `${indent}<rect x="${inset}" y="${inset}" width="${64 - inset * 2}" height="${64 - inset * 2}" rx="${radius}" ` +
    `fill="none" stroke="${stroke}" stroke-width="${width}" stroke-dasharray="${dash} ${dash}"/>`
  );
}

export function iconSvg() {
  return (
    `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64" role="img" aria-label="Bloodgres">\n` +
    `  <!-- ${ABOUT} -->\n${frameBody()}\n${markBody()}\n</svg>\n`
  );
}

// The box the bare mark fills: 11 dots wide and 15 high, centred where the icon centres it.
function markBox() {
  const w = MARK[0].length * PITCH;
  const h = MARK.length * PITCH;
  return `${num(32 - w / 2)} ${num(32 - h / 2)} ${num(w)} ${num(h)}`;
}

export function markSvg() {
  return (
    `<svg xmlns="http://www.w3.org/2000/svg" viewBox="${markBox()}" role="img" aria-label="Bloodgres">\n` +
    `  <!-- ${ABOUT} -->\n${markBody()}\n</svg>\n`
  );
}

export function lockupSvg() {
  const pitch = 5.2;
  const x0 = 86;
  const dots = textDots("BLOODGRES", x0, 32 - 3 * pitch, pitch).map((d) => `<circle cx="${num(d.x)}" cy="${num(d.y)}" r="2"/>`);
  const rows = [];
  for (let i = 0; i < dots.length; i += 6) rows.push(`    ${dots.slice(i, i + 6).join("")}`);
  return (
    `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${num(x0 + textWidth("BLOODGRES", pitch) + 8)} 64" role="img" aria-label="Bloodgres">\n` +
    `  <!-- ${ABOUT} -->\n${frameBody()}\n${markBody()}\n` +
    `  <!-- BLOODGRES on a 5x7 dot matrix -->\n  <g fill="${FILL[3]}">\n${rows.join("\n")}\n  </g>\n</svg>\n`
  );
}

// The mark as one line of inline markup, without the frame: beside the site name the frame would
// take a third of the room and leave the dots too small to read. It is decoration there.
export function inlineMark(className) {
  const dots = markDots(32, 32, PITCH);
  const groups = ["1", "2", "3", "4"]
    .map((lv) => {
      const items = dots.filter((d) => d.level === lv).map((d) => `<circle cx="${num(d.x)}" cy="${num(d.y)}" r="${num(d.r)}"/>`);
      return `<g fill="${FILL[lv]}">${items.join("")}</g>`;
    })
    .join("");
  return `<svg class="${className}" viewBox="${markBox()}" aria-hidden="true">${groups}</svg>`;
}

// --------------------------------------------------------------------------------------------
// PNG: a float RGB canvas, shapes painted through an anti-aliased coverage mask
// --------------------------------------------------------------------------------------------

const rgb = (hex) => [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16));

// CRC-32 as PNG chunks need it. Node only gained zlib.crc32 in version 20.15.
const CRC = Array.from({ length: 256 }, (_, n) => {
  let c = n;
  for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
  return c >>> 0;
});
function crc32(bytes) {
  let c = 0xffffffff;
  for (const b of bytes) c = CRC[(c ^ b) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}

class Canvas {
  constructor(width, height, background) {
    this.w = width;
    this.h = height;
    this.px = new Float32Array(width * height * 3);
    const [r, g, b] = rgb(background);
    for (let i = 0; i < width * height; i++) this.px.set([r, g, b], i * 3);
  }

  // Blend a colour over every pixel the coverage function reaches, inside a bounding box.
  paint(x0, y0, x1, y1, color, alpha, coverage) {
    const [r, g, b] = rgb(color);
    for (let y = Math.max(0, Math.floor(y0)); y <= Math.min(this.h - 1, Math.ceil(y1)); y++) {
      for (let x = Math.max(0, Math.floor(x0)); x <= Math.min(this.w - 1, Math.ceil(x1)); x++) {
        const a = Math.max(0, Math.min(1, coverage(x + 0.5, y + 0.5))) * alpha;
        if (a <= 0) continue;
        const i = (y * this.w + x) * 3;
        this.px[i] += (r - this.px[i]) * a;
        this.px[i + 1] += (g - this.px[i + 1]) * a;
        this.px[i + 2] += (b - this.px[i + 2]) * a;
      }
    }
  }

  disc(cx, cy, radius, color, alpha = 1) {
    this.paint(cx - radius - 1, cy - radius - 1, cx + radius + 1, cy + radius + 1, color, alpha,
      (x, y) => radius + 0.5 - Math.hypot(x - cx, y - cy));
  }

  // Distance from (x, y) to the edge of a rounded rectangle: negative inside.
  static roundRect(x, y, left, top, size, radius) {
    const half = size / 2;
    const qx = Math.abs(x - left - half) - half + radius;
    const qy = Math.abs(y - top - half) - half + radius;
    return Math.hypot(Math.max(qx, 0), Math.max(qy, 0)) + Math.min(Math.max(qx, qy), 0) - radius;
  }

  png() {
    const stride = this.w * 3 + 1;
    const raw = Buffer.alloc(stride * this.h);
    for (let y = 0; y < this.h; y++) {
      for (let x = 0; x < this.w * 3; x++) raw[y * stride + 1 + x] = Math.round(this.px[y * this.w * 3 + x]);
    }
    const chunk = (type, data) => {
      const body = Buffer.concat([Buffer.from(type, "ascii"), data]);
      const out = Buffer.alloc(body.length + 8);
      out.writeUInt32BE(data.length, 0);
      body.copy(out, 4);
      out.writeUInt32BE(crc32(body), body.length + 4);
      return out;
    };
    const head = Buffer.alloc(13);
    head.writeUInt32BE(this.w, 0);
    head.writeUInt32BE(this.h, 4);
    head.set([8, 2, 0, 0, 0], 8);                          // 8 bits a channel, RGB
    return Buffer.concat([
      Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
      chunk("IHDR", head),
      chunk("IDAT", zlib.deflateSync(raw, { level: 9 })),
      chunk("IEND", Buffer.alloc(0)),
    ]);
  }
}

// The framed icon at (left, top), `size` pixels square.
function paintIcon(canvas, left, top, size) {
  const k = size / 64;
  const { fill, stroke, inset, radius, width, dash } = FRAME;
  canvas.paint(left, top, left + size, top + size, fill, 1,
    (x, y) => 0.5 - Canvas.roundRect(x, y, left, top, size, (radius + inset) * k));

  // The dashed frame: a band along the inner rounded square, kept where the path length falls in a dash.
  const side = 64 - inset * 2;
  const straight = side - radius * 2;
  const quarter = (Math.PI / 2) * radius;
  const along = (x, y) => {                               // path length from the top-left corner's end, clockwise
    const u = (x - left) / k - inset;
    const v = (y - top) / k - inset;
    const cx = Math.min(Math.max(u, radius), side - radius);
    const cy = Math.min(Math.max(v, radius), side - radius);
    const corner = (u < radius || u > side - radius) && (v < radius || v > side - radius);
    const turn = (dx, dy) => Math.atan2(dy, dx);          // angle about the corner's centre
    if (!corner) {
      if (v <= radius && u >= radius && u <= side - radius && v < side / 2) return u - radius;                          // top
      if (u >= side - radius && u > side / 2) return straight + quarter + (v - radius);                                 // right
      if (v >= side - radius) return (straight + quarter) * 2 + (side - radius - u);                                    // bottom
      return (straight + quarter) * 3 + (side - radius - v);                                                            // left
    }
    const a = turn(u - cx, v - cy);
    if (u > side / 2 && v < side / 2) return straight + (a + Math.PI / 2) * radius;                                     // top right
    if (u > side / 2) return straight * 2 + quarter + a * radius;                                                       // bottom right
    if (v > side / 2) return straight * 3 + quarter * 2 + (a - Math.PI / 2) * radius;                                   // bottom left
    return straight * 4 + quarter * 3 + ((a < 0 ? a + Math.PI * 2 : a) - Math.PI) * radius;                             // top left
  };
  canvas.paint(left, top, left + size, top + size, stroke, 1, (x, y) => {
    const d = Math.abs(Canvas.roundRect(x, y, left + inset * k, top + inset * k, side * k, radius * k));
    const band = (width * k) / 2 + 0.5 - d;
    if (band <= 0) return 0;
    const s = along(x, y) % (dash * 2);
    const edge = Math.min(s, dash - s) * k + 0.5;         // soften the two ends of each dash
    return Math.min(band, edge);
  });

  for (const d of markDots(left + size / 2, top + size / 2, PITCH * k)) canvas.disc(d.x, d.y, d.r, FILL[d.level]);
}

export function iconPng(size) {
  // Opaque and square: this is what phones put on a home screen.
  const canvas = new Canvas(size, size, FRAME.fill);
  paintIcon(canvas, 0, 0, size);
  return canvas.png();
}

// The link preview: the icon, the wordmark and the tagline on the site's dot field.
export function socialCardPng({ tagline, address }) {
  const W = 1200;
  const H = 630;
  const canvas = new Canvas(W, H, "#060507");
  for (let y = 15; y < H; y += 30) for (let x = 15; x < W; x += 30) canvas.disc(x, y, 1.3, "#7f1d1d", 0.5);
  canvas.paint(0, 0, W, H, "#ff2a3c", 0.16, (x, y) => 1 - Math.hypot(x - 230, y - 300) / 520);

  paintIcon(canvas, 84, 147, 300);

  const x = 452;
  const word = 12.6;
  for (const d of textDots("BLOODGRES", x, 190, word)) {
    canvas.disc(d.x, d.y, word * 1.25, "#ff2a3c", 0.1);     // a soft glow under each dot
    canvas.disc(d.x, d.y, word * 0.4, "#ff2a3c");
  }
  const small = 4.9;
  tagline.forEach((line, i) => {
    if (x + textWidth(line, small) > W - 40) throw new Error(`logo: social card line is too long: ${line}`);
    for (const d of textDots(line, x, 322 + i * 52, small)) canvas.disc(d.x, d.y, small * 0.42, "#f6eef0");
  });
  const tiny = 3.6;
  for (const d of textDots(address, x, 456, tiny)) canvas.disc(d.x, d.y, tiny * 0.42, "#ff5c6c");
  return canvas.png();
}

// --------------------------------------------------------------------------------------------
// Standalone: refresh the SVG exports in assets/
// --------------------------------------------------------------------------------------------

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  if (!process.argv.includes("--write-assets")) {
    console.error("usage: node site/logo.mjs --write-assets");
    process.exit(2);
  }
  const assets = path.join(path.dirname(fileURLToPath(import.meta.url)), "..", "assets");
  for (const [name, svg] of [["logo.svg", iconSvg()], ["logo-mark.svg", markSvg()], ["logo-lockup.svg", lockupSvg()]]) {
    fs.writeFileSync(path.join(assets, name), svg, "utf8");
    console.log(`wrote assets/${name}`);
  }
}
