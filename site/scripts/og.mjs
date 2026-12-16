import { mkdir, readFile, copyFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";
import satori from "satori";
import { Resvg } from "@resvg/resvg-js";

const siteRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const repoRoot = path.resolve(siteRoot, "..");
const fontDir = path.join(repoRoot, "src/assets/fonts");

const sans400 = await readFile(path.join(fontDir, "geist-sans-400.woff2"));
const sans500 = await readFile(path.join(fontDir, "geist-sans-500.woff2"));

function box(style, children) {
  return { type: "div", props: { style: { display: "flex", ...style }, children } };
}

function rect(x, y, w, h, r) {
  return box(
    {
      position: "absolute",
      left: x,
      top: y,
      width: w,
      height: h,
      borderRadius: r,
      background: "#f3f3f3",
    },
    [],
  );
}

// Geometry from src/assets/logos/option-3-mark.svg, scaled to 128px.
const s = 128 / 32;
const mark = box(
  { position: "relative", width: 128, height: 128 },
  [
    rect(2 * s, 12 * s, 8.5 * s, 8 * s, 2 * s),
    rect(14.5 * s, 3.25 * s, 15.5 * s, 5.2 * s, 1.6 * s),
    rect(14.5 * s, 13.4 * s, 15.5 * s, 5.2 * s, 1.6 * s),
    rect(14.5 * s, 23.55 * s, 15.5 * s, 5.2 * s, 1.6 * s),
  ],
);

const tree = box(
  {
    width: 1200,
    height: 630,
    background: "#090909",
    color: "#f3f3f3",
    fontFamily: "Geist",
    position: "relative",
  },
  [
    box({ position: "absolute", left: 84, top: 196, width: 128, height: 128 }, [mark]),
    box(
      {
        position: "absolute",
        left: 248,
        top: 206,
        fontSize: 68,
        fontWeight: 500,
        letterSpacing: "-2px",
      },
      "Stream Bot",
    ),
    box(
      {
        position: "absolute",
        left: 248,
        top: 292,
        fontSize: 30,
        fontWeight: 400,
        color: "#b7b7b7",
      },
      "Free self-hosted multistreaming software",
    ),
    box(
      {
        position: "absolute",
        left: 84,
        top: 508,
        width: 1032,
        height: 1,
        background: "#2c2c2c",
      },
      [],
    ),
    box(
      {
        position: "absolute",
        left: 84,
        top: 532,
        fontSize: 22,
        fontWeight: 400,
        color: "#b7b7b7",
      },
      "streambot     ·     one stream in, many out     ·     MIT OR Apache-2.0",
    ),
  ],
);

const svg = await satori(tree, {
  width: 1200,
  height: 630,
  fonts: [
    { name: "Geist", data: sans400, weight: 400, style: "normal" },
    { name: "Geist", data: sans500, weight: 500, style: "normal" },
  ],
});

const png = new Resvg(svg, { fitTo: { mode: "width", value: 1200 } }).render().asPng();
const publicDir = path.join(siteRoot, "public");
await mkdir(path.join(publicDir, "fonts"), { recursive: true });
await copyFile(path.join(fontDir, "OFL.txt"), path.join(publicDir, "fonts/OFL.txt"));
const { writeFile } = await import("node:fs/promises");
await writeFile(path.join(publicDir, "og.png"), png);
