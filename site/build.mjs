#!/usr/bin/env node
// Build & verify the Bloodgres GitHub Pages site into site/dist/.
// Usage:
//   node site/build.mjs          # build into site/dist/
//   node site/build.mjs --check  # build and validate internal links & assets
//   node site/build.mjs --serve  # build and serve locally on http://127.0.0.1:4173

import fs from "node:fs";
import path from "node:path";
import http from "node:http";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const SRC_DIR = path.join(__dirname, "src");
const DIST_DIR = path.join(__dirname, "dist");

function build() {
  const indexSrc = path.join(SRC_DIR, "index.html");
  const iconSrc = path.join(SRC_DIR, "favicon.svg");
  if (!fs.existsSync(indexSrc)) {
    throw new Error(`Missing source file: ${indexSrc}`);
  }
  const html = fs.readFileSync(indexSrc, "utf8");
  const icon = fs.readFileSync(iconSrc, "utf8");

  // Validate internal #anchor links all point to an existing id="..."
  const ids = new Set();
  for (const m of html.matchAll(/\bid="([^"]+)"/g)) {
    ids.add(m[1]);
  }
  const brokenAnchors = [];
  for (const m of html.matchAll(/\bhref="#([^"]+)"/g)) {
    if (!ids.has(m[1])) {
      brokenAnchors.push(`#${m[1]}`);
    }
  }
  if (brokenAnchors.length > 0) {
    throw new Error(`Broken internal anchor links: ${brokenAnchors.join(", ")}`);
  }

  // Validate external links open safely in a new tab
  const unsafeExternal = [];
  for (const m of html.matchAll(/<a\b[^>]*\bhref="(https?:\/\/[^"]+)"[^>]*>/g)) {
    const tag = m[0];
    if (!tag.includes('target="_blank"') || !tag.includes("noopener")) {
      unsafeExternal.push(m[1]);
    }
  }
  if (unsafeExternal.length > 0) {
    throw new Error(`External links missing target="_blank" rel="noopener": ${unsafeExternal.join(", ")}`);
  }

  fs.rmSync(DIST_DIR, { recursive: true, force: true });
  fs.mkdirSync(DIST_DIR, { recursive: true });
  fs.writeFileSync(path.join(DIST_DIR, "index.html"), html, "utf8");
  fs.writeFileSync(path.join(DIST_DIR, "favicon.svg"), icon, "utf8");
  fs.writeFileSync(path.join(DIST_DIR, ".nojekyll"), "", "utf8");

  const bytes = Buffer.byteLength(html, "utf8");
  console.log(`ok: built site/dist/index.html (${bytes.toLocaleString()} bytes, ${ids.size} anchors verified)`);
}

function serve() {
  const port = Number(process.env.PORT || 4173);
  const MIME = {
    ".html": "text/html; charset=utf-8",
    ".svg": "image/svg+xml",
    ".css": "text/css; charset=utf-8",
    ".js": "application/javascript; charset=utf-8",
    ".json": "application/json; charset=utf-8",
  };
  const server = http.createServer((req, res) => {
    const clean = (req.url || "/").split("?")[0];
    const rel = clean === "/" ? "index.html" : clean.replace(/^\/+/, "");
    const target = path.resolve(DIST_DIR, rel);
    if (!target.startsWith(DIST_DIR + path.sep) || !fs.existsSync(target) || fs.statSync(target).isDirectory()) {
      res.writeHead(404, { "Content-Type": "text/plain; charset=utf-8" });
      res.end("Not found");
      return;
    }
    const ext = path.extname(target);
    res.writeHead(200, { "Content-Type": MIME[ext] || "application/octet-stream" });
    fs.createReadStream(target).pipe(res);
  });
  server.listen(port, "127.0.0.1", () => {
    console.log(`Serving Bloodgres site at http://127.0.0.1:${port}/`);
  });
}

build();
if (process.argv.includes("--serve")) {
  serve();
}
