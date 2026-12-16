const { chromium } = require("playwright");
const fs = require("fs");

const url = process.argv[2];
const holdMs = Number(process.argv[3] || "20000");
const videoFile = process.env.STREAMBOT_FAKE_VIDEO || "";
const statsPath = process.env.STREAMBOT_STATS || "";
const stamp = process.env.STREAMBOT_STAMP === "1";
const wantW = Number(process.env.STREAMBOT_W || "0");
const wantH = Number(process.env.STREAMBOT_H || "0");

const CELL = 64;
const BITS = 16;

function fail(message) {
  console.error(message);
  process.exit(1);
}

function readBarcode(ctx, width) {
  const y = 32;
  const sample = (x) => {
    const p = ctx.getImageData(x, y, 1, 1).data;
    return p[0];
  };
  if (sample(CELL / 2) < 180) return -1;
  if (sample(CELL + CELL / 2) > 80) return -1;
  let n = 0;
  for (let b = 0; b < BITS; b++) {
    const x = (2 + b) * CELL + CELL / 2;
    if (x >= width) return -1;
    n = (n << 1) | (sample(x) >= 128 ? 1 : 0);
  }
  return n;
}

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
  page.on("console", (msg) => console.log("page:", msg.type(), msg.text()));
  page.on("pageerror", (err) => console.log("pageerror:", err.message));
  await page.goto(url, { waitUntil: "domcontentloaded" });
  await page.click("#cam-btn");
  const preview = await page
    .waitForFunction(() => !document.getElementById("live-start").disabled, null, { timeout: 15000 })
    .then(() => true)
    .catch(async () => {
      console.error("preview failed:", await page.locator("#live-note").textContent());
      return false;
    });
  if (!preview) {
    await browser.close();
    fail("no preview");
  }
  const applied = await page.evaluate(async ({ wantW, wantH }) => {
    const video = document.getElementById("preview");
    const track = video && video.srcObject && video.srcObject.getVideoTracks()[0];
    let before = track && track.getSettings ? track.getSettings() : {};
    let constraints = "skip";
    if (track && wantW && wantH) {
      try {
        await track.applyConstraints({
          width: { exact: wantW },
          height: { exact: wantH },
          frameRate: { exact: 30 },
        });
        constraints = "exact";
      } catch (err) {
        try {
          await track.applyConstraints({
            width: { ideal: wantW },
            height: { ideal: wantH },
            frameRate: { ideal: 30 },
          });
          constraints = "ideal";
        } catch (err2) {
          constraints = (err2 && err2.message) || "failed";
        }
      }
    }
    const settings = track && track.getSettings ? track.getSettings() : {};
    return {
      constraints,
      beforeW: before.width || 0,
      beforeH: before.height || 0,
      width: settings.width || 0,
      height: settings.height || 0,
      frameRate: settings.frameRate || 0,
    };
  }, { wantW, wantH });
  console.log("camera", JSON.stringify(applied));
  if (process.env.STREAMBOT_LOCK_RES === "1") {
    await page.evaluate(() => {
      const orig = RTCRtpSender.prototype.setParameters;
      RTCRtpSender.prototype.setParameters = function (params) {
        params.degradationPreference = "maintain-resolution";
        if (params.encodings && params.encodings[0]) params.encodings[0].scaleResolutionDownBy = 1;
        return orig.apply(this, arguments);
      };
    });
  }
  await page.click("#live-start");
  const up = await page
    .waitForFunction(() => window.__streambotLive === "up", null, { timeout: 20000 })
    .then(() => true)
    .catch(async () => {
      console.error("start failed:", await page.locator("#live-note").textContent());
      return false;
    });
  if (!up) {
    await browser.close();
    fail("whip did not start");
  }
  console.log("LIVE", Date.now());
  const sdpInfo = await page.evaluate(() => {
    const pc = window.__streambotPc;
    const keep = (sdp) => (sdp || "").split("\n").map((l) => l.trim()).filter((l) =>
      l.startsWith("a=rtpmap:") || l.startsWith("a=fmtp:") || l.startsWith("a=rtcp-fb:") || l.startsWith("a=candidate:")
    );
    return {
      answer: keep(pc && pc.remoteDescription && pc.remoteDescription.sdp),
      offer: keep(pc && pc.localDescription && pc.localDescription.sdp),
    };
  });
  for (const line of sdpInfo.answer) console.log("ANSWER", line);
  for (const line of sdpInfo.offer) console.log("OFFER", line);

  const stats = [];
  const stamps = [];
  let stampTimer = null;
  if (stamp) {
    await page.exposeFunction("whipStamp", (wall, frame, presented, width, height) => {
      stamps.push({ wall, frame, presented, width, height });
    });
    await page.evaluate(() => {
      const CELL = 64;
      const BITS = 16;
      const video = document.getElementById("preview");
      const canvas = document.createElement("canvas");
      const ctx = canvas.getContext("2d", { willReadFrequently: true });
      function read() {
        const w = video.videoWidth;
        const h = video.videoHeight;
        if (!w || !h) return { frame: -1, width: w || 0, height: h || 0 };
        canvas.width = w;
        canvas.height = 64;
        ctx.drawImage(video, 0, 0, w, 64, 0, 0, w, 64);
        const sample = (x) => ctx.getImageData(x, 32, 1, 1).data[0];
        if (sample(CELL / 2) < 180 || sample(CELL + CELL / 2) > 80) {
          return { frame: -1, width: w, height: h };
        }
        let n = 0;
        for (let b = 0; b < BITS; b++) {
          const x = (2 + b) * CELL + CELL / 2;
          if (x >= w) return { frame: -1, width: w, height: h };
          n = (n << 1) | (sample(x) >= 128 ? 1 : 0);
        }
        return { frame: n, width: w, height: h };
      }
      const pump = () => {
        video.requestVideoFrameCallback((_now, meta) => {
          const got = read();
          window.whipStamp(Date.now(), got.frame, meta.presentedFrames || 0, got.width, got.height);
          pump();
        });
      };
      pump();
    });
  }

  const holdUntil = Date.now() + holdMs;
  while (Date.now() < holdUntil) {
    await page.waitForTimeout(500);
    const snap = await page.evaluate(async () => {
      const pc = window.__streambotPc;
      if (!pc) return null;
      const report = await pc.getStats();
      const out = { t: Date.now() };
      report.forEach((row) => {
        if (row.type === "outbound-rtp" && !row.isRemote) {
          out[row.kind] = {
            bytesSent: row.bytesSent || 0,
            packetsSent: row.packetsSent || 0,
            retransmittedPacketsSent: row.retransmittedPacketsSent || 0,
            retransmittedBytesSent: row.retransmittedBytesSent || 0,
            nackCount: row.nackCount || 0,
            pliCount: row.pliCount || 0,
            firCount: row.firCount || 0,
            framesEncoded: row.framesEncoded || 0,
            keyFramesEncoded: row.keyFramesEncoded || 0,
            frameWidth: row.frameWidth || 0,
            frameHeight: row.frameHeight || 0,
            framesPerSecond: row.framesPerSecond || 0,
            qualityLimitationReason: row.qualityLimitationReason || "",
            targetBitrate: row.targetBitrate || 0,
            totalEncodeTime: row.totalEncodeTime || 0,
          };
        }
        if (row.type === "candidate-pair" && (row.nominated || row.selected || row.state === "succeeded")) {
          const prev = out.pair;
          const cand = {
            availableOutgoingBitrate: row.availableOutgoingBitrate,
            currentRoundTripTime: row.currentRoundTripTime,
            bytesSent: row.bytesSent || 0,
            nominated: !!row.nominated,
            state: row.state || "",
          };
          if (!prev || cand.nominated || (cand.availableOutgoingBitrate && !prev.availableOutgoingBitrate)) {
            out.pair = cand;
          }
        }
        if (row.type === "remote-inbound-rtp") {
          out["remote_" + row.kind] = {
            jitter: row.jitter || 0,
            packetsLost: row.packetsLost || 0,
            roundTripTime: row.roundTripTime || 0,
          };
        }
      });
      return out;
    });
    if (snap) {
      stats.push(snap);
      const v = snap.video || {};
      console.log(
        "STAT",
        snap.t,
        "vbps",
        v.bytesSent || 0,
        "nack",
        v.nackCount || 0,
        "rtx",
        v.retransmittedPacketsSent || 0,
        "pli",
        v.pliCount || 0,
        "kf",
        v.keyFramesEncoded || 0,
        "fps",
        v.framesPerSecond || 0,
        "wh",
        (v.frameWidth || 0) + "x" + (v.frameHeight || 0),
        "limit",
        v.qualityLimitationReason || "",
        "tgt",
        v.targetBitrate || 0,
        "bwe",
        snap.pair && snap.pair.availableOutgoingBitrate != null ? snap.pair.availableOutgoingBitrate : "none"
      );
    }
  }
  if (stampTimer) clearInterval(stampTimer);
  if (statsPath) {
    fs.writeFileSync(statsPath, JSON.stringify({ stats, stamps }, null, 0));
  }
  console.log("STAMPS", stamps.length, "STATS", stats.length);
  await page.click("#live-stop");
  await page.waitForFunction(() => window.__streambotLive === "down", null, { timeout: 10000 }).catch(() => {});
  await browser.close();
})().catch((err) => {
  console.error(err && err.stack ? err.stack : err);
  process.exit(1);
});
