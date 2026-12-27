#!/usr/bin/env node
// Build and verify the Bloodgres GitHub Pages site: site/src/ -> site/dist/.
//
//   node site/build.mjs          build into site/dist/ and verify it
//   node site/build.mjs --check  the same; this is what CI and the Pages workflow run
//   node site/build.mjs --serve  build, verify, then serve http://127.0.0.1:4173/ (rebuilds on change)
//
// The site is plain static HTML, CSS and JS with no dependencies. The build only does three
// things to the page sources, so that five pages can share one header and so that every code
// sample on the site is a real file that can be run against the engine:
//
//   {{> name}}                          inline site/src/partials/name.html
//   {{code snippets/file.ext | Title}}  a highlighted, copyable code card from a snippet file
//   {{scene name | LABEL | caption}}    a 3D blood-dot viewport driven by dots3d.js
//
// Everything is then checked: links, anchors, assets, external link safety, and a forbidden-term
// guard over every file under site/.

import fs from "node:fs";
import path from "node:path";
import http from "node:http";
import vm from "node:vm";
import { fileURLToPath } from "node:url";

const SITE_DIR = path.dirname(fileURLToPath(import.meta.url));
const SRC_DIR = path.join(SITE_DIR, "src");
const DIST_DIR = path.join(SITE_DIR, "dist");

const PAGES = ["index.html", "guides.html", "examples.html", "architecture.html", "roadmap.html"];
const ASSETS = ["styles.css", "app.js", "dots3d.js", "favicon.svg"];
const SCENES = ["core", "branch-tree", "shield-mesh", "hnsw-graph", "page-cube", "wal-helix"];

// A name that must never appear anywhere under site/. It is assembled from pieces so that this
// file passes its own guard.
const FORBIDDEN = new RegExp(["ac", "ta", "z"].join(""), "i");

// ---------------------------------------------------------------------------
// Syntax highlighting (build time, so the pages need no highlighter at run time)
// ---------------------------------------------------------------------------

const esc = (s) =>
  s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/\{/g, "&#123;");
const escAttr = (s) => esc(s).replace(/"/g, "&quot;");

const words = (s) => new Set(s.trim().split(/\s+/));

const C_COMMENTS = ["\\/\\/[^\\n]*", "\\/\\*[\\s\\S]*?\\*\\/"];
const DQ = '"(?:[^"\\\\\\n]|\\\\.)*"';
const SQ = "'(?:[^'\\\\\\n]|\\\\.)*'";
const BT = "`(?:[^`\\\\]|\\\\.)*`";

const LANGS = {
  rust: {
    label: "Rust",
    comments: C_COMMENTS,
    strings: [DQ],
    keywords: words(`as async await break const continue crate dyn else enum extern false fn for if impl in
      let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use
      where while`),
  },
  ts: {
    label: "TypeScript",
    comments: C_COMMENTS,
    strings: [BT, DQ, SQ],
    keywords: words(`as async await break case catch class const continue default else export extends false
      finally for from function if import in instanceof interface let new null of return static switch this
      throw true try type typeof undefined var void while`),
  },
  sql: {
    label: "SQL",
    comments: ["--[^\\n]*", "\\/\\*[\\s\\S]*?\\*\\/"],
    strings: ["'(?:[^']|'')*'"],
    caseInsensitive: true,
    keywords: words(`add after all alter always analyze and any as asc attach begin between by cascade case
      check checkpoint commit concurrently conflict constraint copy create cross csv current_user default
      definer delete desc detach distinct do drop each else enable end except execute exists explain
      extension false for force foreign format from full function generated grant group having header if
      in index inner insert into is isolation join key language lateral left level like limit listen
      locked matched materialized merge not nologin notify null of on only or order outer over partition
      password perform plpgsql policy primary public range references refresh replace reset restrictive
      return returning returns revoke right role rollback row rows security select sequence serializable
      set show skip stdin stdout stored table then to transaction trigger true union unique update usage
      user using vacuum values view when where with work`),
  },
  bash: {
    label: "Shell",
    comments: ["(?<=^|\\s)#[^\\n]*"],
    strings: [DQ, "'[^']*'"],
    keywords: words("cd do done echo elif else exit export fi for if in sleep then trap while"),
  },
  python: {
    label: "Python",
    comments: ["#[^\\n]*"],
    strings: ['"""[\\s\\S]*?"""', DQ, SQ],
    keywords: words(`and as assert async await class def elif else except False finally for from if import
      in is lambda None not or pass raise return True try while with yield`),
  },
  go: {
    label: "Go",
    comments: C_COMMENTS,
    strings: [BT, DQ],
    keywords: words(`break case chan const continue defer else false for func go if import interface map nil
      package range return select struct switch true type var`),
  },
  java: {
    label: "Java",
    comments: C_COMMENTS,
    strings: [DQ],
    keywords: words(`catch class else extends final finally for if import new null package private public
      return static this throw throws try var void while`),
  },
  kotlin: {
    label: "Kotlin",
    comments: C_COMMENTS,
    strings: [DQ],
    keywords: words(`class else false for fun if import in null object override package private return this
      true try val var when while`),
  },
  cpp: {
    label: "C++",
    comments: C_COMMENTS,
    strings: [DQ],
    keywords: words(`auto bool break case char class const else false for if include int namespace nullptr
      return static struct true using void while`),
  },
  c: {
    label: "C",
    comments: C_COMMENTS,
    strings: [DQ],
    keywords: words(`break case char const else for if include int return static struct void while`),
  },
  yaml: { label: "YAML", comments: ["(?<=^|\\s)#[^\\n]*"], strings: [DQ, "'[^']*'"], keywords: new Set(), yamlKeys: true },
  toml: { label: "TOML", comments: ["#[^\\n]*"], strings: [DQ], keywords: words("true false") },
  env: { label: "ENV", comments: ["#[^\\n]*"], strings: [], keywords: new Set() },
  text: { label: "Output", comments: [], strings: [], keywords: new Set() },
};

const EXT_LANG = {
  rs: "rust", ts: "ts", js: "ts", mjs: "ts", sql: "sql", sh: "bash", py: "python", go: "go",
  java: "java", kt: "kotlin", cpp: "cpp", c: "c", yml: "yaml", yaml: "yaml", toml: "toml",
  env: "env", txt: "text",
};

function highlight(source, langName) {
  const lang = LANGS[langName];
  const parts = [];
  if (lang.comments.length) parts.push(`(?<c>${lang.comments.join("|")})`);
  if (lang.strings.length) parts.push(`(?<s>${lang.strings.join("|")})`);
  if (lang.yamlKeys) parts.push("(?<y>(?<=^[ \\t]*(?:-[ \\t]+)?)[A-Za-z_][\\w.-]*(?=:(?:\\s|$)))");
  if (langName !== "text" && langName !== "env") {
    parts.push("(?<n>\\b\\d[\\d_]*(?:\\.\\d+)?\\b)");
    parts.push("(?<w>[A-Za-z_][A-Za-z0-9_]*)");
  }
  if (!parts.length) return esc(source);
  const re = new RegExp(parts.join("|"), "gm");
  let out = "";
  let last = 0;
  for (const m of source.matchAll(re)) {
    out += esc(source.slice(last, m.index));
    last = m.index + m[0].length;
    const g = m.groups;
    if (g.c !== undefined) out += `<span class="c">${esc(m[0])}</span>`;
    else if (g.s !== undefined) out += `<span class="s">${esc(m[0])}</span>`;
    else if (g.y !== undefined) out += `<span class="k">${esc(m[0])}</span>`;
    else if (g.n !== undefined) out += `<span class="n">${esc(m[0])}</span>`;
    else {
      const word = lang.caseInsensitive ? m[0].toLowerCase() : m[0];
      const isKeyword = lang.keywords.has(word) && (!lang.caseInsensitive || m[0] === m[0].toUpperCase());
      out += isKeyword ? `<span class="k">${esc(m[0])}</span>` : esc(m[0]);
    }
  }
  return out + esc(source.slice(last));
}

// ---------------------------------------------------------------------------
// Page assembly
// ---------------------------------------------------------------------------

function readSrc(rel) {
  const file = path.join(SRC_DIR, rel);
  if (!fs.existsSync(file)) throw new Error(`Missing source file: site/src/${rel}`);
  return fs.readFileSync(file, "utf8");
}

function codeCard(args, page) {
  const [rel, titleArg] = args.split("|").map((s) => s.trim());
  const ext = path.extname(rel).slice(1);
  const langName = EXT_LANG[ext];
  if (!langName) throw new Error(`${page}: no language for snippet extension ".${ext}" (${rel})`);
  const source = readSrc(rel).replace(/\s+$/, "");
  const title = titleArg || path.basename(rel);
  return (
    `<figure class="code-card" data-lang="${langName}">` +
    `<figcaption class="code-head"><span class="code-dots" aria-hidden="true"><i></i><i></i><i></i></span>` +
    `<span class="code-title">${esc(title)}</span>` +
    `<span class="code-lang">${LANGS[langName].label}</span>` +
    `<button type="button" class="copy-btn" data-copy aria-label="Copy ${escAttr(title)} to the clipboard">` +
    `<span class="copy-label">COPY</span></button></figcaption>` +
    `<pre tabindex="0"><code>${highlight(source, langName)}</code></pre></figure>`
  );
}

function sceneViewport(args, page) {
  const [name, label, caption, size] = args.split("|").map((s) => s.trim());
  if (!SCENES.includes(name)) throw new Error(`${page}: unknown 3D scene "${name}"`);
  if (!label || !caption) throw new Error(`${page}: scene "${name}" needs a label and a caption`);
  return (
    `<figure class="dots3d${size ? ` dots3d-${escAttr(size)}` : ""}" data-scene="${name}">` +
    `<div class="dots3d-head"><span class="dots3d-live"><span class="pulse-dot" aria-hidden="true"></span>${esc(label)}</span>` +
    `<span class="dots3d-telemetry" data-telemetry aria-hidden="true">FRAME 0000</span></div>` +
    `<div class="dots3d-stage">` +
    `<canvas role="img" aria-label="${escAttr(caption)}"></canvas>` +
    `<span class="reticle tl" aria-hidden="true"></span><span class="reticle tr" aria-hidden="true"></span>` +
    `<span class="reticle bl" aria-hidden="true"></span><span class="reticle br" aria-hidden="true"></span>` +
    `</div>` +
    `<figcaption class="dots3d-caption">${esc(caption)}</figcaption></figure>`
  );
}

function assemble(page) {
  let html = readSrc(page);
  for (let depth = 0; /\{\{>\s*[\w-]+\s*\}\}/.test(html); depth++) {
    if (depth > 4) throw new Error(`${page}: partials are nested too deeply`);
    html = html.replace(/\{\{>\s*([\w-]+)\s*\}\}/g, (_, name) => readSrc(`partials/${name}.html`).trimEnd());
  }
  // Mark this page in the shared navigation.
  html = html.replace(
    new RegExp(`(<a class="nav-link")( href="${page.replace(".", "\\.")}")`, "g"),
    '$1 aria-current="page"$2',
  );
  html = html.replace(/\{\{(code|scene)\s+([^}]+)\}\}/g, (_, kind, args) =>
    kind === "code" ? codeCard(args, page) : sceneViewport(args, page),
  );
  return html;
}

function listFiles(dir) {
  const out = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) out.push(...listFiles(full));
    else out.push(full);
  }
  return out;
}

function build() {
  fs.rmSync(DIST_DIR, { recursive: true, force: true });
  fs.mkdirSync(DIST_DIR, { recursive: true });
  for (const page of PAGES) fs.writeFileSync(path.join(DIST_DIR, page), assemble(page), "utf8");
  for (const asset of ASSETS) fs.writeFileSync(path.join(DIST_DIR, asset), readSrc(asset), "utf8");
  fs.writeFileSync(path.join(DIST_DIR, ".nojekyll"), "", "utf8");
}

// ---------------------------------------------------------------------------
// Verification
// ---------------------------------------------------------------------------

function attr(tag, name) {
  const m = tag.match(new RegExp(`\\s${name}="([^"]*)"`));
  return m ? m[1] : null;
}

function check() {
  const problems = [];
  const fail = (msg) => problems.push(msg);
  const pages = new Map();

  for (const page of PAGES) {
    const html = fs.readFileSync(path.join(DIST_DIR, page), "utf8");
    const ids = new Set();
    for (const m of html.matchAll(/\sid="([^"]+)"/g)) {
      if (ids.has(m[1])) fail(`${page}: duplicate id="${m[1]}"`);
      ids.add(m[1]);
    }
    pages.set(page, { html, ids });
  }

  let links = 0;
  let anchors = 0;
  let externals = 0;

  for (const [page, { html, ids }] of pages) {
    if (/\{\{/.test(html)) fail(`${page}: unprocessed {{ }} directive in output`);
    if (!/<title>[^<]+<\/title>/.test(html)) fail(`${page}: missing <title>`);
    if (!/<meta name="description" content="[^"]{50,}"/.test(html)) fail(`${page}: missing meta description`);
    if ((html.match(/<h1[\s>]/g) || []).length !== 1) fail(`${page}: expected exactly one <h1>`);
    if (!/<figure class="dots3d[^"]*" data-scene="/.test(html)) fail(`${page}: has no 3D blood-dot scene`);

    for (const m of html.matchAll(/<(a|link|script|img|source|iframe)\b[^>]*>/g)) {
      const tag = m[0];
      const kind = m[1];
      const ref = attr(tag, kind === "a" || kind === "link" ? "href" : "src");
      if (ref === null) {
        if (kind === "a") fail(`${page}: <a> without href: ${tag}`);
        continue;
      }
      if (/^(https?:)?\/\//.test(ref)) {
        if (kind !== "a") {
          fail(`${page}: external <${kind}> is not allowed (the site must be self-contained): ${ref}`);
          continue;
        }
        externals++;
        const rel = attr(tag, "rel") || "";
        if (!ref.startsWith("https://")) fail(`${page}: external link is not https: ${ref}`);
        if (attr(tag, "target") !== "_blank" || !/\bnoopener\b/.test(rel)) {
          fail(`${page}: external link needs target="_blank" rel="noopener": ${ref}`);
        }
        continue;
      }
      if (/^(mailto:|tel:|data:)/.test(ref)) continue;
      if (ref.startsWith("/")) {
        fail(`${page}: root-relative link breaks under a sub-path such as /bloodgres/: ${ref}`);
        continue;
      }
      const [filePart, fragment] = ref.split("#");
      const file = filePart.replace(/^\.\//, "").split("?")[0];
      if (file === "") {
        anchors++;
        if (!fragment) fail(`${page}: empty link href="${ref}"`);
        else if (!ids.has(fragment)) fail(`${page}: broken anchor #${fragment}`);
        continue;
      }
      links++;
      if (!fs.existsSync(path.join(DIST_DIR, file))) {
        fail(`${page}: ${kind === "a" ? "link" : "asset"} points to a missing file: ${ref}`);
        continue;
      }
      if (fragment !== undefined) {
        anchors++;
        const target = pages.get(file);
        if (!target) fail(`${page}: anchor on a non-page file: ${ref}`);
        else if (!target.ids.has(fragment)) fail(`${page}: broken cross-page anchor ${ref}`);
      }
    }
  }

  // No remote code or styles of any kind.
  for (const asset of ASSETS.filter((a) => /\.(css|js)$/.test(a))) {
    const text = fs.readFileSync(path.join(DIST_DIR, asset), "utf8");
    if (/@import\b|url\(\s*["']?(https?:)?\/\//.test(text)) fail(`${asset}: remote @import or url() is not allowed`);
    if (/\bimport\s*\(|\bfetch\s*\(|\bimportScripts\s*\(/.test(text)) fail(`${asset}: network loading is not allowed`);
    if (asset.endsWith(".js")) {
      try {
        new vm.Script(text, { filename: asset });
      } catch (err) {
        fail(`${asset}: does not parse: ${err.message}`);
      }
    }
  }

  // Every 3D scene exists in the engine and is used on a page.
  const engine = fs.readFileSync(path.join(DIST_DIR, "dots3d.js"), "utf8");
  for (const scene of SCENES) {
    if (!engine.includes(`defineScene("${scene}"`)) fail(`dots3d.js: scene "${scene}" is not defined`);
    const used = [...pages.values()].some(({ html }) => html.includes(`data-scene="${scene}"`));
    if (!used) fail(`3D scene "${scene}" is not used on any page`);
  }

  // The forbidden-term guard covers every file under site/: sources, output and this script.
  let scanned = 0;
  for (const file of listFiles(SITE_DIR)) {
    scanned++;
    const rel = path.relative(SITE_DIR, file);
    if (FORBIDDEN.test(rel)) fail(`forbidden term in file name: site/${rel}`);
    const lines = fs.readFileSync(file, "utf8").split("\n");
    lines.forEach((line, i) => {
      if (FORBIDDEN.test(line)) fail(`forbidden term in site/${rel}:${i + 1}`);
    });
  }

  if (problems.length) {
    throw new Error(`site check failed (${problems.length}):\n  - ${problems.join("\n  - ")}`);
  }

  const bytes = listFiles(DIST_DIR).reduce((n, f) => n + fs.statSync(f).size, 0);
  console.log(
    `ok: built ${PAGES.length} pages + ${ASSETS.length} assets into site/dist/ (${bytes.toLocaleString("en-US")} bytes)`,
  );
  console.log(
    `ok: ${links} internal links, ${anchors} anchors, ${externals} external links, ${SCENES.length} 3D scenes verified`,
  );
  console.log(`ok: forbidden-term guard clean across ${scanned} files under site/`);
}

// ---------------------------------------------------------------------------
// Local server
// ---------------------------------------------------------------------------

function sourceStamp() {
  return listFiles(SRC_DIR)
    .map((f) => `${f}:${fs.statSync(f).mtimeMs}`)
    .join("|");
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
  let stamp = sourceStamp();
  const server = http.createServer((req, res) => {
    const clean = decodeURIComponent((req.url || "/").split(/[?#]/)[0]);
    const rel = clean.endsWith("/") ? `${clean}index.html` : clean;
    if (rel.endsWith(".html")) {
      const now = sourceStamp();
      if (now !== stamp) {
        stamp = now;
        try {
          build();
          check();
        } catch (err) {
          console.error(err.message);
        }
      }
    }
    const target = path.resolve(DIST_DIR, `.${rel}`);
    if (!target.startsWith(DIST_DIR + path.sep) || !fs.existsSync(target) || fs.statSync(target).isDirectory()) {
      res.writeHead(404, { "Content-Type": "text/plain; charset=utf-8" });
      res.end("Not found");
      return;
    }
    res.writeHead(200, {
      "Content-Type": MIME[path.extname(target)] || "application/octet-stream",
      "Cache-Control": "no-store",
    });
    fs.createReadStream(target).pipe(res);
  });
  server.on("error", (err) => {
    if (err.code === "EADDRINUSE") {
      console.error(`Port ${port} is already in use. Pick another one: PORT=${port + 1} node site/build.mjs --serve`);
      process.exit(1);
    }
    throw err;
  });
  server.listen(port, "127.0.0.1", () => {
    console.log(`Serving the Bloodgres site at http://127.0.0.1:${port}/`);
  });
}

try {
  build();
  check();
} catch (err) {
  console.error(`error: ${err.message}`);
  process.exit(1);
}
if (process.argv.includes("--serve")) serve();
