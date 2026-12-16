const { chromium } = require("playwright");

const url = process.argv[2];
const mode = process.argv[3] || "camera";
const holdMs = Number(process.argv[4] || "9000");
const videoFile = process.env.STREAMBOT_FAKE_VIDEO || "";

function fail(message, code) {
  console.error(message);
  process.exit(code);
}

(async () => {
  const args = [
    "--use-fake-device-for-media-stream",
    "--use-fake-ui-for-media-stream",
    "--disable-features=WebRtcHideLocalIpsWithMdns",
    "--auto-select-desktop-capture-source=Entire screen",
    "--allow-http-screen-capture",
    "--autoplay-policy=no-user-gesture-required",
  ];
  if (videoFile) {
    args.push("--use-file-for-fake-video-capture=" + videoFile);
  }
  if (new URL(url).hostname === "localhost") {
    args.push("--host-resolver-rules=MAP localhost 127.0.0.1");
  }
  const browser = await chromium.launch({
    headless: true,
    args,
  });
  const page = await browser.newPage();
  page.on("console", (msg) => console.log("page:", msg.type(), msg.text()));
  page.on("pageerror", (err) => console.log("pageerror:", err.message));
  await page.goto(url, { waitUntil: "domcontentloaded" });
  if (process.env.STREAMBOT_HEADER_SHOT) {
    await page.locator(".sb-header").screenshot({ path: process.env.STREAMBOT_HEADER_SHOT });
  }
  const button = mode === "screen" ? "#screen-btn" : mode === "area" ? "#area-btn" : "#cam-btn";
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
    fail("no preview", mode === "camera" ? 1 : 2);
  }
  if (mode === "area") {
    const ready = await page
      .waitForSelector(".sb-area-root", { timeout: 15000 })
      .then(() => true)
      .catch(async () => {
        const note = await page.locator("#live-note").textContent();
        console.error("area picker missing:", note || "(no note)");
        return false;
      });
    if (!ready) {
      await browser.close();
      fail("area picker was not ready", 2);
    }
    const dragged = await page
      .waitForFunction(() => {
        const video = document.getElementById("preview");
        const overlay = document.querySelector(".sb-area-root");
        if (!overlay || !video || video.videoWidth < 2) return null;
        const box = overlay.getBoundingClientRect();
        if (box.width < 2 || box.height < 2) return null;
        return {
          x1: box.left + box.width * 0.4,
          y1: box.top + box.height * 0.4,
          x2: box.left + box.width * 0.8,
          y2: box.top + box.height * 0.8,
          videoWidth: video.videoWidth,
          videoHeight: video.videoHeight,
        };
      }, null, { timeout: 10000 })
      .then((handle) => handle.jsonValue())
      .catch(() => null);
    if (!dragged) {
      await browser.close();
      fail("area preview had no dimensions", 2);
    }
    await page.evaluate(({ x1, y1, x2, y2 }) => {
      const overlay = document.querySelector(".sb-area-root");
      function fire(type, x, y) {
        overlay.dispatchEvent(new PointerEvent(type, {
          bubbles: true,
          cancelable: true,
          clientX: x,
          clientY: y,
          button: 0,
          buttons: type === "pointerup" ? 0 : 1,
          pointerId: 1,
          pointerType: "mouse",
        }));
      }
      fire("pointerdown", x1, y1);
      fire("pointermove", x2, y2);
      fire("pointerup", x2, y2);
    }, dragged);
    const chosen = await page.evaluate(() => window.__areaRect);
    console.log("area source", dragged.videoWidth + "x" + dragged.videoHeight);
    console.log("area rect", JSON.stringify(chosen));
    if (!chosen || chosen.width < 2 || chosen.height < 2) {
      await browser.close();
      fail("area rect was not chosen", 2);
    }
    if (chosen.width >= dragged.videoWidth && chosen.height >= dragged.videoHeight) {
      await browser.close();
      fail("area rect covers the whole frame", 2);
    }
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
    fail("whip did not start", mode === "camera" ? 1 : 2);
  }
  if (mode === "area") {
    const size = await page.evaluate(() => window.__areaSize);
    if (!size || !size.width || !size.height) {
      await browser.close();
      fail("cropped track has no size", 2);
    }
    console.log("area-size width=" + size.width + " height=" + size.height);
  }
  const statusUrl = new URL("/api/status", url).toString();
  const resizeAfter = Number(process.env.STREAMBOT_RESIZE_AFTER_MS || "0");
  const holdStart = Date.now();
  let peak = 0;
  let resized = false;
  const holdUntil = holdStart + holdMs;
  while (Date.now() < holdUntil) {
    await page.waitForTimeout(500);
    if (mode === "camera" && resizeAfter && !resized && Date.now() - holdStart >= resizeAfter) {
      resized = true;
      const resize = await page.evaluate(async () => {
        const preview = document.getElementById("preview");
        const track = preview && preview.srcObject && preview.srcObject.getVideoTracks()[0];
        let constraints = "no-track";
        if (track) {
          try {
            await track.applyConstraints({ width: { ideal: 160 }, height: { ideal: 90 } });
            constraints = "ok";
          } catch (err) {
            constraints = err && err.message ? err.message : "failed";
          }
        }
        const pc = window.__streambotPc;
        const sender = pc && pc.getSenders().find(function (item) {
          return item.track && item.track.kind === "video";
        });
        if (sender) {
          const params = sender.getParameters();
          if (!params.encodings || !params.encodings.length) params.encodings = [{}];
          params.encodings[0].scaleResolutionDownBy = 2;
          await sender.setParameters(params);
        }
        const settings = track && track.getSettings ? track.getSettings() : {};
        return { constraints: constraints, width: settings.width || 0, height: settings.height || 0 };
      });
      console.log("resize", JSON.stringify(resize));
    }
    if (mode !== "camera") continue;
    const snap = await page.evaluate(async (statusUrl) => {
      const res = await fetch(statusUrl);
      if (!res.ok) return { ingest: 0, dests: "" };
      const body = await res.json();
      const dests = (body.destinations || []).map(function (dest) {
        return dest.name + "=" + dest.state + ":" + dest.bitrate;
      }).join(",");
      return {
        ingest: body.ingest && body.ingest.bitrate ? body.ingest.bitrate : 0,
        dests: dests
      };
    }, statusUrl);
    if (snap.ingest > peak) peak = snap.ingest;
    console.log("ingest-bitrate", snap.ingest);
    console.log("dest-bitrate", snap.dests);
  }
  if (process.env.STREAMBOT_STEADY === "1") {
    const info = await page.evaluate(async (statusUrl) => {
      const res = await fetch(statusUrl);
      const body = res.ok ? await res.json() : {};
      const ingest = body.ingest || {};
      const line = document.getElementById("ingest");
      const video = line ? line.querySelector(".sb-ingest-video") : null;
      const style = video ? getComputedStyle(video) : null;
      const pc = window.__streambotPc;
      let outbound = null;
      if (pc) {
        const report = await pc.getStats();
        report.forEach(function (row) {
          if (row.type === "outbound-rtp" && row.kind === "video") {
            outbound = {
              targetBitrate: row.targetBitrate || 0,
              qualityLimitationReason: row.qualityLimitationReason || "",
              frameWidth: row.frameWidth || 0,
              frameHeight: row.frameHeight || 0,
              framesPerSecond: row.framesPerSecond || 0,
            };
          }
        });
      }
      return {
        width: ingest.width == null ? null : ingest.width,
        height: ingest.height == null ? null : ingest.height,
        fps: ingest.fps == null ? null : ingest.fps,
        text: video ? video.textContent : "",
        hidden: !line || !!line.hidden,
        fontFamily: style ? style.fontFamily : "",
        fontSize: style ? style.fontSize : "",
        outbound: outbound,
      };
    }, statusUrl);
    console.log("steady-status", JSON.stringify(info));
  }
  if (mode === "camera" && peak <= 0) {
    await browser.close();
    fail("ingest bitrate stayed 0", 1);
  }
  const rejoins = Number(process.env.STREAMBOT_REJOINS || "0");
  for (let i = 0; i < rejoins; i++) {
    await page.click("#live-stop");
    await page.waitForFunction(() => window.__streambotLive === "down", null, {
      timeout: 10000,
    });
    await page.waitForTimeout(400);
    await page.click("#live-start");
    await page.waitForFunction(() => window.__streambotLive === "up", null, {
      timeout: 20000,
    });
    await page.waitForTimeout(1500);
    console.log("rejoin", i + 1);
  }
  await page.click("#live-stop");
  await page.waitForFunction(() => window.__streambotLive === "down", null, {
    timeout: 10000,
  });
  await browser.close();
})().catch((err) => {
  console.error(err && err.stack ? err.stack : err);
  process.exit(1);
});
