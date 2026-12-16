import { existsSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { closeMermaid, renderMermaid } from "./mermaid.mjs";

const docsRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../../docs");

function rewriteDocLink(url, fileURL) {
  if (!url) return null;
  const hashIndex = url.indexOf("#");
  const raw = hashIndex === -1 ? url : url.slice(0, hashIndex);
  const hash = hashIndex === -1 ? "" : url.slice(hashIndex);
  if (!raw.endsWith(".md")) return null;
  if (/^[a-z][a-z0-9+.-]*:/i.test(raw)) return null;
  let decoded = raw;
  try {
    decoded = decodeURIComponent(raw);
  } catch {
    decoded = raw;
  }
  const abs = path.resolve(path.dirname(fileURLToPath(fileURL)), decoded);
  const rel = path.relative(docsRoot, abs);
  if (!rel || rel.startsWith("..") || path.isAbsolute(rel)) return null;
  if (!existsSync(abs)) return false;
  const id = rel.split(path.sep).join("/").replace(/\.md$/, "");
  if (!id) return null;
  if (id === "README" || id === "readme") return `/docs${hash}`;
  return `/docs/${id}${hash}`;
}

function oneBlock(svg) {
  return svg.replace(/\n{2,}/g, "\n").trim();
}

export const docsMarkdownPlugin = {
  name: "streambot-docs",
  link(node, context) {
    if (!context.fileURL) return;
    const next = rewriteDocLink(node.url, context.fileURL);
    if (next === false) {
      context.replaceNode(node, { type: "text", value: context.textContent(node) });
      return;
    }
    if (next && next !== node.url) context.setField(node, "url", next);
  },
  async code(node, context) {
    const lang = (node.lang || "").split(/\s+/)[0];
    if (lang !== "mermaid") return;
    let svg;
    try {
      svg = await renderMermaid(node.value);
    } catch (err) {
      await closeMermaid();
      throw err;
    }
    const html = `<figure class="diagram" role="img" aria-label="Diagram">${oneBlock(svg)}</figure>`;
    context.replaceNode(node, { raw: html, mdxExpressions: false });
  },
};
