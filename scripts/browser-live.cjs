const { chromium } = require("playwright");

const url = process.argv[2];
const mode = process.argv[3] || "camera";
const holdMs = Number(process.argv[4] || "9000");

function fail(message, code) {
  console.error(message);
  process.exit(code);
}

(async () => {
  const browser = await chromium.launch({
    headless: true,
    args: [
      "--use-fake-device-for-media-stream",
      "--use-fake-ui-for-media-stream",
      "--disable-features=WebRtcHideLocalIpsWithMdns",
      "--auto-select-desktop-capture-source=Entire screen",
      "--allow-http-screen-capture",
    ],
  });
  const page = await browser.newPage();
  page.on("console", (msg) => console.log("page:", msg.type(), msg.text()));
  page.on("pageerror", (err) => console.log("pageerror:", err.message));
  await page.goto(url, { waitUntil: "domcontentloaded" });
  const button = mode === "screen" ? "#screen-btn" : "#cam-btn";
  await page.click(button);
  const preview = await page
    .waitForFunction(() => !document.getElementById("live-start").disabled, null, {
      timeout: 15000,
    })
    .then(() => true)
    .catch(async () => {
      const note = await page.locator("#live-note").textContent();
      console.error("preview failed:", note || "(no note)");
      return false;
    });
  if (!preview) {
    await browser.close();
    fail("no preview", mode === "screen" ? 2 : 1);
  }
  await page.click("#live-start");
  const up = await page
    .waitForFunction(() => window.__streambotLive === "up", null, { timeout: 20000 })
    .then(() => true)
    .catch(async () => {
      const note = await page.locator("#live-note").textContent();
      console.error("start failed:", note || "(no note)");
      return false;
    });
  if (!up) {
    await browser.close();
    fail("whip did not start", mode === "screen" ? 2 : 1);
  }
  await page.waitForTimeout(holdMs);
  await page.click("#live-stop");
  await page.waitForFunction(() => window.__streambotLive === "down", null, {
    timeout: 10000,
  });
  await browser.close();
})().catch((err) => {
  console.error(err && err.stack ? err.stack : err);
  process.exit(1);
});
