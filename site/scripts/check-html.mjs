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
  "cargo build --release",
  "./target/release/streambot",
  "docker compose up --build",
  "STREAMBOT_DASHBOARD_TOKEN",
]) {
  if (!html.includes(phrase)) fail(`HTML missing command: ${phrase}`);
}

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

const ids = new Set([...html.matchAll(/\sid="([^"]+)"/g)].map((match) => match[1]));
const attrs = [...html.matchAll(/\s(?:href|src)="([^"]+)"/g)].map((match) => match[1]);
for (const value of attrs) {
  if (value.startsWith("data:") || value.startsWith("mailto:")) continue;
  let url;
  try {
    url = new URL(value, `${origin}/`);
  } catch {
    fail(`bad URL ${value}`);
    continue;
  }
  if (url.origin !== origin) continue;
  if (value.startsWith("#") || (url.pathname === "/" && url.hash)) {
    const id = decodeURIComponent((value.startsWith("#") ? value : url.hash).slice(1));
    if (id && !ids.has(id)) fail(`missing #${id}`);
    continue;
  }
  if (url.pathname.includes("..")) {
    fail(`unsafe path ${url.pathname}`);
    continue;
  }
  const rel = decodeURIComponent(url.pathname.replace(/^\//, ""));
  const candidates = rel
    ? [rel, `${rel}.html`, path.join(rel, "index.html")]
    : ["index.html"];
  const found = candidates.some((candidate) => fs.existsSync(path.join(dist, candidate)));
  if (!found) fail(`unresolved ${url.pathname}`);
}

if (errors.length) {
  console.error(errors.join("\n"));
  process.exit(1);
}

console.log("site check ok");
