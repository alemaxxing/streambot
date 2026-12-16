// Headless check for the one header live signal.
// ffmpeg publishes into ingest. One of three local sinks is up.
// OUT is the screenshot directory. BIN overrides the streambot binary.
import { spawn } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import puppeteer from "puppeteer-core";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const outDir = process.env.OUT || path.join(root, "target", "live-status-proof");
const artDir = process.env.ART || "/opt/cursor/artifacts";
const bin = process.env.BIN || path.join(root, "target", "release", "streambot");
const chrome = process.env.CHROME_PATH || "/usr/local/bin/google-chrome";
fs.mkdirSync(outDir, { recursive: true });
fs.mkdirSync(artDir, { recursive: true });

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
      else setTimeout(tick, 80);
    };
    tick();
  });
}

function waitPort(port, timeoutMs) {
  const start = Date.now();
  return new Promise((resolve, reject) => {
    const tick = () => {
      const sock = net.connect({ port, host: "127.0.0.1" });
      sock.once("connect", () => {
        sock.end();
        resolve();
      });
      sock.once("error", () => {
        sock.destroy();
        if (Date.now() - start > timeoutMs) reject(new Error("port " + port + " did not open"));
        else setTimeout(tick, 80);
      });
    };
    tick();
  });
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function postJson(base, route, body) {
  const res = await fetch(base + route, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
  const text = await res.text();
  if (!res.ok) throw new Error(route + " " + res.status + " " + text);
  return text ? JSON.parse(text) : null;
}

async function status(base) {
  const res = await fetch(base + "/api/status");
  if (!res.ok) throw new Error("status " + res.status);
  return res.json();
}

function startBot(ingest, http, data) {
  const child = spawn(bin, [
    "--listen", "127.0.0.1:" + ingest,
    "--http", "127.0.0.1:" + http,
    "--data-dir", data,
  ], { stdio: ["ignore", "pipe", "pipe"] });
  let log = "";
  child.stdout.on("data", (chunk) => { log += chunk.toString(); });
  child.stderr.on("data", (chunk) => { log += chunk.toString(); });
  child.output = () => log;
  return child;
}

function kill(child, signal) {
  if (!child || child.killed || child.exitCode !== null) return;
  try { child.kill(signal || "SIGTERM"); } catch (err) {}
}

async function shot(page, name) {
  const file = path.join(outDir, name + ".png");
  await page.screenshot({ path: file, fullPage: true });
  fs.copyFileSync(file, path.join(artDir, name + ".png"));
  return file;
}

async function badge(page) {
  return page.$eval("#live-badge", (el) => ({
    text: el.textContent,
    className: el.className,
  }));
}

async function waitBadge(page, text, timeout) {
  const start = Date.now();
  let last = "";
  while (Date.now() - start < timeout) {
    last = (await badge(page)).text;
    if (last === text) return Date.now() - start;
    await sleep(200);
  }
  throw new Error("badge stayed " + JSON.stringify(last) + ", wanted " + JSON.stringify(text));
}

const report = {};
const ingest = await freePort();
const http = await freePort();
const sinkPort = await freePort();
const deadA = await freePort();
const deadB = await freePort();
const data = fs.mkdtempSync(path.join(os.tmpdir(), "sb-live-status-"));
const base = "http://127.0.0.1:" + http;
const key = "live-status-proof-key-7c31aa04e19b00ee";
const sinkFile = path.join(outDir, "sink.flv");

if (!fs.existsSync(bin)) throw new Error("missing binary " + bin);

let bot = startBot(ingest, http, data);
let ffmpeg = null;
let sink = null;
let browser = null;

try {
  await waitPort(http, 8000);
  await postJson(base, "/api/destinations", {
    name: "Up",
    url: "rtmp://127.0.0.1:" + sinkPort + "/live",
    key: key,
  });
  await postJson(base, "/api/destinations", {
    name: "Down A",
    url: "rtmp://127.0.0.1:" + deadA + "/live",
    key: key,
  });
  await postJson(base, "/api/destinations", {
    name: "Down B",
    url: "rtmp://127.0.0.1:" + deadB + "/live",
    key: key,
  });

  sink = spawn("ffmpeg", [
    "-nostdin", "-hide_banner", "-loglevel", "error",
    "-listen", "1", "-i", "rtmp://127.0.0.1:" + sinkPort + "/live/" + key,
    "-c", "copy", "-y", sinkFile,
  ], { stdio: "ignore" });
  await waitListen(sinkPort, 5000);

  ffmpeg = spawn("ffmpeg", [
    "-nostdin", "-hide_banner", "-loglevel", "error", "-re",
    "-f", "lavfi", "-i", "testsrc=size=640x360:rate=30",
    "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100",
    "-t", "90",
    "-map", "0:v:0", "-map", "1:a:0",
    "-c:v", "libx264", "-pix_fmt", "yuv420p", "-preset", "ultrafast",
    "-tune", "zerolatency", "-g", "180", "-keyint_min", "180",
    "-c:a", "aac", "-ar", "44100", "-ac", "2", "-b:a", "128k",
    "-f", "flv", "rtmp://127.0.0.1:" + ingest + "/live/cam",
  ], { stdio: "ignore" });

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
  const page = await browser.newPage();
  await page.setViewport({ width: 1280, height: 900, deviceScaleFactor: 1 });
  page.on("pageerror", (err) => console.error("pageerror", err.message));
  await page.goto(base + "/", { waitUntil: "domcontentloaded" });

  const partialMs = await waitBadge(page, "Live on 1 of 3", 25000);
  await page.waitForFunction(() => {
    const row = document.querySelector(".sb-bitrate.is-live");
    const rates = document.getElementById("rates").textContent || "";
    if (!row || row.textContent === "0.0 Mbps") return false;
    return rates.indexOf("Out " + row.textContent) === 0 && rates.includes("In ");
  }, { timeout: 8000 });
  const partial = await badge(page);
  if (!partial.className.includes("sb-pill-live")) {
    throw new Error("partial live pill " + partial.className);
  }
  const rates = await page.$eval("#rates", (el) => el.textContent);
  if (!rates.includes("Out ") || !rates.includes("In ")) {
    throw new Error("rates " + JSON.stringify(rates));
  }
  const relayGone = await page.$("#relay-state");
  if (relayGone) throw new Error("relay state phrase is still on the page");
  const pauseLabel = await page.$eval("#relay-btn", (el) => el.textContent);
  if (pauseLabel !== "Pause sending") throw new Error("pause label " + pauseLabel);
  report.partialMs = partialMs;
  report.rates = rates;
  await shot(page, "live-on-1-of-3");

  const warnStart = Date.now();
  let warn = "";
  while (Date.now() - warnStart < 15000) {
    warn = await page.$eval("#ingest", (el) => el.textContent || "");
    if (warn.includes("Set OBS to H.264, keyframe every 2s, no B-frames.")) break;
    await sleep(250);
  }
  if (!warn.includes("keyframe interval is over 4s")) {
    const snap = await status(base);
    throw new Error("warning missing: " + JSON.stringify(warn) + " status " + JSON.stringify(snap.ingest));
  }
  report.warning = warn;
  await shot(page, "warning-next-step");

  kill(sink, "SIGKILL");
  const reconnectMs = await waitBadge(page, "Reconnecting", 20000);
  const reconnect = await badge(page);
  if (!reconnect.className.includes("sb-pill-error")) {
    throw new Error("reconnecting pill " + reconnect.className);
  }
  const before = await page.$$eval(".sb-dest-error", (els) => els.map((el) => el.textContent));
  if (before.length !== 3 || before.some((text) => !text)) {
    throw new Error("errors before pause " + JSON.stringify(before));
  }
  report.reconnectingMs = reconnectMs;
  report.errorsBeforePause = before;
  await shot(page, "reconnecting");

  await page.click("#relay-btn");
  const pausedMs = await waitBadge(page, "Paused", 10000);
  const paused = await badge(page);
  if (!paused.className.includes("sb-pill-stopped")) {
    throw new Error("paused pill " + paused.className);
  }
  const resumeLabel = await page.$eval("#relay-btn", (el) => el.textContent);
  if (resumeLabel !== "Resume sending") throw new Error("resume label " + resumeLabel);
  const after = await page.$$eval(".sb-dest-error", (els) => els.map((el) => el.textContent));
  if (JSON.stringify(after) !== JSON.stringify(before)) {
    throw new Error("pause changed errors " + JSON.stringify({ before, after }));
  }
  report.pausedMs = pausedMs;
  report.errorsAfterPause = after;
  await shot(page, "paused");

  kill(ffmpeg, "SIGKILL");
  const killAt = Date.now();
  kill(bot, "SIGKILL");
  const disconnectMs = await waitBadge(page, "Disconnected from Stream Bot. Retrying…", 5000);
  const disconnected = await badge(page);
  if (!disconnected.className.includes("sb-pill-error")) {
    throw new Error("disconnected pill " + disconnected.className);
  }
  if (disconnected.text === "Live" || disconnected.text.startsWith("Live")) {
    throw new Error("badge stayed live: " + disconnected.text);
  }
  const note = await page.$eval("#note", (el) => el.textContent);
  if (note.includes("Failed to fetch")) throw new Error("note showed Failed to fetch");
  report.disconnectMs = Date.now() - killAt;
  report.disconnectWait = disconnectMs;
  await shot(page, "disconnected");

  bot = startBot(ingest, http, data);
  await waitPort(http, 8000);
  const recoverMs = await waitBadge(page, "Not sending yet", 15000);
  const recovered = await badge(page);
  if (!recovered.className.includes("sb-pill-waiting")) {
    throw new Error("recovered pill " + recovered.className);
  }
  const recoveredNote = await page.$eval("#note", (el) => el.textContent);
  if (recoveredNote.includes("Failed to fetch")) throw new Error("note after recover");
  report.recoverMs = recoverMs;
  await shot(page, "recovered");

  await page.click("#cam-btn");
  await page.waitForFunction(() => !document.getElementById("live-start").disabled, { timeout: 15000 });
  await page.click("#live-start");
  await page.waitForFunction(() => window.__streambotLive === "up", { timeout: 20000 });
  const publishing = Date.now();
  let source = null;
  while (Date.now() - publishing < 15000) {
    const snap = await status(base);
    source = snap.ingest;
    if (source && source.publishing && source.source === "browser") break;
    await sleep(200);
  }
  if (!source || source.source !== "browser" || !source.publishing) {
    throw new Error("browser source did not start " + JSON.stringify(source));
  }

  const other = await browser.newPage();
  await other.setViewport({ width: 1280, height: 900, deviceScaleFactor: 1 });
  await other.goto(base + "/", { waitUntil: "domcontentloaded" });
  await other.waitForFunction(() => !document.getElementById("live-stop").disabled, { timeout: 10000 });
  await shot(other, "stop-from-second-tab");
  await other.click("#live-stop");

  const stopStart = Date.now();
  let ended = null;
  while (Date.now() - stopStart < 10000) {
    ended = await status(base);
    if (ended.ingest && !ended.ingest.publishing) break;
    await sleep(200);
  }
  if (!ended || ended.ingest.publishing) {
    throw new Error("second tab did not stop the capture " + JSON.stringify(ended && ended.ingest));
  }
  await page.waitForFunction(() => window.__streambotLive === "down", { timeout: 10000, polling: 100 });
  report.stopped = ended.ingest;
  await shot(page, "stopped-on-first-tab");

  fs.writeFileSync(path.join(outDir, "report.json"), JSON.stringify(report, null, 2));
  fs.copyFileSync(path.join(outDir, "report.json"), path.join(artDir, "live-status-report.json"));
  console.log("live status proof ok");
  console.log(JSON.stringify(report, null, 2));
} catch (err) {
  fs.writeFileSync(path.join(outDir, "bot.log"), bot && bot.output ? bot.output() : "");
  console.error(err && err.stack ? err.stack : err);
  process.exitCode = 1;
} finally {
  kill(ffmpeg, "SIGKILL");
  kill(sink, "SIGKILL");
  kill(bot, "SIGKILL");
  if (browser) await browser.close().catch(() => {});
}
