const preferred = [
  "getting-started",
  "sources/obs",
  "sources/browser",
  "destinations",
  "docker",
  "troubleshooting",
  "faq",
  "configuration",
  "http-api",
  "security",
  "architecture",
  "decisions",
  "v1-proof",
];

const indexDescription =
  "Guides and reference for installing, configuring, and running Stream Bot.";

function isReadme(id) {
  return id === "README" || id === "readme";
}

function clip(text, max = 180) {
  const line = text.replace(/\s+/g, " ").trim();
  if (line.length <= max) return line;
  const cut = line.slice(0, max - 1);
  const space = cut.lastIndexOf(" ");
  return `${(space > 80 ? cut.slice(0, space) : cut).trimEnd()}...`;
}

function firstParagraph(body) {
  const lines = body.replace(/\r\n/g, "\n").split("\n");
  const para = [];
  let started = false;
  for (const line of lines) {
    const trimmed = line.trim();
    if (!started) {
      if (
        !trimmed ||
        trimmed.startsWith("#") ||
        trimmed.startsWith("```") ||
        trimmed.startsWith("|") ||
        trimmed === "---"
      ) {
        continue;
      }
      started = true;
    }
    if (!trimmed || trimmed.startsWith("#") || trimmed.startsWith("```")) break;
    para.push(trimmed);
  }
  return para.join(" ");
}

function titleFromBody(body, id) {
  const match = body.match(/^#\s+(.+)$/m);
  if (match) return match[1].replace(/[`*_]/g, "").trim();
  const name = (id.split("/").pop() || id).replace(/-/g, " ");
  return name.charAt(0).toUpperCase() + name.slice(1);
}

function idFromHref(href) {
  const raw = href.trim().replace(/^<|>$/g, "");
  const pathPart = raw.split("#")[0].split("?")[0].trim();
  if (!pathPart.endsWith(".md")) return null;
  if (/^[a-z][a-z0-9+.-]*:/i.test(pathPart)) return null;
  let decoded = pathPart;
  try {
    decoded = decodeURIComponent(pathPart);
  } catch {
    decoded = pathPart;
  }
  const parts = [];
  for (const part of decoded.replace(/^\.\//, "").split("/")) {
    if (!part || part === ".") continue;
    if (part === "..") {
      if (!parts.length) return null;
      parts.pop();
      continue;
    }
    parts.push(part);
  }
  const id = parts.join("/").replace(/\.md$/, "");
  return id || null;
}

function readmeOrder(body) {
  const ids = [];
  const labels = new Map();
  const re = /\[([^\]]+)\]\(([^)\s]+)(?:\s+"[^"]*")?\)/g;
  for (const match of body.matchAll(re)) {
    if (match.index > 0 && body[match.index - 1] === "!") continue;
    const id = idFromHref(match[2]);
    if (!id || isReadme(id) || ids.includes(id)) continue;
    ids.push(id);
    const label = match[1].replace(/[`*_]/g, "").trim();
    if (label) labels.set(id, label);
  }
  return { ids, labels };
}

function describe(entry) {
  const data = entry.data || {};
  if (data.description) return clip(String(data.description));
  const paragraph = firstParagraph(entry.body || "");
  return clip(paragraph || titleFromBody(entry.body || "", entry.id));
}

export function orderDocs(entries) {
  const byId = new Map(entries.map((entry) => [entry.id, entry]));
  const readme = byId.get("README") || byId.get("readme") || null;
  const listed = [];
  const labels = new Map();
  if (readme) {
    const parsed = readmeOrder(readme.body || "");
    for (const id of parsed.ids) {
      if (!byId.has(id)) continue;
      listed.push(id);
      const label = parsed.labels.get(id);
      if (label) labels.set(id, label);
    }
  }
  const rest = preferred.filter((id) => byId.has(id) && !isReadme(id) && !listed.includes(id));
  const leftovers = [...byId.keys()]
    .filter((id) => !isReadme(id) && !listed.includes(id) && !rest.includes(id))
    .sort((a, b) => a.localeCompare(b));

  function page(id) {
    const entry = byId.get(id);
    const data = entry.data || {};
    const body = entry.body || "";
    const title = data.title ? String(data.title) : titleFromBody(body, id);
    return {
      href: `/docs/${id}`,
      title,
      navTitle: labels.get(id) || title,
      description: describe(entry),
      body,
      entryId: id,
    };
  }

  const indexBody = readme?.body || "";
  const indexData = readme?.data || {};
  const indexTitle = indexData.title
    ? String(indexData.title)
    : readme
      ? titleFromBody(indexBody, "Docs")
      : "Docs";
  const index = {
    href: "/docs",
    title: indexTitle,
    navTitle: indexTitle,
    description: indexData.description ? clip(String(indexData.description)) : readme ? describe(readme) : indexDescription,
    body: indexBody,
    entryId: readme ? readme.id : null,
  };
  if (!index.body) {
    const links = [...listed, ...rest, ...leftovers].map((id) => {
      const item = page(id);
      return `- [${item.navTitle}](${item.href})`;
    });
    index.body = ["# Docs", "", index.description, "", ...links].join("\n");
  }

  return { index, pages: [index, ...[...listed, ...rest, ...leftovers].map(page)] };
}
