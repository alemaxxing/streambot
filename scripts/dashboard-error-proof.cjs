// Headless check for destination errors on the dashboard.
// Usage: node scripts/dashboard-error-proof.cjs
// Playwright comes from target/browser-proof-npm, the same install as browser-proof.sh.
// BIN and OUT override the binary and the screenshot directory.
const { spawn } = require("child_process");
const net = require("net");
const fs = require("fs");
const path = require("path");

const root = path.resolve(__dirname, "..");
const play = process.env.PLAYWRIGHT_DIR || path.join(root, "target", "browser-proof-npm");
module.paths.unshift(path.join(play, "node_modules"));
const { chromium } = require("playwright");
const outDir = process.env.OUT || path.join(root, "target", "dashboard-error-proof");
fs.mkdirSync(outDir, { recursive: true });

function freePort() {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const port = server.address().port;
      server.close(() => resolve(port));
    });
  });
}

function waitLine(proc, prefix) {
  return new Promise((resolve, reject) => {
    let buf = "";
    const onData = (chunk) => {
      buf += chunk.toString();
      const lines = buf.split("\n");
      buf = lines.pop();
      for (const line of lines) {
        if (line.startsWith(prefix)) {
          proc.stdout.off("data", onData);
          resolve(line);
        }
      }
    };
    proc.stdout.on("data", onData);
    proc.on("exit", (code) => reject(new Error("streambot exited " + code)));
  });
}

function hangServer(port) {
  const sockets = [];
  const server = net.createServer((sock) => {
    sockets.push(sock);
    sock.on("error", () => {});
  });
  return new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(port, "127.0.0.1", () => {
      resolve({
        server,
        close() {
          sockets.forEach((sock) => sock.destroy());
          server.close();
        },
      });
    });
  });
}

(async () => {
  const bin = process.env.BIN || path.join(root, "target", "debug", "streambot");
  if (!fs.existsSync(bin)) {
    throw new Error("missing binary " + bin);
  }
  const ingest = await freePort();
  const http = await freePort();
  const closed = await freePort();
  const data = fs.mkdtempSync(path.join(require("os").tmpdir(), "sb-error-proof-"));
  const bot = spawn(
    bin,
    ["--listen", `127.0.0.1:${ingest}`, "--http", `127.0.0.1:${http}`, "--data-dir", data],
    { stdio: ["ignore", "pipe", "pipe"] }
  );
  let errLog = "";
  bot.stderr.on("data", (chunk) => {
    errLog += chunk.toString();
  });
  const dash = await waitLine(bot, "dashboard ");
  const base = dash.split(" ")[1];
  const ffmpeg = spawn(
    "ffmpeg",
    [
      "-nostdin", "-hide_banner", "-loglevel", "error", "-re",
      "-f", "lavfi", "-i", "testsrc=size=640x360:rate=30",
      "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100",
      "-t", "45",
      "-map", "0:v:0", "-map", "1:a:0",
      "-c:v", "libx264", "-pix_fmt", "yuv420p", "-preset", "ultrafast",
      "-tune", "zerolatency", "-g", "30",
      "-c:a", "aac", "-ar", "44100", "-ac", "2", "-b:a", "128k",
      "-f", "flv", `rtmp://127.0.0.1:${ingest}/live/cam`,
    ],
    { stdio: "ignore" }
  );

  const browser = await chromium.launch({ channel: "chrome", headless: true });
  const page = await browser.newPage({ viewport: { width: 1440, height: 900 } });
  const report = { base, closed };
  let hang = null;
  try {
    await page.goto(base, { waitUntil: "domcontentloaded" });
    await page.waitForFunction(() => {
      const sel = document.querySelector("#preset");
      return sel && Array.from(sel.options).some((opt) => opt.value === "custom");
    });
    await page.waitForFunction(async () => {
      const res = await fetch("/api/status");
      const snap = await res.json();
      return !!(snap.ingest && snap.ingest.publishing);
    });

    const note = page.locator("#note");
    await page.selectOption("#preset", "custom");
    await page.fill("#name", "Bad URL");
    await page.fill("#url", "https://example.com/live");
    await page.fill("#key", "proof-key-not-a-secret");
    await page.click("#add button[type=submit]");
    await page.waitForFunction(
      () => document.querySelector("#note").textContent.length > 0
    );
    await page.waitForTimeout(1000);
    const noteText = (await note.innerText()).trim();
    const role = await note.getAttribute("role");
    if (noteText !== "Server must start with rtmp:// or rtmps://.") {
      throw new Error("note after 1s: " + JSON.stringify(noteText));
    }
    if (role !== "alert") {
      throw new Error("note role: " + role);
    }
    report.noteAfter1s = noteText;
    await page.screenshot({ path: path.join(outDir, "after-note.png") });

    await page.fill("#name", "Keyed");
    await page.fill("#url", "rtmp://127.0.0.1/live/proof-key-not-a-secret");
    await page.fill("#key", "proof-key-not-a-secret");
    await page.click("#add button[type=submit]");
    await page.waitForFunction(
      () => document.querySelector("#note").textContent.indexOf("Stream key") >= 0
    );
    await page.waitForTimeout(1000);
    const keyed = (await note.innerText()).trim();
    if (keyed !== "Put the server in Server and the key in Stream key.") {
      throw new Error("keyed note: " + JSON.stringify(keyed));
    }
    if (keyed.includes("proof-key-not-a-secret")) {
      throw new Error("note contains the stream key");
    }
    report.keyedNote = keyed;

    await page.fill("#name", "Refused");
    await page.fill("#url", `rtmp://127.0.0.1:${closed}/live`);
    await page.fill("#key", "proof-key-not-a-secret");
    await page.click("#add button[type=submit]");
    await page.waitForFunction(() => document.querySelector("#note").textContent === "");
    const refusedSentence = "Can't reach the server. Check the URL and port.";
    await page.waitForFunction((sentence) => {
      const cell = document.querySelector("#rows td.error");
      return cell && cell.textContent === sentence;
    }, refusedSentence, { timeout: 15000 });

    const refused = await page.evaluate((sentence) => {
      const error = document.querySelector("#rows td.error");
      const rate = document.querySelector("#rows td.bitrate");
      const state = document.querySelector("#rows td.state");
      const probe = document.createElement("span");
      probe.style.color = "var(--danger)";
      document.body.append(probe);
      const danger = getComputedStyle(probe).color;
      probe.remove();
      const faintProbe = document.createElement("span");
      faintProbe.style.color = "var(--text-faint)";
      document.body.append(faintProbe);
      const faint = getComputedStyle(faintProbe).color;
      faintProbe.remove();
      return {
        error: error.textContent,
        errorColor: getComputedStyle(error).color,
        danger,
        colorsMatch: getComputedStyle(error).color === danger,
        bitrate: rate.textContent,
        bitrateColor: getComputedStyle(rate).color,
        faint,
        bitrateFaint: getComputedStyle(rate).color === faint,
        state: state.innerText,
        containsKey: (error.textContent || "").includes("proof-key-not-a-secret"),
        sentence,
      };
    }, refusedSentence);
    if (!refused.colorsMatch) {
      throw new Error("error color " + refused.errorColor + " != danger " + refused.danger);
    }
    if (refused.state !== "Reconnecting") {
      throw new Error("state text: " + refused.state);
    }
    if (refused.bitrate !== "\u2014") {
      throw new Error("non-live bitrate: " + JSON.stringify(refused.bitrate));
    }
    if (!refused.bitrateFaint) {
      throw new Error("bitrate color " + refused.bitrateColor + " != faint " + refused.faint);
    }
    if (refused.containsKey) {
      throw new Error("error cell contains the stream key");
    }
    const wire = await page.evaluate(async () => {
      const res = await fetch("/api/status");
      return res.json();
    });
    const row = wire.destinations.find((dest) => dest.name === "Refused");
    if (!row || row.state !== "backoff") {
      throw new Error("wire state: " + JSON.stringify(row && row.state));
    }
    if (row.last_error !== refusedSentence) {
      throw new Error("wire error: " + JSON.stringify(row.last_error));
    }
    report.refused = refused;
    report.wireState = row.state;
    await page.screenshot({ path: path.join(outDir, "after-refused.png") });

    hang = await hangServer(closed);
    await page.waitForFunction((sentence) => {
      const state = document.querySelector("#rows td.state");
      const error = document.querySelector("#rows td.error");
      return state && state.innerText === "Connecting" && error && error.textContent === sentence;
    }, refusedSentence, { timeout: 8000 });
    const connecting = await page.evaluate((sentence) => {
      const error = document.querySelector("#rows td.error");
      const probe = document.createElement("span");
      probe.style.color = "var(--danger)";
      document.body.append(probe);
      const danger = getComputedStyle(probe).color;
      probe.remove();
      return {
        error: error.textContent,
        state: document.querySelector("#rows td.state").innerText,
        colorsMatch: getComputedStyle(error).color === danger,
        sentence,
      };
    }, refusedSentence);
    if (!connecting.colorsMatch || connecting.error !== refusedSentence) {
      throw new Error("connecting paint lost the error: " + JSON.stringify(connecting));
    }
    report.connecting = connecting;
    await page.screenshot({ path: path.join(outDir, "after-connecting.png") });

    await page.locator("#rows .toggle").click();
    await page.waitForFunction(() => {
      const state = document.querySelector("#rows td.state");
      return state && state.innerText === "Off";
    });
    const disabled = await page.evaluate(() => ({
      state: document.querySelector("#rows td.state").innerText,
      bitrate: document.querySelector("#rows td.bitrate").textContent,
      error: document.querySelector("#rows td.error").textContent,
    }));
    if (disabled.bitrate !== "\u2014") {
      throw new Error("disabled bitrate: " + JSON.stringify(disabled.bitrate));
    }
    if (!disabled.error) {
      throw new Error("disabled row cleared the error");
    }
    report.disabled = disabled;
    await page.screenshot({ path: path.join(outDir, "after-disabled.png") });
    fs.writeFileSync(path.join(outDir, "after-report.json"), JSON.stringify(report, null, 2));
    console.log("dashboard error proof ok");
    console.log(JSON.stringify(report, null, 2));
  } finally {
    fs.writeFileSync(path.join(outDir, "bot.err"), errLog);
    if (hang) hang.close();
    await browser.close().catch(() => {});
    ffmpeg.kill("SIGTERM");
    bot.kill("SIGTERM");
  }
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
