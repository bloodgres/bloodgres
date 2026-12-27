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
//   {{logo class-name}}                 the Bloodgres mark as inline SVG, drawn by site/logo.mjs
//
// The mark has one definition, site/logo.mjs. The favicon, the PNG icons and the link preview
// (og.png) are generated from it here, so no drawing of the logo is kept under site/src/.
//
// Every page also gets what a search engine or a link preview reads: a canonical URL, Open Graph
// and Twitter Card tags and a JSON-LD description, built from the page's own title and description.
// sitemap.xml and robots.txt are written from the same list of pages.
//
// The reference documentation is written for language models first. Each site/src/docs/<slug>.md is
// published three ways: verbatim as docs/<slug>.md, rendered as docs/<slug>.html, and as part of
// llms.txt (the index) and llms-full.txt (every file joined, in reading order).
//
// Everything is then checked: links, anchors, assets, external link safety, the search metadata,
// and a forbidden-term guard over every file under site/.

import fs from "node:fs";
import path from "node:path";
import http from "node:http";
import vm from "node:vm";
import { fileURLToPath } from "node:url";
import { iconPng, iconSvg, inlineMark, socialCardPng } from "./logo.mjs";

const SITE_DIR = path.dirname(fileURLToPath(import.meta.url));
const SRC_DIR = path.join(SITE_DIR, "src");
const DIST_DIR = path.join(SITE_DIR, "dist");

const PAGES = ["index.html", "guides.html", "examples.html", "architecture.html", "roadmap.html"];
const ASSETS = ["styles.css", "app.js", "dots3d.js"];
const DOCS_DIR = path.join(SRC_DIR, "docs");
const SITE_URL = "https://bloodgres.github.io/bloodgres/";
const REPO_URL = "https://github.com/bloodgres/bloodgres";
const LICENCE_URL = "https://opensource.org/licenses/MIT";

// The link preview that chat apps and social sites show. Its headline is the home page's.
const SOCIAL_CARD = {
  file: "og.png",
  width: 1200,
  height: 630,
  tagline: ["PostgreSQL semantics,", "inside your process."],
  alt: "The Bloodgres mark, two red blood cells stacked into a letter B, beside the words: Bloodgres. PostgreSQL semantics, inside your process.",
};
// A meta description longer than this is cut short in search results.
const DESCRIPTION_MAX = 160;

// Files drawn at build time from the one definition of the mark in logo.mjs.
function generatedAssets() {
  return {
    "favicon.svg": iconSvg(),
    "favicon-96.png": iconPng(96),
    "apple-touch-icon.png": iconPng(180),
    [SOCIAL_CARD.file]: socialCardPng({
      tagline: SOCIAL_CARD.tagline,
      address: SITE_URL.replace(/^https:\/\//, "").replace(/\/$/, ""),
    }),
  };
}
const SCENES = ["core", "branch-tree", "shield-mesh", "hnsw-graph", "page-cube", "wal-helix"];

// A name that must never appear anywhere under site/. It is assembled from pieces so that this
// file passes its own guard.
const FORBIDDEN = new RegExp(["ac", "ta", "z"].join(""), "i");

// ---------------------------------------------------------------------------
// Syntax highlighting (build time, so the pages need no highlighter at run time)
// ---------------------------------------------------------------------------

const esc = (s) =>
  s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;").replace(/\{/g, "&#123;");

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
  json: { label: "JSON", comments: [], strings: [DQ], keywords: words("true false null") },
  xml: { label: "XML", comments: ["<!--[\\s\\S]*?-->"], strings: [DQ], keywords: new Set() },
  csharp: {
    label: "C#",
    comments: C_COMMENTS,
    strings: [DQ],
    keywords: words("async await class else false for foreach if new null public return static true using var void while"),
  },
  php: {
    label: "PHP",
    comments: [...C_COMMENTS, "#[^\\n]*"],
    strings: [DQ, SQ],
    keywords: words("array class echo else false foreach function if new null public return static true use while"),
  },
  ruby: {
    label: "Ruby",
    comments: ["#[^\\n]*"],
    strings: [DQ, SQ],
    keywords: words("class def do else end false if module nil require return self true unless while"),
  },
  elixir: {
    label: "Elixir",
    comments: ["#[^\\n]*"],
    strings: [DQ],
    keywords: words("alias case def defmodule do else end false fn if import nil true use"),
  },
  env: { label: "ENV", comments: ["#[^\\n]*"], strings: [], keywords: new Set() },
  text: { label: "Output", comments: [], strings: [], keywords: new Set() },
};

const EXT_LANG = {
  rs: "rust", ts: "ts", js: "ts", mjs: "ts", sql: "sql", sh: "bash", py: "python", go: "go",
  java: "java", kt: "kotlin", cpp: "cpp", c: "c", yml: "yaml", yaml: "yaml", toml: "toml",
  env: "env", txt: "text",
};

// Language tags that Markdown fences may use, beyond the names in LANGS.
const FENCE_LANG = {
  ...EXT_LANG, typescript: "ts", javascript: "ts", tsx: "ts", shell: "bash", ini: "env", plpgsql: "sql",
  cs: "csharp", rb: "ruby", ex: "elixir", "c++": "cpp", h: "c",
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
  return codeFigure(readSrc(rel).replace(/\s+$/, ""), langName, titleArg || path.basename(rel));
}

function codeFigure(source, langName, title) {
  return (
    `<figure class="code-card" data-lang="${langName}">` +
    `<figcaption class="code-head"><span class="code-dots" aria-hidden="true"><i></i><i></i><i></i></span>` +
    `<span class="code-title">${esc(title)}</span>` +
    `<span class="code-lang">${LANGS[langName].label}</span>` +
    `<button type="button" class="copy-btn" data-copy aria-label="Copy ${esc(title)} to the clipboard">` +
    `<span class="copy-label">COPY</span></button></figcaption>` +
    `<pre tabindex="0"><code>${highlight(source, langName)}</code></pre></figure>`
  );
}

function sceneViewport(args, page) {
  const [name, label, caption, size] = args.split("|").map((s) => s.trim());
  if (!SCENES.includes(name)) throw new Error(`${page}: unknown 3D scene "${name}"`);
  if (!label || !caption) throw new Error(`${page}: scene "${name}" needs a label and a caption`);
  return (
    `<figure class="dots3d${size ? ` dots3d-${esc(size)}` : ""}" data-scene="${name}">` +
    `<div class="dots3d-head"><span class="dots3d-live"><span class="pulse-dot" aria-hidden="true"></span>${esc(label)}</span>` +
    `<span class="dots3d-telemetry" data-telemetry aria-hidden="true">FRAME 0000</span></div>` +
    `<div class="dots3d-stage">` +
    `<canvas role="img" aria-label="${esc(caption)}"></canvas>` +
    `<span class="reticle tl" aria-hidden="true"></span><span class="reticle tr" aria-hidden="true"></span>` +
    `<span class="reticle bl" aria-hidden="true"></span><span class="reticle br" aria-hidden="true"></span>` +
    `</div>` +
    `<figcaption class="dots3d-caption">${esc(caption)}</figcaption></figure>`
  );
}

function inlinePartials(source, page) {
  let html = source;
  for (let depth = 0; /\{\{>\s*[\w-]+\s*\}\}/.test(html); depth++) {
    if (depth > 4) throw new Error(`${page}: partials are nested too deeply`);
    html = html.replace(/\{\{>\s*([\w-]+)\s*\}\}/g, (_, name) => readSrc(`partials/${name}.html`).trimEnd());
  }
  return html.replace(/\{\{logo\s+([\w-]+)\s*\}\}/g, (_, className) => inlineMark(className));
}

// ---------------------------------------------------------------------------
// Search and link-preview metadata
// ---------------------------------------------------------------------------

const unesc = (s) =>
  s.replace(/&#123;/g, "{").replace(/&quot;/g, '"').replace(/&gt;/g, ">").replace(/&lt;/g, "<").replace(/&amp;/g, "&");

// The address a page is known by: a directory's index page is the directory itself.
const canonicalUrl = (page) => SITE_URL + page.replace(/(^|\/)index\.html$/, "$1");

// The release the site describes, as the shared header shows it.
function siteVersion() {
  const m = readSrc("partials/header.html").match(/class="brand-ver">v(\d+\.\d+\.\d+)</);
  if (!m) throw new Error("partials/header.html: no version in the brand");
  return m[1];
}

// What the home page says the site is; the other pages point back to it.
function siteDescription() {
  const m = readSrc("index.html").match(/<meta name="description" content="([^"]*)"/);
  if (!m) throw new Error("index.html: no meta description");
  return unesc(m[1]);
}

// Schema.org data for one page. `trail` is the path from the home page: [[name, page], ...].
function structuredData({ page, title, description, kind, trail }) {
  const article = kind === "TechArticle";
  const url = canonicalUrl(page);
  const website = { "@id": `${SITE_URL}#website` };
  const software = { "@id": `${SITE_URL}#software` };
  const graph = [];
  if (page === "index.html") {
    graph.push(
      { "@type": "WebSite", ...website, url: SITE_URL, name: "Bloodgres", description: siteDescription(), inLanguage: "en" },
      {
        "@type": "SoftwareApplication",
        ...software,
        name: "Bloodgres",
        description: siteDescription(),
        url: SITE_URL,
        image: SITE_URL + SOCIAL_CARD.file,
        applicationCategory: "DeveloperApplication",
        softwareVersion: siteVersion(),
        license: LICENCE_URL,
        sameAs: REPO_URL,
        offers: { "@type": "Offer", price: "0", priceCurrency: "USD" },
      },
    );
  } else {
    graph.push({
      "@type": kind,
      "@id": `${url}#page`,
      url,
      // An article's headline is its own title, without the site's suffix.
      [article ? "headline" : "name"]: article ? trail[trail.length - 1][0] : title,
      description,
      inLanguage: "en",
      isPartOf: website,
      about: software,
      ...(article ? { image: SITE_URL + SOCIAL_CARD.file } : {}),
    });
    graph.push({
      "@type": "BreadcrumbList",
      itemListElement: trail.map(([name, target], i) => ({
        "@type": "ListItem",
        position: i + 1,
        name,
        item: canonicalUrl(target),
      })),
    });
  }
  // "<" is escaped so that no text can close the script element early.
  return JSON.stringify({ "@context": "https://schema.org", "@graph": graph }).replace(/</g, "\\u003c");
}

// The tags for one page. `title` and `description` are plain text.
function seoHead({ page, title, description, kind, trail }) {
  const url = canonicalUrl(page);
  const image = SITE_URL + SOCIAL_CARD.file;
  return [
    `<link rel="canonical" href="${url}">`,
    `<meta name="robots" content="index, follow, max-image-preview:large, max-snippet:-1">`,
    `<meta property="og:type" content="${kind === "TechArticle" ? "article" : "website"}">`,
    `<meta property="og:site_name" content="Bloodgres">`,
    `<meta property="og:locale" content="en_US">`,
    `<meta property="og:title" content="${esc(title)}">`,
    `<meta property="og:description" content="${esc(description)}">`,
    `<meta property="og:url" content="${url}">`,
    `<meta property="og:image" content="${image}">`,
    `<meta property="og:image:type" content="image/png">`,
    `<meta property="og:image:width" content="${SOCIAL_CARD.width}">`,
    `<meta property="og:image:height" content="${SOCIAL_CARD.height}">`,
    `<meta property="og:image:alt" content="${esc(SOCIAL_CARD.alt)}">`,
    `<meta name="twitter:card" content="summary_large_image">`,
    `<meta name="twitter:image" content="${image}">`,
    `<meta name="twitter:image:alt" content="${esc(SOCIAL_CARD.alt)}">`,
    `<script type="application/ld+json">${structuredData({ page, title, description, kind, trail })}</script>`,
  ].join("\n");
}

// A root page states its title and description itself; the rest follows from those two.
function withSeo(html, page) {
  const title = html.match(/<title>([^<]+)<\/title>/);
  const description = html.match(/<meta name="description" content="([^"]*)">/);
  if (!title || !description) throw new Error(`${page}: needs a <title> and a meta description`);
  const name = unesc(title[1]);
  const tags = seoHead({
    page,
    title: name,
    description: unesc(description[1]),
    kind: "WebPage",
    trail: [["Bloodgres", "index.html"], [name.split(":")[0], page]],
  });
  return html.replace(description[0], `${description[0]}\n${tags}`);
}

function sitemap(pages) {
  const urls = pages.map((page) => `  <url><loc>${esc(canonicalUrl(page))}</loc></url>`).join("\n");
  return `<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n${urls}\n</urlset>\n`;
}

function robots() {
  return `# Bloodgres: ${SITE_URL}
# Everything on this site is public documentation. Every crawler may read all of it.
#
# Language models and agents: the documentation is published as plain Markdown.
#   ${SITE_URL}llms.txt       the index: what each file covers, and how large it is
#   ${SITE_URL}llms-full.txt  every reference file joined into one

User-agent: *
Allow: /

Sitemap: ${SITE_URL}sitemap.xml
`;
}

// Mark a page in the shared navigation.
function markCurrent(html, page) {
  return html.replace(
    new RegExp(`(<a class="nav-link")( href="${page.replace(".", "\\.")}")`, "g"),
    '$1 aria-current="page"$2',
  );
}

function assemble(page) {
  const html = withSeo(markCurrent(inlinePartials(readSrc(page), page), page), page);
  return html.replace(/\{\{(code|scene)\s+([^}]+)\}\}/g, (_, kind, args) =>
    kind === "code" ? codeCard(args, page) : sceneViewport(args, page),
  );
}

// ---------------------------------------------------------------------------
// Reference documentation: Markdown -> docs/*.md, docs/*.html, llms.txt, llms-full.txt
// ---------------------------------------------------------------------------

const DOC_FIELDS = ["title", "description", "canonical_url", "order", "applies_to", "scope", "related", "sources"];
const CORPUS_RULE = "=".repeat(80);

const slugify = (text) =>
  text.toLowerCase().replace(/[^\p{L}\p{N}\s_-]/gu, "").trim().replace(/\s+/g, "-");

// Every site/src/docs/*.md, in reading order. Each starts with a front matter block of
// `key: value` lines holding exactly DOC_FIELDS.
function loadDocs() {
  const docs = fs
    .readdirSync(DOCS_DIR)
    .filter((name) => name.endsWith(".md"))
    .map((name) => {
      const file = `docs/${name}`;
      const source = readSrc(file);
      const front = source.match(/^---\n([\s\S]*?)\n---\n/);
      if (!front) throw new Error(`${file}: must start with a --- metadata block`);
      const meta = {};
      for (const line of front[1].split("\n")) {
        const m = line.match(/^([a-z_]+): (.+)$/);
        if (!m) throw new Error(`${file}: bad metadata line "${line}"`);
        meta[m[1]] = m[2].trim();
      }
      for (const field of DOC_FIELDS) if (!meta[field]) throw new Error(`${file}: metadata lacks "${field}"`);
      for (const source of meta.sources.split(", ")) {
        if (!fs.existsSync(path.join(SITE_DIR, "..", source))) throw new Error(`${file}: no such source file "${source}"`);
      }
      return { slug: name.slice(0, -3), file, source, meta, body: source.slice(front[0].length), bodyLine: front[0].split("\n").length };
    });
  docs.sort((a, b) => Number(a.meta.order) - Number(b.meta.order));
  return docs;
}

// Inline Markdown: code spans, links, bold and italics. Everything else is literal text.
function inlineMarkdown(text, ctx) {
  const held = [];
  const hold = (html) => `\u0000${held.push(html) - 1}\u0000`;
  let out = text.replace(/(`+)(.+?)\1(?!`)/g, (_, ticks, code) => {
    const body = ticks.length > 1 ? code.replace(/^ (.*) $/, "$1") : code;
    return hold(`<code>${esc(body)}</code>`);
  });
  out = esc(out);
  out = out.replace(/\[([^\]]+)\]\(([^()\s]+)\)/g, (_, label, target) => {
    const href = target.replace(/&amp;/g, "&");
    ctx.links.push(href);
    if (/^https?:/.test(href)) {
      return `${hold(`<a href="${esc(href)}" target="_blank" rel="noopener">`)}${label}${hold("</a>")}`;
    }
    // The raw files link to each other as .md; the rendered pages link to the rendered pages.
    const page = href.replace(/^([\w-]+)\.md(?=#|$)/, "$1.html");
    return `${hold(`<a href="${esc(page)}">`)}${label}${hold("</a>")}`;
  });
  out = out.replace(/\*\*(.+?)\*\*/g, "<strong>$1</strong>").replace(/(^|[^*\w])\*([^*\s][^*]*?)\*(?![*\w])/g, "$1<em>$2</em>");
  while (/\u0000\d+\u0000/.test(out)) out = out.replace(/\u0000(\d+)\u0000/g, (_, i) => held[Number(i)]);
  return out;
}

// Cells of one table row. A literal pipe inside a cell is written \|, in code spans too.
function tableCells(line) {
  const cells = [];
  let cell = "";
  const text = line.trim().replace(/^\|/, "").replace(/(?<!\\)\|$/, "");
  for (let i = 0; i < text.length; i++) {
    if (text[i] === "\\" && text[i + 1] === "|") {
      cell += "|";
      i++;
    } else if (text[i] === "|") {
      cells.push(cell.trim());
      cell = "";
    } else cell += text[i];
  }
  cells.push(cell.trim());
  return cells;
}

// The subset of Markdown the docs use: ATX headings (with an optional {#anchor}), paragraphs,
// fences, tables, lists, quotes and rules. Anything that cannot be rendered faithfully throws.
function renderMarkdown(doc) {
  const ctx = { links: [], headings: [] };
  const lines = doc.body.split("\n");
  const ids = new Set(["main", "docs-md", "rail-label", "rail-fill", "rail-pct"]);
  const bad = (i, msg) => new Error(`${doc.file}:${doc.bodyLine + i}: ${msg}`);
  const isTable = (i) => /^\s*\|/.test(lines[i]) && /^\s*\|[\s:|-]+\|\s*$/.test(lines[i + 1] || "");
  const isItem = (line) => /^\s*(?:[-*]|\d+\.)\s+\S/.test(line);
  const isBlock = (i) => /^(#{1,6}\s|```|>|---+\s*$)/.test(lines[i]) || isItem(lines[i]) || isTable(i);
  let context = doc.meta.title;

  function list(start) {
    const indent = lines[start].match(/^\s*/)[0].length;
    const tag = /^\s*\d+\./.test(lines[start]) ? "ol" : "ul";
    let html = `<${tag}>`;
    let i = start;
    while (i < lines.length && isItem(lines[i]) && lines[i].match(/^\s*/)[0].length === indent) {
      let text = lines[i].replace(/^\s*(?:[-*]|\d+\.)\s+/, "");
      let nested = "";
      i++;
      while (i < lines.length && lines[i].trim() && lines[i].match(/^\s*/)[0].length > indent) {
        if (isItem(lines[i])) {
          const inner = list(i);
          nested += inner.html;
          i = inner.next;
        } else {
          if (/^\s*(```|\|)/.test(lines[i])) throw bad(i, "fences and tables may not sit inside a list");
          text += ` ${lines[i].trim()}`;
          i++;
        }
      }
      html += `<li>${inlineMarkdown(text, ctx)}${nested}</li>`;
    }
    return { html: `${html}</${tag}>`, next: i };
  }

  let html = "";
  for (let i = 0; i < lines.length; ) {
    const line = lines[i];
    if (!line.trim()) {
      i++;
      continue;
    }
    const heading = line.match(/^(#{1,6})\s+(.*?)(?:\s+\{#([\w-]+)\})?\s*$/);
    if (heading) {
      const level = heading[1].length;
      if (level > 3) throw bad(i, "headings go at most three levels deep");
      const text = heading[2];
      let id = heading[3] || slugify(text.replace(/`/g, ""));
      if (ids.has(id)) {
        if (heading[3]) throw bad(i, `duplicate anchor {#${id}}`);
        let n = 1;
        while (ids.has(`${id}-${n}`)) n++;
        id = `${id}-${n}`;
      }
      ids.add(id);
      ctx.headings.push({ level, id, text: text.replace(/`/g, "") });
      context = text.replace(/`/g, "");
      html += `<h${level} id="${esc(id)}">${inlineMarkdown(text, ctx)}<a class="anchor" href="#${esc(id)}" aria-label="Link to this section">#</a></h${level}>\n`;
      i++;
      continue;
    }
    const fence = line.match(/^```(\S*)\s*(.*)$/);
    if (fence) {
      const langName = LANGS[fence[1]] ? fence[1] : FENCE_LANG[fence[1]];
      if (!langName) throw bad(i, `unknown code fence language "${fence[1]}"`);
      const end = lines.indexOf("```", i + 1);
      if (end < 0) throw bad(i, "code fence is never closed");
      html += `${codeFigure(lines.slice(i + 1, end).join("\n"), langName, fence[2] || context)}\n`;
      i = end + 1;
      continue;
    }
    if (isTable(i)) {
      const head = tableCells(line);
      let body = "";
      let r = i + 2;
      for (; r < lines.length && /^\s*\|/.test(lines[r]); r++) {
        const cells = tableCells(lines[r]);
        if (cells.length !== head.length) throw bad(r, `table row has ${cells.length} cells, its header has ${head.length}`);
        body += `<tr>${cells.map((c) => `<td>${inlineMarkdown(c, ctx)}</td>`).join("")}</tr>`;
      }
      if (tableCells(lines[i + 1]).length !== head.length) throw bad(i + 1, "table rule does not match its header");
      html +=
        `<div class="table-wrap" tabindex="0"><table><thead><tr>${head.map((c) => `<th scope="col">${inlineMarkdown(c, ctx)}</th>`).join("")}</tr></thead>` +
        `<tbody>${body}</tbody></table></div>\n`;
      i = r;
      continue;
    }
    if (/^\s*\|/.test(line)) throw bad(i, "table without a header rule");
    if (isItem(line)) {
      const block = list(i);
      html += `${block.html}\n`;
      i = block.next;
      continue;
    }
    if (line.startsWith(">")) {
      const quoted = [];
      while (i < lines.length && lines[i].startsWith(">")) quoted.push(lines[i++].replace(/^>\s?/, ""));
      html += `<div class="note"><span class="mk" aria-hidden="true">!</span><p>${inlineMarkdown(quoted.join(" "), ctx)}</p></div>\n`;
      continue;
    }
    if (/^---+\s*$/.test(line)) {
      html += "<hr>\n";
      i++;
      continue;
    }
    const para = [];
    while (i < lines.length && lines[i].trim() && (para.length === 0 || !isBlock(i))) para.push(lines[i++].trim());
    html += `<p>${inlineMarkdown(para.join(" "), ctx)}</p>\n`;
  }
  return { html, ...ctx };
}

function docPage(doc, docs) {
  const { html, headings } = renderMarkdown(doc);
  const { meta } = doc;
  const ctx = { links: [] };
  const metaRows = DOC_FIELDS.filter((f) => !["title", "description", "order"].includes(f))
    .map((f) => {
      const value = f === "sources" ? meta[f].split(", ").map((s) => `\`${s}\``).join(", ") : meta[f];
      return `<tr><th scope="row">${f}</th><td>${inlineMarkdown(value, ctx)}</td></tr>`;
    })
    .join("");
  const sidebar = docs
    .map((d, i) => {
      const here = d.slug === doc.slug ? ' class="is-here" aria-current="page"' : "";
      return `<li><a${here} href="${d.slug}.html"><span class="idx">${String(i).padStart(2, "0")}</span> ${esc(d.meta.title)}</a></li>`;
    })
    .join("\n        ");
  const sections = headings
    .filter((h) => h.level === 2)
    .map((h, i) => `<li><a href="#${h.id}"><span class="idx">${String(i + 1).padStart(2, "0")}</span> ${esc(h.text)}</a></li>`)
    .join("\n        ");
  const at = docs.indexOf(doc);
  const step = (d, label) => (d ? `<a href="${d.slug}.html">${label}: ${esc(d.meta.title)}</a>` : "<span></span>");

  // The shared partials are written for the root pages; move their relative links up one level.
  const partial = (name) =>
    markCurrent(inlinePartials(`{{> ${name}}}`, doc.file), "docs/index.html").replace(
      /\b(href|src)="(?!https?:|mailto:|data:|#)([^"]+)"/g,
      (_, key, target) => `${key}="../${target}"`,
    );

  return `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>${esc(meta.title)}: Bloodgres reference</title>
<meta name="description" content="${esc(meta.description)}">
${seoHead({
  page: `docs/${doc.slug}.html`,
  title: `${meta.title}: Bloodgres reference`,
  description: meta.description,
  kind: "TechArticle",
  trail:
    doc.slug === "index"
      ? [["Bloodgres", "index.html"], [meta.title, "docs/index.html"]]
      : [["Bloodgres", "index.html"], ["Reference", "docs/index.html"], [meta.title, `docs/${doc.slug}.html`]],
})}
<link rel="alternate" type="text/markdown" href="${doc.slug}.md" title="Raw Markdown">
${partial("head")}
</head>
<body data-page="DOCS">
${partial("header")}

<main class="shell" id="main">
  <div class="llm-bar">
    <span class="llm-label"><span class="pulse-dot" aria-hidden="true"></span> LLM ACCESS</span>
    <a href="${doc.slug}.md">RAW .MD</a>
    <a href="../llms.txt">llms.txt</a>
    <a href="../llms-full.txt">llms-full.txt</a>
    <button type="button" class="copy-btn" data-copy data-copy-from="docs-md" aria-label="Copy this page as Markdown"><span class="copy-label">COPY MARKDOWN</span></button>
  </div>
  <div class="doc-layout">
    <nav class="toc docs-toc" aria-label="Documentation">
      <p class="toc-title">REFERENCE</p>
      <ol>
        ${sidebar}
      </ol>
      <p class="toc-title">ON THIS PAGE</p>
      <ol>
        ${sections}
      </ol>
    </nav>
    <article class="panel md">
<div class="table-wrap md-meta" tabindex="0"><table><tbody>${metaRows}</tbody></table></div>
${html}
<nav class="md-steps" aria-label="Previous and next reference">${step(docs[at - 1], "Previous")}${step(docs[at + 1], "Next")}</nav>
    </article>
  </div>
  <textarea id="docs-md" hidden readonly aria-label="Markdown source">
${esc(doc.source)}</textarea>
</main>

${partial("footer")}
</body>
</html>
`;
}

const byteLength = (text) => Buffer.byteLength(text, "utf8");

function fullCorpus(docs) {
  const parts = docs.map(
    (d) => `${CORPUS_RULE}\nFILE: docs/${d.slug}.md\nURL: ${d.meta.canonical_url}\n${CORPUS_RULE}\n\n${d.source.trimEnd()}\n`,
  );
  return `# Bloodgres: complete reference documentation (${docs.length} files, in reading order)\n\n${parts.join("\n")}`;
}

function llmsIndex(docs, full) {
  const kb = (n) => `${n.toLocaleString("en-US")} bytes`;
  const item = (d) => `- [${d.meta.title}](${d.meta.canonical_url}): ${d.meta.description} (${kb(byteLength(d.source))})`;
  const [index, ...rest] = docs;
  return `# Bloodgres

> ${index.meta.description}

Everything below is plain Markdown. Read the index first, then only the files the task needs. The files
are listed in reading order. Every statement in them was checked against the Bloodgres source tree.

## Start here

${item(index)}
- [Complete corpus](${SITE_URL}llms-full.txt): all ${docs.length} files below joined into one text file, in the same order. (${kb(byteLength(full))})

## Reference

${rest.map(item).join("\n")}

## Optional

- [Guides](${SITE_URL}guides.html): step-by-step setup guides as HTML.
- [Examples](${SITE_URL}examples.html): worked application examples as HTML.
- [Architecture and benchmarks](${SITE_URL}architecture.html): design notes and measurements as HTML.
- [Capabilities and roadmap](${SITE_URL}roadmap.html): what is shipped and what is planned, as HTML.
`;
}

function buildDocs() {
  const docs = loadDocs();
  fs.mkdirSync(path.join(DIST_DIR, "docs"), { recursive: true });
  for (const doc of docs) {
    fs.copyFileSync(path.join(SRC_DIR, doc.file), path.join(DIST_DIR, doc.file));
    fs.writeFileSync(path.join(DIST_DIR, `docs/${doc.slug}.html`), docPage(doc, docs), "utf8");
  }
  const full = fullCorpus(docs);
  fs.writeFileSync(path.join(DIST_DIR, "llms-full.txt"), full, "utf8");
  fs.writeFileSync(path.join(DIST_DIR, "llms.txt"), llmsIndex(docs, full), "utf8");
  return docs;
}

// Every HTML page of the site, in the order the sitemap lists them.
const allPages = (docs) => [...PAGES, ...docs.map((d) => `docs/${d.slug}.html`)];

// The machine-readable half of the docs. The HTML half goes through the same checks as every page.
function checkDocs(docs, pages, fail) {
  const read = (rel) => fs.readFileSync(path.join(DIST_DIR, rel), "utf8");
  const index = read("llms.txt");
  const full = read("llms-full.txt");
  const hub = read("docs/index.md");
  const orders = new Set();
  let links = 0;
  let md = 0;

  if (docs[0].slug !== "index") fail("docs/index.md must come first in reading order");
  for (const doc of docs) {
    const { file, slug, source, meta } = doc;
    md += byteLength(source);
    if (orders.has(meta.order)) fail(`${file}: order ${meta.order} is used twice`);
    orders.add(meta.order);
    if (meta.canonical_url !== `${SITE_URL}docs/${slug}.md`) fail(`${file}: wrong canonical_url ${meta.canonical_url}`);
    if (read(file) !== source) fail(`${file}: the published copy differs from its source`);
    if (source.includes(CORPUS_RULE)) fail(`${file}: contains the llms-full.txt delimiter`);
    if (!full.includes(`FILE: ${file}\n`) || !full.includes(source.trimEnd())) fail(`llms-full.txt: lacks ${file}`);
    if (!index.includes(`(${meta.canonical_url})`)) fail(`llms.txt: does not list ${file}`);
    if (slug !== "index" && !hub.includes(`](${slug}.md`)) fail(`docs/index.md: does not link to ${slug}.md`);

    const found = renderMarkdown(doc).links;
    for (const field of ["related", "scope"]) inlineMarkdown(meta[field], { links: found });
    for (const ref of found) {
      links++;
      if (/^https:/.test(ref)) continue;
      if (/^(\/|[a-z]+:)/i.test(ref)) {
        fail(`${file}: link must be relative or https: ${ref}`);
        continue;
      }
      const [target, fragment] = ref.split("#");
      const rel = target ? path.posix.join("docs", target) : file;
      if (rel.startsWith("..") || !fs.existsSync(path.join(DIST_DIR, rel))) {
        fail(`${file}: Markdown link points to a missing file: ${ref}`);
      } else if (fragment !== undefined) {
        const page = pages.get(rel.replace(/\.md$/, ".html"));
        if (!page || !page.ids.has(fragment)) fail(`${file}: broken Markdown anchor ${ref}`);
      }
    }
  }
  for (const m of index.matchAll(/\]\(([^)]+)\)/g)) {
    links++;
    const target = m[1].startsWith(SITE_URL) ? m[1].slice(SITE_URL.length) : null;
    if (!target || !fs.existsSync(path.join(DIST_DIR, target))) fail(`llms.txt: broken link ${m[1]}`);
  }
  return { links, md, index: byteLength(index), full: byteLength(full) };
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
  for (const [name, data] of Object.entries(generatedAssets())) fs.writeFileSync(path.join(DIST_DIR, name), data);
  const docs = buildDocs();
  fs.writeFileSync(path.join(DIST_DIR, "sitemap.xml"), sitemap(allPages(docs)), "utf8");
  fs.writeFileSync(path.join(DIST_DIR, "robots.txt"), robots(), "utf8");
  fs.writeFileSync(path.join(DIST_DIR, ".nojekyll"), "", "utf8");
}

// ---------------------------------------------------------------------------
// Verification
// ---------------------------------------------------------------------------

function attr(tag, name) {
  const m = tag.match(new RegExp(`\\s${name}="([^"]*)"`));
  return m ? m[1] : null;
}

// What search engines and link previews read, for every page and for the site as a whole.
function checkSeo(pages, fail) {
  const metaTag = (html, key) => {
    const found = [...html.matchAll(new RegExp(`<meta (?:name|property)="${key}" content="([^"]*)">`, "g"))];
    return found.length === 1 ? found[0][1] : null;
  };
  const titles = new Map();
  const descriptions = new Map();

  for (const [page, { html }] of pages) {
    const url = canonicalUrl(page);
    const title = (html.match(/<title>([^<]+)<\/title>/) || [])[1];
    const description = metaTag(html, "description");
    const canonical = [...html.matchAll(/<link rel="canonical" href="([^"]*)">/g)];
    if (canonical.length !== 1 || canonical[0][1] !== url) fail(`${page}: needs exactly one canonical link to ${url}`);

    for (const [text, seen, what] of [[title, titles, "title"], [description, descriptions, "meta description"]]) {
      if (seen.has(text)) fail(`${page}: same ${what} as ${seen.get(text)}`);
      seen.set(text, page);
    }
    if (PAGES.includes(page) && description && unesc(description).length > DESCRIPTION_MAX) {
      fail(`${page}: meta description is ${unesc(description).length} characters; search results cut it after ${DESCRIPTION_MAX}`);
    }

    const expected = {
      "og:title": title,
      "og:description": description,
      "og:url": url,
      "og:image": SITE_URL + SOCIAL_CARD.file,
      "og:image:width": String(SOCIAL_CARD.width),
      "og:image:height": String(SOCIAL_CARD.height),
      "og:site_name": "Bloodgres",
      "twitter:card": "summary_large_image",
      "twitter:image": SITE_URL + SOCIAL_CARD.file,
    };
    for (const [key, want] of Object.entries(expected)) {
      if (metaTag(html, key) !== want) fail(`${page}: wrong or missing ${key}`);
    }
    for (const key of ["og:type", "og:image:alt", "twitter:image:alt", "robots"]) {
      if (!metaTag(html, key)) fail(`${page}: missing ${key}`);
    }

    const data = [...html.matchAll(/<script type="application\/ld\+json">([\s\S]*?)<\/script>/g)];
    if (data.length !== 1) {
      fail(`${page}: expected exactly one JSON-LD block`);
    } else {
      try {
        const graph = JSON.parse(data[0][1])["@graph"];
        if (!graph.some((node) => node.url === url)) fail(`${page}: JSON-LD does not describe ${url}`);
        for (const node of graph.filter((n) => n["@type"] === "BreadcrumbList")) {
          for (const item of node.itemListElement) {
            if (![...pages.keys()].some((p) => canonicalUrl(p) === item.item)) fail(`${page}: breadcrumb to an unknown page ${item.item}`);
          }
        }
      } catch (err) {
        fail(`${page}: JSON-LD does not parse: ${err.message}`);
      }
    }

    if (!html.includes(inlineMark("brand-mark"))) fail(`${page}: the header does not show the mark that site/logo.mjs draws`);
  }

  const read = (rel) => fs.readFileSync(path.join(DIST_DIR, rel));
  const generated = generatedAssets();
  for (const [name, data] of Object.entries(generated)) {
    if (!fs.existsSync(path.join(DIST_DIR, name)) || Buffer.compare(read(name), Buffer.from(data)) !== 0) {
      fail(`${name}: is not what site/logo.mjs draws`);
    }
  }
  const card = read(SOCIAL_CARD.file);
  if (card.readUInt32BE(16) !== SOCIAL_CARD.width || card.readUInt32BE(20) !== SOCIAL_CARD.height) {
    fail(`${SOCIAL_CARD.file}: must be ${SOCIAL_CARD.width} x ${SOCIAL_CARD.height}`);
  }

  const listed = [...read("sitemap.xml").toString("utf8").matchAll(/<loc>([^<]+)<\/loc>/g)].map((m) => unesc(m[1]));
  const wanted = [...pages.keys()].map(canonicalUrl);
  for (const url of wanted) if (!listed.includes(url)) fail(`sitemap.xml: does not list ${url}`);
  for (const url of listed) if (!wanted.includes(url)) fail(`sitemap.xml: lists a page that does not exist: ${url}`);
  if (new Set(listed).size !== listed.length) fail("sitemap.xml: lists a page twice");

  const rules = read("robots.txt").toString("utf8");
  if (!rules.includes(`\nSitemap: ${SITE_URL}sitemap.xml\n`)) fail("robots.txt: does not name the sitemap");
  if (/^Disallow:\s*\S/m.test(rules)) fail("robots.txt: must not block any path");
  for (const file of ["llms.txt", "llms-full.txt"]) {
    if (!rules.includes(SITE_URL + file)) fail(`robots.txt: does not point to ${file}`);
  }
  return { generated: Object.keys(generated).length, urls: listed.length };
}

function check() {
  const problems = [];
  const fail = (msg) => problems.push(msg);
  const pages = new Map();

  const docs = loadDocs();
  for (const page of allPages(docs)) {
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
    if (PAGES.includes(page) && !/<figure class="dots3d[^"]*" data-scene="/.test(html)) fail(`${page}: has no 3D blood-dot scene`);

    for (const m of html.matchAll(/<(a|link|script|img|source|iframe)\b[^>]*>/g)) {
      const tag = m[0];
      const kind = m[1];
      const ref = attr(tag, kind === "a" || kind === "link" ? "href" : "src");
      if (ref === null) {
        if (kind === "a") fail(`${page}: <a> without href: ${tag}`);
        continue;
      }
      if (/^(https?:)?\/\//.test(ref)) {
        // The canonical link names this page's own address; checkSeo verifies it. It loads nothing.
        if (kind === "link" && attr(tag, "rel") === "canonical") continue;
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
      const relative = filePart.split("?")[0];
      // Links resolve from the page's own directory: docs/ pages sit one level down.
      const file = path.posix.join(path.posix.dirname(page), relative);
      if (relative === "") {
        anchors++;
        if (!fragment) fail(`${page}: empty link href="${ref}"`);
        else if (!ids.has(fragment)) fail(`${page}: broken anchor #${fragment}`);
        continue;
      }
      links++;
      if (file.startsWith("..")) {
        fail(`${page}: link leaves the site: ${ref}`);
        continue;
      }
      if (!fs.existsSync(path.join(DIST_DIR, file)) || fs.statSync(path.join(DIST_DIR, file)).isDirectory()) {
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

  const corpus = checkDocs(docs, pages, fail);
  const seo = checkSeo(pages, fail);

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
    `ok: built ${PAGES.length} pages + ${docs.length} docs pages + ${ASSETS.length + seo.generated} assets into site/dist/ (${bytes.toLocaleString("en-US")} bytes)`,
  );
  console.log(
    `ok: canonical, Open Graph, Twitter Card and JSON-LD on ${pages.size} pages, sitemap.xml (${seo.urls} URLs), robots.txt, ` +
      `${seo.generated} files drawn from logo.mjs`,
  );
  console.log(
    `ok: ${docs.length} docs/*.md (${corpus.md.toLocaleString("en-US")} bytes), ${corpus.links} Markdown links, ` +
      `llms.txt (${corpus.index.toLocaleString("en-US")} bytes), llms-full.txt (${corpus.full.toLocaleString("en-US")} bytes)`,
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
    ".png": "image/png",
    ".xml": "application/xml; charset=utf-8",
    ".css": "text/css; charset=utf-8",
    ".js": "application/javascript; charset=utf-8",
    ".json": "application/json; charset=utf-8",
    ".md": "text/markdown; charset=utf-8",
    ".txt": "text/plain; charset=utf-8",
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
