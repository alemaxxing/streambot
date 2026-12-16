// Headless check for the first screen.
// OUT is the screenshot directory. BIN overrides the streambot binary.
import { spawn } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import puppeteer from "puppeteer-core";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const outDir = process.env.OUT || path.join(root, "target", "first-screen-proof");
const artDir = process.env.ART || "/opt/cursor/artifacts";
const bin = process.env.BIN || path.join(root, "target", "release", "streambot");
const chrome = process.env.CHROME_PATH || "/usr/local/bin/google-chrome";
fs.mkdirSync(outDir, { recursive: true });
fs.mkdirSync(artDir, { recursive: true });

const YOUTUBE_KEY = "https://support.google.com/youtube/answer/2907883";
const EMPTY = "Add where you want to stream. YouTube is filled in; paste your stream key.";

function freePort() {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const port = server.address().port;
      server.close(() => resolve(port));
    });
  });
}

function portListening(port) {
  const needle = ":" + port.toString(16).toUpperCase().padStart(4, "0");
  for (const name of ["/proc/net/tcp", "/proc/net/tcp6"]) {
    let text = "";
    try { text = fs.readFileSync(name, "utf8"); } catch (err) { continue; }
    for (const line of text.split("\n").slice(1)) {
      const parts = line.trim().split(/\s+/);
      if (parts.length > 3 && parts[1].toUpperCase().endsWith(needle) && parts[3] === "0A") return true;
    }
  }
  return false;
}

function waitListen(port, timeoutMs) {
  const start = Date.now();
  return new Promise((resolve, reject) => {
    const tick = () => {
      if (portListening(port)) resolve();
      else if (Date.now() - start > timeoutMs) reject(new Error("port " + port + " did not listen"));
      else setTimeout(tick, 40);
    };
    tick();
  });
}

function waitPort(port, timeoutMs) {
  const start = Date.now();
  return new Promise((resolve, reject) => {
    const tick = () => {
      const sock = net.connect({ port, host: "127.0.0.1" });
      sock.once("connect", () => { sock.end(); resolve(); });
      sock.once("error", () => {
        sock.destroy();
        if (Date.now() - start > timeoutMs) reject(new Error("port " + port + " did not open"));
        else setTimeout(tick, 40);
      });
    };
    tick();
  });
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function status(base) {
  const res = await fetch(base + "/api/status");
  if (!res.ok) throw new Error("status " + res.status);
  return res.json();
}

function startBot(ingest, http, data, extraEnv) {
  const child = spawn(bin, [
    "--listen", "127.0.0.1:" + ingest,
    "--http", "127.0.0.1:" + http,
    "--data-dir", data,
  ], { stdio: ["ignore", "pipe", "pipe"], env: { ...process.env, ...extraEnv } });
  let log = "";
  child.stdout.on("data", (chunk) => { log += chunk.toString(); });
  child.stderr.on("data", (chunk) => { log += chunk.toString(); });
  child.output = () => log;
  return child;
}

function kill(child) {
  if (!child || child.killed || child.exitCode !== null) return;
  try { child.kill("SIGTERM"); } catch (err) {}
}

async function shot(page, name) {
  const file = path.join(outDir, name + ".png");
  await page.screenshot({ path: file });
  fs.copyFileSync(file, path.join(artDir, name + ".png"));
  return file;
}

async function ready(page) {
  await page.waitForFunction((empty) => {
    const sentence = document.getElementById("dest-empty");
    const server = document.getElementById("server");
    const preset = document.getElementById("preset");
    return sentence && !sentence.hidden && sentence.textContent === empty
      && preset && preset.value === "youtube"
      && server && !server.hidden && server.textContent.indexOf("a.rtmps.youtube.com") >= 0;
  }, { timeout: 8000 }, EMPTY);
}

async function fold(page, height) {
  return page.evaluate((vh) => {
    const go = document.getElementById("live-start").getBoundingClientRect();
    const sentence = document.getElementById("dest-empty").getBoundingClientRect();
    return {
      goBottom: go.bottom,
      sentenceBottom: sentence.bottom,
      goAbove: go.bottom < vh && go.top >= 0,
      sentenceAbove: sentence.bottom < vh && sentence.top >= 0,
    };
  }, height);
}

if (!fs.existsSync(bin)) throw new Error("missing binary " + bin);

const report = {};
const ingest = await freePort();
const http = await freePort();
const sinkPort = await freePort();
const data = fs.mkdtempSync(path.join(os.tmpdir(), "sb-first-screen-"));
const base = "http://127.0.0.1:" + http;
const sinkKey = "first-screen-sink-key-19aa44c0";
const sinkFile = path.join(outDir, "sink.flv");

let bot = startBot(ingest, http, data);
let sink = null;
let browser = null;
let locked = null;

try {
  await waitPort(http, 8000);
  const snap = await status(base);
  if (!snap.listen || snap.listen.key_required || snap.listen.key !== "live") {
    throw new Error("listen " + JSON.stringify(snap.listen));
  }
  if (!snap.listen.url.startsWith("rtmp://127.0.0.1:" + ingest + "/live")) {
    throw new Error("listen url " + snap.listen.url);
  }

  browser = await puppeteer.launch({
    executablePath: chrome,
    headless: true,
    args: [
      "--no-sandbox",
      "--disable-dev-shm-usage",
      "--use-fake-device-for-media-stream",
      "--use-fake-ui-for-media-stream",
      "--disable-features=WebRtcHideLocalIpsWithMdns",
      "--autoplay-policy=no-user-gesture-required",
    ],
  });
  const context = browser.defaultBrowserContext();
  await context.overridePermissions(base, ["clipboard-read", "clipboard-write"]);
  const page = await browser.newPage();
  page.on("pageerror", (err) => console.error("pageerror", err.message));

  await page.setViewport({ width: 1440, height: 900, deviceScaleFactor: 1 });
  await page.goto(base + "/", { waitUntil: "domcontentloaded" });
  await ready(page);
  const desk = await fold(page, 900);
  report.desktop = desk;
  if (!desk.goAbove) throw new Error("Go live below the fold at 1440x900 " + JSON.stringify(desk));
  if (!desk.sentenceAbove) throw new Error("empty sentence below the fold at 1440x900 " + JSON.stringify(desk));
  const link = await page.$eval("#key-link", (el) => ({ href: el.href, hidden: el.hidden }));
  if (link.hidden || link.href !== YOUTUBE_KEY) throw new Error("youtube key link " + JSON.stringify(link));
  const serverCase = await page.$eval("#server", (el) => getComputedStyle(el).textTransform);
  if (serverCase !== "none") throw new Error("#server text-transform " + serverCase);
  const focused = await page.evaluate(() => document.activeElement && document.activeElement.id);
  report.focused = focused;
  if (focused !== "key") throw new Error("add form focus " + focused);
  await shot(page, "after-1440x900");

  await page.setViewport({ width: 390, height: 844, deviceScaleFactor: 1 });
  await sleep(100);
  const phone = await fold(page, 844);
  report.phone = phone;
  if (!phone.goAbove) throw new Error("Go live below the fold at 390x844 " + JSON.stringify(phone));
  if (!phone.sentenceAbove) throw new Error("empty sentence below the fold at 390x844 " + JSON.stringify(phone));
  await shot(page, "after-390x844");

  await page.setViewport({ width: 1440, height: 900, deviceScaleFactor: 1 });
  await page.click("#allow-media");
  await page.waitForFunction(() => {
    const menus = document.getElementById("device-menus");
    const start = document.getElementById("live-start");
    const cams = document.getElementById("cam-device").options.length;
    const mics = document.getElementById("mic-device").options.length;
    return menus && !menus.hidden && cams > 1 && mics > 1 && !start.disabled;
  }, { timeout: 15000 });
  const micText = await page.$eval("#device-menus", (el) => el.textContent);
  const micWords = micText.match(/\bMic\b/g) || [];
  if (!micText.includes("Microphone") || micWords.length !== 1) {
    throw new Error("Mic labels " + JSON.stringify(micText));
  }
  await shot(page, "after-allowed-1440");

  await page.click("#obs-btn");
  await page.waitForSelector("#obs-panel:not([hidden])");
  const obs = await page.evaluate(() => ({
    server: document.getElementById("obs-server").textContent,
    key: document.getElementById("obs-key").textContent,
    note: document.getElementById("obs-key-note").hidden,
    profile: document.querySelector(".sb-obs-note:not([hidden])").textContent,
  }));
  if (obs.server !== snap.listen.url) throw new Error("obs server " + obs.server);
  if (obs.key !== "live") throw new Error("obs key " + obs.key);
  if (!obs.note) throw new Error("required note showed without a key");
  if (!obs.profile.includes("H.264") || !obs.profile.includes("CBR") || !obs.profile.includes("2s")) {
    throw new Error("profile " + obs.profile);
  }
  await page.click("#obs-copy-server");
  await page.waitForFunction(() => window.__copied && document.getElementById("obs-copy-server").textContent === "Copied");
  const copiedServer = await page.evaluate(() => window.__copied);
  if (copiedServer !== snap.listen.url) throw new Error("copied server " + copiedServer);
  await page.click("#obs-copy-key");
  await page.waitForFunction(() => window.__copied === "live");
  await shot(page, "after-obs-1440");

  sink = spawn("ffmpeg", [
    "-nostdin", "-hide_banner", "-loglevel", "error",
    "-listen", "1", "-i", "rtmp://127.0.0.1:" + sinkPort + "/live/" + sinkKey,
    "-c", "copy", "-y", sinkFile,
  ], { stdio: "ignore" });
  await waitListen(sinkPort, 5000);

  const timed = await browser.newPage();
  timed.on("pageerror", (err) => console.error("pageerror", err.message));
  await timed.setViewport({ width: 1440, height: 900, deviceScaleFactor: 1 });
  await timed.goto(base + "/", { waitUntil: "domcontentloaded" });
  await ready(timed);
  const clicks = [];
  const clock = Date.now();
  async function click(sel) {
    clicks.push(sel);
    await timed.click(sel);
  }
  await click("#preset");
  clicks.push("custom");
  await timed.select("#preset", "custom");
  const customLinkHidden = await timed.$eval("#key-link", (el) => el.hidden);
  if (!customLinkHidden) throw new Error("custom showed a stream-key link");
  await click("#name");
  await timed.keyboard.down("Control");
  await timed.keyboard.press("a");
  await timed.keyboard.up("Control");
  await timed.keyboard.type("Local");
  await click("#url");
  await timed.keyboard.type("rtmp://127.0.0.1:" + sinkPort + "/live");
  await click("#key");
  await timed.keyboard.type(sinkKey);
  await click("#add button[type=submit]");
  await timed.waitForFunction(() => document.querySelectorAll("#rows .sb-dest").length === 1, { timeout: 8000 });
  await click("#allow-media");
  await timed.waitForFunction(() => {
    const start = document.getElementById("live-start");
    const cams = document.getElementById("cam-device").options.length;
    return !start.disabled && cams > 1 && !document.getElementById("device-menus").hidden;
  }, { timeout: 15000 });
  await click("#live-start");
  const liveStart = Date.now();
  let live = null;
  while (Date.now() - liveStart < 20000) {
    live = await status(base);
    const row = (live.destinations || [])[0];
    if (row && row.state === "live" && row.bitrate > 0) break;
    await sleep(100);
  }
  const row = live && live.destinations && live.destinations[0];
  if (!row || row.state !== "live") {
    throw new Error("sink did not go live " + JSON.stringify(row) + "\n" + bot.output());
  }
  report.clicks = clicks;
  report.clickCount = clicks.length;
  report.msToLive = Date.now() - clock;
  await shot(timed, "after-live-1440");

  const ingestKey = "first-screen-ingest-key-7c31aa04";
  const lockedHttp = await freePort();
  const lockedIngest = await freePort();
  const lockedData = fs.mkdtempSync(path.join(os.tmpdir(), "sb-first-screen-key-"));
  locked = startBot(lockedIngest, lockedHttp, lockedData, { STREAMBOT_INGEST_KEY: ingestKey });
  await waitPort(lockedHttp, 8000);
  const lockedBase = "http://127.0.0.1:" + lockedHttp;
  const hidden = await status(lockedBase);
  if (!hidden.listen || !hidden.listen.key_required || "key" in hidden.listen) {
    throw new Error("locked listen leaked " + JSON.stringify(hidden.listen));
  }
  const raw = JSON.stringify(hidden);
  if (raw.includes(ingestKey)) throw new Error("status contained the ingest key");
  const lockedPage = await browser.newPage();
  await lockedPage.goto(lockedBase + "/", { waitUntil: "domcontentloaded" });
  await lockedPage.click("#obs-btn");
  await lockedPage.waitForFunction(() => {
    const note = document.getElementById("obs-key-note");
    const key = document.getElementById("obs-key");
    return note && !note.hidden && key && key.textContent.indexOf("•") === 0;
  });
  await lockedPage.click("#obs-show-key");
  await lockedPage.waitForFunction((key) => document.getElementById("obs-key").textContent === key, { timeout: 5000 }, ingestKey);
  await lockedPage.click("#obs-copy-key");
  await lockedPage.waitForFunction((key) => window.__copied === key, { timeout: 5000 }, ingestKey);
  await shot(lockedPage, "after-obs-key-required");

  console.log(JSON.stringify(report, null, 2));
} catch (err) {
  console.error(err && err.stack ? err.stack : err);
  if (bot) console.error(bot.output());
  if (locked) console.error(locked.output());
  process.exitCode = 1;
} finally {
  if (browser) await browser.close().catch(() => {});
  kill(sink);
  kill(locked);
  kill(bot);
  await sleep(200);
}
