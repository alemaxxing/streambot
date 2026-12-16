// Drop and rejoin the dashboard camera publisher. Line protocol on stdout.
// START / DROP / JOIN / QUIT on stdin. Chrome is the system binary.
const fs = require("fs");
const puppeteer = require("/tmp/perf-npm/node_modules/puppeteer-core");

const url = process.argv[2];
const chrome = process.argv[3] || "/usr/local/bin/google-chrome";

function say(line) {
  fs.writeSync(1, line + "\n");
}

function fail(message) {
  say("ERROR " + message);
  process.exit(1);
}

function readline() {
  return new Promise((resolve) => {
    let buf = "";
    const onData = (chunk) => {
      buf += chunk.toString();
      const i = buf.indexOf("\n");
      if (i >= 0) {
        process.stdin.off("data", onData);
        resolve(buf.slice(0, i).trim());
      }
    };
    process.stdin.on("data", onData);
  });
}

(async () => {
  const browser = await puppeteer.launch({
    executablePath: chrome,
    headless: true,
    args: [
      "--no-sandbox",
      "--disable-dev-shm-usage",
      "--use-fake-device-for-media-stream",
      "--use-fake-ui-for-media-stream",
      "--disable-features=WebRtcHideLocalIpsWithMdns",
      "--autoplay-policy=no-user-gesture-required",
      "--host-resolver-rules=MAP localhost 127.0.0.1",
    ],
  });
  const page = await browser.newPage();
  page.on("console", (msg) => say("PAGE " + msg.type() + " " + msg.text()));
  page.on("pageerror", (err) => say("PAGEERROR " + err.message));
  await page.goto(url, { waitUntil: "domcontentloaded", timeout: 20000 });
  await page.click("#cam-btn");
  const preview = await page
    .waitForFunction(() => !document.getElementById("live-start").disabled, { timeout: 20000 })
    .then(() => true)
    .catch(async () => {
      const note = await page.$eval("#live-note", (el) => el.textContent || "");
      say("PAGE note " + note);
      return false;
    });
  if (!preview) fail("no preview");
  say("READY");

  async function goLive() {
    await page.click("#live-start");
    const up = await page
      .waitForFunction(() => window.__streambotLive === "up", { timeout: 20000 })
      .then(() => true)
      .catch(async () => {
        const note = await page.$eval("#live-note", (el) => el.textContent || "");
        say("PAGE start-failed " + note);
        return false;
      });
    if (!up) fail("whip did not start");
    say("UP " + Date.now() / 1000);
  }

  async function drop() {
    await page.click("#live-stop");
    const down = await page
      .waitForFunction(() => window.__streambotLive === "down", { timeout: 10000 })
      .then(() => true)
      .catch(() => false);
    if (!down) fail("whip did not stop");
    say("DOWN " + Date.now() / 1000);
  }

  for (;;) {
    const cmd = await readline();
    if (cmd === "START" || cmd === "JOIN") await goLive();
    else if (cmd === "DROP") await drop();
    else if (cmd === "QUIT") break;
    else fail("unknown " + cmd);
  }
  await browser.close();
  say("BYE");
})().catch((err) => {
  fail(err && err.stack ? err.stack.split("\n")[0] : String(err));
});
