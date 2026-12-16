import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const dist = path.join(root, "dist");
const errors = [];

function fail(message) {
  errors.push(message);
}

function read(rel) {
  const file = path.join(dist, rel);
  if (!fs.existsSync(file)) {
    fail(`missing ${rel}`);
    return "";
  }
  return fs.readFileSync(file, "utf8");
}

const html = read("index.html");
const robots = read("robots.txt");
const llms = read("llms.txt");
const llmsFull = read("llms-full.txt");

if (!fs.existsSync(path.join(dist, "fonts/OFL.txt"))) fail("missing fonts/OFL.txt");

const sitemap = ["sitemap-index.xml", "sitemap.xml"].find((name) =>
  fs.existsSync(path.join(dist, name)),
);
if (!sitemap) fail("missing sitemap-index.xml");

const ogPath = path.join(dist, "og.png");
if (!fs.existsSync(ogPath)) {
  fail("missing og.png");
} else {
  const png = fs.readFileSync(ogPath);
  const width = png.readUInt32BE(16);
  const height = png.readUInt32BE(20);
  if (width !== 1200 || height !== 630) fail(`og.png is ${width}x${height}, expected 1200x630`);
}

if ((html.match(/<h1[\s>]/g) || []).length !== 1) fail("expected exactly one h1");
const h1 = html.match(/<h1[^>]*>([\s\S]*?)<\/h1>/);
const h1Text = h1 ? h1[1].replace(/<[^>]+>/g, "").replace(/\s+/g, " ").trim() : "";
if (h1Text !== "Free self-hosted multistreaming software") fail(`unexpected h1: ${h1Text}`);

const headings = [...html.matchAll(/<h([1-3])[\s>]/g)].map((match) => Number(match[1]));
let last = 0;
for (const level of headings) {
  if (level > last + 1) fail(`heading jump from h${last} to h${level}`);
  last = level;
}

const canonical = html.match(/<link rel="canonical" href="([^"]+)"/);
if (!canonical) fail("missing canonical");
const origin = canonical ? new URL(canonical[1]).origin : "";

for (const tag of [
  'property="og:title"',
  'property="og:description"',
  'property="og:image"',
  'name="twitter:card"',
  'content="summary_large_image"',
]) {
  if (!html.includes(tag)) fail(`missing ${tag}`);
}

const blocks = [...html.matchAll(/<script type="application\/ld\+json">([\s\S]*?)<\/script>/g)];
if (!blocks.length) fail("missing JSON-LD");
let graph = [];
for (const block of blocks) {
  try {
    const data = JSON.parse(block[1]);
    graph = graph.concat(data["@graph"] || [data]);
  } catch (err) {
    fail(`JSON-LD did not parse: ${err.message}`);
  }
}

const software = graph.find((node) => node["@type"] === "SoftwareApplication");
const faq = graph.find((node) => node["@type"] === "FAQPage");
const person = graph.find((node) => node["@type"] === "Person");
if (!software) fail("JSON-LD missing SoftwareApplication");
if (!faq) fail("JSON-LD missing FAQPage");
if (!person) fail("JSON-LD missing Person");
if (software) {
  if (software.name !== "Stream Bot") fail("SoftwareApplication name");
  if (software.alternateName !== "streambot") fail("SoftwareApplication alternateName");
  if (!software.applicationCategory) fail("missing applicationCategory");
  if (!software.operatingSystem) fail("missing operatingSystem");
  if (String(software.offers?.price) !== "0") fail("offers.price is not 0");
  if (!String(software.license || "").includes("MIT")) fail("missing license");
  if (software.codeRepository !== "https://github.com/alemaxxing/streambot") {
    fail("codeRepository");
  }
}
if (faq) {
  const count = faq.mainEntity?.length ?? 0;
  if (count < 8 || count > 12) fail(`FAQ count ${count}`);
  for (const item of faq.mainEntity || []) {
    if (!html.includes(item.name)) fail(`FAQ question not in HTML: ${item.name}`);
  }
}
if (person) {
  const same = person.sameAs || [];
  if (!same.includes("https://github.com/alemaxxing")) fail("author GitHub sameAs");
  if (!same.includes("https://x.com/iamavalex")) fail("author X sameAs");
}

for (const phrase of [
  "docker build -t streambot .",
  "cargo run --release",
  "cargo build --release",
  "./target/release/streambot",
  "docker compose up --build",
  "STREAMBOT_DASHBOARD_TOKEN",
  "STREAMBOT_INGEST_KEY",
]) {
  if (!html.includes(phrase)) fail(`HTML missing command: ${phrase}`);
}

if (!html.includes('href="/docs"')) fail("home missing /docs");

for (const word of ["seamless", "powerful", "blazing", "revolutionary"]) {
  if (html.toLowerCase().includes(word)) fail(`fluff word: ${word}`);
}

if (/<iframe[\s>]/i.test(html)) fail("unexpected iframe");
if (/fonts\.googleapis|googletagmanager|cdn\.jsdelivr|unpkg\.com/i.test(html)) {
  fail("unexpected third-party host");
}

for (const file of [llms, llmsFull]) {
  if (!file.includes("Stream Bot") || !file.includes("streambot")) {
    fail("llms text missing both names");
  }
}
if (!llmsFull.includes("encoded to AAC") && !llmsFull.includes("encodes Opus audio to AAC")) {
  fail("llms-full missing the browser audio fact");
}
if (!html.includes("encoded to AAC")) fail("HTML missing the browser audio fact");
if (!robots.includes("User-agent: *") || !robots.includes("Allow: /")) fail("robots default allow");
for (const bot of ["GPTBot", "ClaudeBot", "PerplexityBot", "Google-Extended"]) {
  if (!robots.includes(`User-agent: ${bot}`)) fail(`robots missing ${bot}`);
}
if (sitemap && origin && !robots.includes(`Sitemap: ${origin}/${sitemap}`)) {
  fail("robots sitemap URL");
}

function fileForPath(pathname) {
  const rel = decodeURIComponent(pathname.replace(/^\//, ""));
  const candidates = rel
    ? [rel, `${rel}.html`, path.join(rel, "index.html")]
    : ["index.html"];
  return candidates.find((candidate) => fs.existsSync(path.join(dist, candidate))) ?? "";
}

function checkLinks(pageHtml, fromPath) {
  const ids = new Set([...pageHtml.matchAll(/\sid="([^"]+)"/g)].map((match) => match[1]));
  const attrs = [...pageHtml.matchAll(/\s(?:href|src)="([^"]+)"/g)].map((match) => match[1]);
  for (const value of attrs) {
    if (value.startsWith("data:") || value.startsWith("mailto:")) continue;
    let url;
    try {
      url = new URL(value, `${origin}/`);
    } catch {
      fail(`${fromPath} bad URL ${value}`);
      continue;
    }
    if (url.origin !== origin) continue;
    if (url.pathname.includes("..")) {
      fail(`${fromPath} unsafe path ${url.pathname}`);
      continue;
    }
    const target = url.pathname === "/" ? "/" : url.pathname.replace(/\/$/, "") || "/";
    const samePage = value.startsWith("#") || target === fromPath;
    if (url.hash && samePage) {
      const id = decodeURIComponent(url.hash.slice(1));
      if (id && !ids.has(id)) fail(`${fromPath} missing #${id}`);
      continue;
    }
    const file = fileForPath(url.pathname);
    if (!file) {
      fail(`${fromPath} unresolved ${url.pathname}`);
      continue;
    }
    if (!url.hash) continue;
    const targetHtml = fs.readFileSync(path.join(dist, file), "utf8");
    const targetIds = new Set([...targetHtml.matchAll(/\sid="([^"]+)"/g)].map((match) => match[1]));
    const id = decodeURIComponent(url.hash.slice(1));
    if (id && !targetIds.has(id)) fail(`${fromPath} missing ${url.pathname}#${id}`);
  }
}

function htmlFiles(dir, base = "") {
  const out = [];
  for (const name of fs.readdirSync(dir)) {
    const abs = path.join(dir, name);
    const rel = base ? `${base}/${name}` : name;
    if (fs.statSync(abs).isDirectory()) out.push(...htmlFiles(abs, rel));
    else if (name.endsWith(".html")) out.push(rel);
  }
  return out;
}

function publicPath(rel) {
  if (rel === "index.html") return "/";
  if (rel.endsWith("/index.html")) return `/${rel.slice(0, -"/index.html".length)}`;
  if (rel.endsWith(".html")) return `/${rel.slice(0, -".html".length)}`;
  return `/${rel}`;
}

const sitemapXml = fs
  .readdirSync(dist)
  .filter((name) => name.startsWith("sitemap") && name.endsWith(".xml"))
  .map((name) => read(name))
  .join("\n");
const pages = htmlFiles(dist);
const docPages = pages.filter((rel) => publicPath(rel) === "/docs" || publicPath(rel).startsWith("/docs/"));
if (!docPages.length) fail("missing /docs");

for (const rel of pages) {
  const page = rel === "index.html" ? html : read(rel);
  const pagePath = publicPath(rel);
  checkLinks(page, pagePath);
  const pageCanonical = page.match(/<link rel="canonical" href="([^"]+)"/);
  if (!pageCanonical) {
    fail(`${rel} missing canonical`);
  } else if (origin && new URL(pageCanonical[1]).pathname !== pagePath) {
    fail(`${rel} canonical is ${pageCanonical[1]}`);
  }
  for (const tag of ['property="og:title"', 'property="og:description"', 'property="og:url"', 'property="og:image"']) {
    if (!page.includes(tag)) fail(`${rel} missing ${tag}`);
  }
  if (pagePath.startsWith("/docs")) {
    const h1s = page.match(/<h1[\s>]/g) || [];
    if (h1s.length !== 1) fail(`${rel} expected one h1, found ${h1s.length}`);
    const docH1 = page.match(/<h1[^>]*>([\s\S]*?)<\/h1>/);
    const docTitle = docH1 ? docH1[1].replace(/<[^>]+>/g, "").replace(/\s+/g, " ").trim() : "";
    if (docTitle && !llmsFull.includes(docTitle)) fail(`llms-full missing ${docTitle}`);
    if (origin && !llms.includes(`${origin}${pagePath}`)) fail(`llms.txt missing ${pagePath}`);
    if (origin && sitemapXml && !sitemapXml.includes(`<loc>${origin}${pagePath}</loc>`)) {
      fail(`sitemap missing ${pagePath}`);
    }
  }
  for (const word of ["seamless", "powerful", "blazing", "revolutionary"]) {
    if (page.toLowerCase().includes(word)) fail(`${rel} fluff word: ${word}`);
  }
}

if (errors.length) {
  console.error(errors.join("\n"));
  process.exit(1);
}

console.log("site check ok");
