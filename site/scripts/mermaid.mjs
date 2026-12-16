import { createRequire } from "node:module";
import { existsSync } from "node:fs";
import { chromium } from "playwright";

const require = createRequire(import.meta.url);

const theme = {
  startOnLoad: false,
  securityLevel: "strict",
  theme: "base",
  fontFamily: "Geist, ui-sans-serif, sans-serif",
  themeVariables: {
    darkMode: true,
    background: "#121212",
    fontFamily: "Geist, ui-sans-serif, sans-serif",
    primaryColor: "#1c1c1c",
    primaryTextColor: "#f3f3f3",
    primaryBorderColor: "#f3f3f3",
    secondaryColor: "#101010",
    secondaryTextColor: "#f3f3f3",
    secondaryBorderColor: "#b7b7b7",
    tertiaryColor: "#090909",
    tertiaryTextColor: "#f3f3f3",
    tertiaryBorderColor: "#9a9a9a",
    lineColor: "#b7b7b7",
    textColor: "#f3f3f3",
    mainBkg: "#1c1c1c",
    nodeBorder: "#f3f3f3",
    clusterBkg: "#101010",
    clusterBorder: "#b7b7b7",
    titleColor: "#f3f3f3",
    edgeLabelBackground: "#121212",
  },
  flowchart: { htmlLabels: false, curve: "linear" },
};

function chromeExecutable() {
  const candidates = [
    process.env.CHROME_PATH,
    "/usr/local/bin/google-chrome",
    "/usr/bin/google-chrome",
    "/usr/bin/google-chrome-stable",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
  ].filter(Boolean);
  return candidates.find((candidate) => existsSync(candidate));
}

let browserPromise;
let sequence = 0;

function launch() {
  if (!browserPromise) {
    const executablePath = chromeExecutable();
    browserPromise = chromium
      .launch({
        headless: true,
        executablePath,
        args: ["--no-sandbox", "--disable-dev-shm-usage"],
      })
      .catch((err) => {
        browserPromise = undefined;
        const where = executablePath ? ` at ${executablePath}` : "";
        throw new Error(
          `Mermaid could not start Chrome${where}. Install google-chrome or set CHROME_PATH. ${err.message}`,
        );
      });
  }
  return browserPromise;
}

function sanitize(svg) {
  return svg
    .replace(/<script[\s\S]*?<\/script>/gi, "")
    .replace(/\son\w+="[^"]*"/gi, "")
    .replace(/\son\w+='[^']*'/gi, "")
    .replace(/javascript:/gi, "");
}

export async function renderMermaid(source) {
  const id = `diagram-${++sequence}`;
  const browser = await launch();
  const page = await browser.newPage();
  try {
    await page.setContent("<!doctype html><html><head><meta charset=\"utf-8\"></head><body></body></html>");
    await page.addScriptTag({ path: require.resolve("mermaid/dist/mermaid.min.js") });
    const svg = await page.evaluate(
      async ({ code, diagramId, config }) => {
        const api = globalThis.mermaid;
        if (!api) throw new Error("mermaid did not load");
        api.initialize(config);
        const rendered = await api.render(diagramId, code);
        return rendered.svg;
      },
      { code: source, diagramId: id, config: theme },
    );
    if (!svg.includes("<svg")) throw new Error("mermaid returned no SVG");
    return sanitize(svg);
  } finally {
    await page.close();
  }
}

export async function closeMermaid() {
  if (!browserPromise) return;
  const pending = browserPromise;
  browserPromise = undefined;
  const browser = await pending;
  await browser.close();
}
