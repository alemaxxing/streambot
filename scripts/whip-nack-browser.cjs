const { chromium } = require("playwright");

const url = process.argv[2];
const holdMs = Number(process.argv[3] || "8000");
const videoFile = process.env.STREAMBOT_FAKE_VIDEO || "";

(async () => {
  const args = [
    "--use-fake-device-for-media-stream",
    "--use-fake-ui-for-media-stream",
    "--disable-features=WebRtcHideLocalIpsWithMdns",
    "--autoplay-policy=no-user-gesture-required",
    "--no-sandbox",
    "--disable-dev-shm-usage",
  ];
  if (videoFile) args.push("--use-file-for-fake-video-capture=" + videoFile);
  const browser = await chromium.launch({ headless: true, args });
  const page = await browser.newPage();
  page.on("pageerror", (err) => console.log("pageerror:", err.message));
  await page.goto(url, { waitUntil: "domcontentloaded" });
  if (process.env.STREAMBOT_MIC === "0") {
    await page.evaluate(() => {
      document.getElementById("mic-on").checked = false;
    });
  }
  await page.click("#cam-btn");
  const preview = await page
    .waitForFunction(() => !document.getElementById("live-start").disabled, null, { timeout: 15000 })
    .then(() => true)
    .catch(() => false);
  if (!preview) {
    console.error("no preview");
    await browser.close();
    process.exit(1);
  }
  await page.click("#live-start");
  const up = await page
    .waitForFunction(() => window.__streambotLive === "up", null, { timeout: 20000 })
    .then(() => true)
    .catch(() => false);
  if (!up) {
    console.error("whip did not start");
    await browser.close();
    process.exit(1);
  }
  const answer = await page.evaluate(() => {
    const sdp = window.__streambotPc && window.__streambotPc.remoteDescription
      ? window.__streambotPc.remoteDescription.sdp
      : "";
    return sdp.split("\n").map((line) => line.trim()).filter((line) =>
      line.startsWith("a=rtpmap:") || line.startsWith("a=fmtp:") || line.startsWith("a=rtcp-fb:")
    );
  });
  for (const line of answer) console.log("ANSWER", line);
  if (process.env.STREAMBOT_SETTINGS === "1") {
    const settings = await page.evaluate(async () => {
      const pc = window.__streambotPc;
      const sender = pc.getSenders().find((item) => item.track && item.track.kind === "video");
      const params = sender.getParameters();
      const track = sender.track;
      const media = track.getSettings ? track.getSettings() : {};
      const asked = window.__senderEncoding || {};
      const encoding = params.encodings && params.encodings[0] ? params.encodings[0] : {};
      return {
        askedMaxBitrate: asked.maxBitrate || 0,
        askedScaleResolutionDownBy: asked.scaleResolutionDownBy || 0,
        maxBitrate: encoding.maxBitrate || 0,
        scaleResolutionDownBy: encoding.scaleResolutionDownBy || 0,
        degradationPreference: params.degradationPreference || "",
        contentHint: track.contentHint || "",
        width: media.width || 0,
        height: media.height || 0,
        frameRate: media.frameRate || 0,
      };
    });
    console.log("SETTINGS", JSON.stringify(settings));
  }
  let nack = 0;
  let rtx = 0;
  const until = Date.now() + holdMs;
  while (Date.now() < until) {
    await page.waitForTimeout(500);
    const snap = await page.evaluate(async () => {
      const pc = window.__streambotPc;
      if (!pc) return null;
      const report = await pc.getStats();
      let nackCount = 0;
      let retransmitted = 0;
      report.forEach((row) => {
        if (row.type === "outbound-rtp" && row.kind === "video") {
          nackCount = row.nackCount || 0;
          retransmitted = row.retransmittedPacketsSent || 0;
        }
      });
      return { nackCount, retransmitted };
    });
    if (snap) {
      nack = snap.nackCount;
      rtx = snap.retransmitted;
      console.log("NACK", nack, "RTX", rtx);
    }
  }
  console.log("RESULT nack=" + nack + " rtx=" + rtx);
  await page.click("#live-stop").catch(() => {});
  await browser.close();
  if (process.env.STREAMBOT_REQUIRE_NACK === "1" && nack <= 0) process.exit(2);
})().catch((err) => {
  console.error(err && err.stack ? err.stack : err);
  process.exit(1);
});
