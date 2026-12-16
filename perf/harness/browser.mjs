// Headless Chrome: time to first paint, and capture-page renderer CPU / dropped frames.
//
// `node browser.mjs render URL`  — 5 cold loads, cache disabled.
// `node browser.mjs capture URL` — camera, screen, area, 5 alternating runs.
//
// Screen and Area use a 1920x1080 30fps canvas as the display source when
// getDisplayMedia cannot see a real screen (typical in headless). That fact
// is recorded on each sample. Camera uses Chrome's fake device via the button.

import { execSync } from "node:child_process";
import { mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import puppeteer from "puppeteer-core";

const CHROME = process.env.CHROME_PATH || "/usr/local/bin/google-chrome";
const CLK = Number(execSync("getconf CLK_TCK", { encoding: "utf8" }).trim());
const WINDOW_MS = 8000;
const RUNS = 5;

function procTicks(pid) {
  const text = readFileSync(`/proc/${pid}/stat`, "utf8");
  const rest = text.slice(text.lastIndexOf(")") + 2).trim().split(/\s+/);
  return Number(rest[11]) + Number(rest[12]);
}

function chromeRows() {
  const rows = [];
  for (const name of readdirSync("/proc")) {
    if (!/^\d+$/.test(name)) continue;
    let cmd = "";
    try {
      cmd = readFileSync(`/proc/${name}/cmdline`).toString("utf8");
    } catch {
      continue;
    }
    if (!cmd.includes("chrome")) continue;
    let type = "browser";
    if (cmd.includes("--type=renderer")) type = "renderer";
    else if (cmd.includes("--type=gpu-process")) type = "gpu";
    else if (cmd.includes("--type=")) type = "other";
    try {
      rows.push({ pid: Number(name), type, ticks: procTicks(name) });
    } catch {
      // process exited between cmdline and stat
    }
  }
  return rows;
}

function startCpu() {
  const t0 = process.hrtime.bigint();
  const rows = chromeRows();
  return () => {
    const elapsed = Number(process.hrtime.bigint() - t0) / 1e9;
    const by = {};
    for (const row of rows) {
      let ticks;
      try {
        ticks = procTicks(row.pid);
      } catch {
        continue;
      }
      const pct = ((ticks - row.ticks) / CLK / elapsed) * 100;
      by[row.type] = (by[row.type] || 0) + pct;
    }
    const round = (n) => Number((n || 0).toFixed(2));
    return {
      elapsed_sec: Number(elapsed.toFixed(3)),
      renderer_cpu_pct: round(by.renderer),
      gpu_cpu_pct: round(by.gpu),
      browser_cpu_pct: round(by.browser),
    };
  };
}

async function launch() {
  return puppeteer.launch({
    executablePath: CHROME,
    headless: true,
    args: [
      "--no-sandbox",
      "--disable-dev-shm-usage",
      "--autoplay-policy=no-user-gesture-required",
      "--use-fake-ui-for-media-stream",
      "--use-fake-device-for-media-stream",
      "--disable-background-timer-throttling",
      "--disable-renderer-backgrounding",
      "--disable-backgrounding-occluded-windows",
      "--use-angle=swiftshader",
    ],
  });
}

function median(values) {
  const xs = [...values].sort((a, b) => a - b);
  return xs[Math.floor(xs.length / 2)];
}

async function renderBench(url) {
  const browser = await launch();
  const samples = [];
  try {
    for (let i = 0; i < RUNS; i++) {
      const page = await browser.newPage();
      const client = await page.createCDPSession();
      await client.send("Network.setCacheDisabled", { cacheDisabled: true });
      await page.evaluateOnNewDocument(() => {
        window.__firstFrame = new Promise((resolve) => {
          requestAnimationFrame((t) => resolve(t));
        });
      });
      await page.goto(url, { waitUntil: "load", timeout: 15000 });
      const timing = await page.evaluate(async () => {
        const nav = performance.getEntriesByType("navigation")[0];
        const paints = performance.getEntriesByType("paint").map((p) => ({
          name: p.name,
          start: p.startTime,
        }));
        const resources = performance.getEntriesByType("resource").map((r) => ({
          name: r.name.replace(location.origin, ""),
          transferSize: r.transferSize,
          decodedBodySize: r.decodedBodySize,
          duration: Math.round(r.duration * 10) / 10,
        }));
        const fontWaitStart = performance.now();
        if (document.fonts) await document.fonts.ready;
        const firstFrame = await window.__firstFrame;
        return {
          ttfb_ms: nav.responseStart,
          dom_content_loaded_ms: nav.domContentLoadedEventEnd,
          load_ms: nav.loadEventEnd,
          transfer_bytes: nav.transferSize,
          decoded_bytes: nav.decodedBodySize,
          paints,
          resources,
          fonts_ready_ms: performance.now() - fontWaitStart,
          font_faces: document.fonts ? document.fonts.size : 0,
          first_frame_ms: firstFrame,
        };
      });
      samples.push({ i, ...timing });
      console.log(JSON.stringify({ i, paints: timing.paints, resources: timing.resources.length }));
      await page.close();
    }
  } finally {
    await browser.close();
  }
  const fcp = samples.map((s) => s.first_frame_ms);
  const summary = {
    runs: RUNS,
    first_frame_ms: { median: median(fcp), min: Math.min(...fcp), max: Math.max(...fcp) },
    note: "Headless Chrome exposed no paint entries. first_frame_ms is the first requestAnimationFrame timestamp.",
    load_ms: {
      median: median(samples.map((s) => s.load_ms)),
      min: Math.min(...samples.map((s) => s.load_ms)),
      max: Math.max(...samples.map((s) => s.load_ms)),
    },
  };
  return { summary, samples };
}

async function installHooks(page, fakeDisplay) {
  await page.evaluate((useFake) => {
    window.__draws = 0;
    window.__captured = [];
    window.__pcs = [];
    window.__enc = null;
    const origDraw = CanvasRenderingContext2D.prototype.drawImage;
    CanvasRenderingContext2D.prototype.drawImage = function (...args) {
      window.__draws += 1;
      return origDraw.apply(this, args);
    };
    const origCap = HTMLCanvasElement.prototype.captureStream;
    HTMLCanvasElement.prototype.captureStream = function (fps) {
      const stream = origCap.call(this, fps);
      window.__captured.push({ fps, w: this.width, h: this.height, stream });
      return stream;
    };
    const Orig = window.RTCPeerConnection;
    function Wrapped(cfg) {
      const pc = new Orig(cfg);
      window.__pcs.push(pc);
      return pc;
    }
    Wrapped.prototype = Orig.prototype;
    window.RTCPeerConnection = Wrapped;
    const origFetch = window.fetch.bind(window);
    window.fetch = async (url, opts) => {
      const href = String(url);
      if (href.includes("/api/whip")) {
        const pc = window.__pcs[0];
        const sender = pc && pc.getSenders().find((s) => s.track && s.track.kind === "video");
        let params = null;
        let paramError = null;
        try {
          params = sender ? sender.getParameters() : null;
        } catch (err) {
          paramError = String(err);
        }
        window.__enc = {
          hint: sender && sender.track ? sender.track.contentHint : null,
          settings: sender && sender.track && sender.track.getSettings ? sender.track.getSettings() : null,
          params,
          paramError,
          degradationPreference: params ? params.degradationPreference || null : null,
          maxBitrate: params && params.encodings && params.encodings[0] ? params.encodings[0].maxBitrate : null,
          sdp: opts && typeof opts.body === "string" ? opts.body : null,
        };
        return new Response(JSON.stringify({ error: "bench stub" }), {
          status: 500,
          headers: { "content-type": "application/json" },
        });
      }
      return origFetch(url, opts);
    };
    if (useFake) {
      navigator.mediaDevices.getDisplayMedia = async () => {
        const canvas = document.createElement("canvas");
        canvas.width = 1920;
        canvas.height = 1080;
        const ctx = canvas.getContext("2d", { alpha: false });
        let n = 0;
        const paint = () => {
          n += 1;
          ctx.fillStyle = n % 2 ? "#204060" : "#183828";
          ctx.fillRect(0, 0, 1920, 1080);
          ctx.fillStyle = "#ffffff";
          ctx.fillRect((n * 17) % 1880, 400, 40, 80);
        };
        paint();
        const stream = canvas.captureStream(30);
        const timer = setInterval(paint, 1000 / 30);
        stream.getVideoTracks()[0].addEventListener("ended", () => clearInterval(timer));
        const audio = new AudioContext();
        const osc = audio.createOscillator();
        const dest = audio.createMediaStreamDestination();
        osc.frequency.value = 440;
        osc.connect(dest);
        osc.start();
        stream.addTrack(dest.stream.getAudioTracks()[0]);
        window.__fakeDisplay = true;
        return stream;
      };
    }
  }, fakeDisplay);
}

async function countPreview(page, ms) {
  return page.evaluate(async (ms) => {
    const video = document.querySelector("#preview");
    const t0 = performance.now();
    const q0 = video.getVideoPlaybackQuality();
    let rvfc = 0;
    await new Promise((resolve) => {
      const loop = () => {
        rvfc += 1;
        if (performance.now() - t0 < ms) video.requestVideoFrameCallback(loop);
        else resolve();
      };
      video.requestVideoFrameCallback(loop);
    });
    const q1 = video.getVideoPlaybackQuality();
    const track = video.srcObject.getVideoTracks()[0];
    return {
      rvfc,
      duration_ms: performance.now() - t0,
      presented: q1.totalVideoFrames - q0.totalVideoFrames,
      dropped: q1.droppedVideoFrames - q0.droppedVideoFrames,
      width: video.videoWidth,
      height: video.videoHeight,
      settings: track.getSettings(),
      hint: track.contentHint,
      draws: window.__draws,
    };
  }, ms);
}

async function countCrop(page, ms) {
  return page.evaluate(async (ms) => {
    const last = window.__captured[window.__captured.length - 1];
    const track = last.stream.getVideoTracks()[0];
    const draws0 = window.__draws;
    const t0 = performance.now();
    let frames = 0;
    let nonzero = null;
    let processor = typeof MediaStreamTrackProcessor === "function";
    if (processor) {
      try {
        const reader = new MediaStreamTrackProcessor({ track }).readable.getReader();
        while (performance.now() - t0 < ms) {
          const remain = ms - (performance.now() - t0);
          const next = await Promise.race([
            reader.read(),
            new Promise((resolve) => setTimeout(() => resolve({ timeout: true }), Math.max(50, remain))),
          ]);
          if (next.timeout || next.done) break;
          frames += 1;
          if (nonzero === null) {
            try {
              const buf = new Uint8Array(64);
              await next.value.copyTo(buf);
              nonzero = buf.some((b) => b !== 0);
            } catch (err) {
              nonzero = String(err).slice(0, 120);
            }
          }
          next.value.close();
        }
        reader.releaseLock();
      } catch (err) {
        processor = String(err).slice(0, 160);
      }
    }
    const settings = track.getSettings();
    return {
      frames,
      processor,
      nonzero,
      duration_ms: performance.now() - t0,
      draws: window.__draws - draws0,
      width: last.w,
      height: last.h,
      capture_fps: last.fps,
      settings,
      hint: track.contentHint,
      enc: window.__enc,
    };
  }, ms);
}

async function captureBench(url) {
  const browser = await launch();
  const samples = [];
  let realDisplay = null;
  try {
    const probe = await browser.newPage();
    await probe.goto(url, { waitUntil: "load", timeout: 15000 });
    realDisplay = await probe.evaluate(async () => {
      try {
        const stream = await navigator.mediaDevices.getDisplayMedia({ video: true, audio: false });
        const settings = stream.getVideoTracks()[0].getSettings();
        stream.getTracks().forEach((t) => t.stop());
        return { ok: true, settings };
      } catch (err) {
        return { ok: false, name: err.name, message: err.message };
      }
    });
    const caps = await probe.evaluate(() => {
      const video = RTCRtpSender.getCapabilities ? RTCRtpSender.getCapabilities("video") : null;
      return (video ? video.codecs : [])
        .filter((c) => c.mimeType.toLowerCase().includes("h264") || c.mimeType.toLowerCase().includes("vp8"))
        .map((c) => ({ mimeType: c.mimeType, sdpFmtpLine: c.sdpFmtpLine || "" }));
    });
    await probe.close();
    console.log(JSON.stringify({ realDisplay, h264: caps.filter((c) => c.mimeType.toLowerCase().includes("h264")).length }));

    const modes = only ? [only] : ["camera", "screen", "area"];
    for (let i = 0; i < RUNS; i++) {
      for (const mode of modes) {
        const page = await browser.newPage();
        page.on("pageerror", (err) => console.error("pageerror", mode, String(err)));
        try {
          await page.goto(url, { waitUntil: "load", timeout: 15000 });
          const fake = mode === "area" || (mode === "screen" && !realDisplay.ok);
          await installHooks(page, fake);
          const button = mode === "camera" ? "#cam-btn" : mode === "screen" ? "#screen-btn" : "#area-btn";
          await page.$eval(button, (el) => el.click());
          await page.waitForFunction(() => {
            const video = document.querySelector("#preview");
            return video && video.videoWidth >= 2 && video.readyState >= 2;
          }, { timeout: 10000 });
          let row;
          if (mode === "area") {
            await page.waitForFunction(() => !document.querySelector("#live-start").disabled, { timeout: 5000 });
            const overlap = await page.evaluate(() => {
              const button = document.querySelector("#live-start").getBoundingClientRect();
              const overlay = document.querySelector(".sb-area-root");
              const box = overlay ? overlay.getBoundingClientRect() : null;
              const hit = document.elementFromPoint(button.x + button.width / 2, button.y + button.height / 2);
              return {
                button: { x: button.x, y: button.y, w: button.width, h: button.height },
                overlay: box && { x: box.x, y: box.y, w: box.width, h: box.height },
                hit: hit && (hit.id || hit.className || hit.tagName),
              };
            });
            await page.$eval("#live-start", (el) => el.click());
            await page.waitForFunction(() => window.__captured && window.__captured.length > 0, { timeout: 10000 });
            page.__overlap = overlap;
            const stop = startCpu();
            const counted = await countCrop(page, WINDOW_MS);
            row = { mode, i, source: fake ? "canvas-1080p30" : "getDisplayMedia", overlap: page.__overlap, ...counted, cpu: stop() };
          } else {
            const stop = startCpu();
            const counted = await countPreview(page, WINDOW_MS);
            row = {
              mode,
              i,
              source: mode === "camera" ? "fake-device" : fake ? "canvas-1080p30" : "getDisplayMedia",
              ...counted,
              cpu: stop(),
            };
          }
          if (row.enc && row.enc.sdp) {
            const line = row.enc.sdp.split("\n").find((l) => l.includes("profile-level-id")) || "";
            row.profile_level_id = (line.match(/profile-level-id=([0-9a-fA-F]+)/) || [])[1] || null;
            row.sdp_h264 = row.enc.sdp.includes("H264") || row.enc.sdp.includes("h264");
            delete row.enc.sdp;
          }
          samples.push(row);
          console.log(JSON.stringify({
            mode,
            i,
            source: row.source,
            renderer: row.cpu.renderer_cpu_pct,
            w: row.width,
            h: row.height,
            frames: row.frames || row.rvfc,
            dropped: row.dropped,
            draws: row.draws,
          }));
        } catch (err) {
          samples.push({ mode, i, error: String(err).slice(0, 400) });
          console.log(JSON.stringify({ mode, i, error: String(err).slice(0, 200) }));
        } finally {
          await page.close();
        }
      }
    }
    return { realDisplay, caps, samples };
  } finally {
    await browser.close();
  }
}

async function encBench(url) {
  const browser = await launch();
  const out = [];
  try {
    for (const mode of ["camera", "screen", "area"]) {
      const page = await browser.newPage();
      try {
        await page.goto(url, { waitUntil: "load", timeout: 15000 });
        await installHooks(page, mode === "area");
        const button = mode === "camera" ? "#cam-btn" : mode === "screen" ? "#screen-btn" : "#area-btn";
        await page.$eval(button, (el) => el.click());
        await page.waitForFunction(() => {
          const video = document.querySelector("#preview");
          return video && video.videoWidth >= 2;
        }, { timeout: 10000 });
        await page.waitForFunction(() => !document.querySelector("#live-start").disabled, { timeout: 5000 });
        await page.$eval("#live-start", (el) => el.click());
        await page.waitForFunction(() => window.__enc, { timeout: 10000 });
        const enc = await page.evaluate(() => {
          const caps = RTCRtpSender.getCapabilities("video");
          return {
            enc: window.__enc,
            h264: caps.codecs
              .filter((c) => c.mimeType.toLowerCase() === "video/h264")
              .map((c) => c.sdpFmtpLine),
          };
        });
        const sdp = enc.enc.sdp || "";
        const profiles = [...sdp.matchAll(/profile-level-id=([0-9a-fA-F]+)/g)].map((m) => m[1]);
        delete enc.enc.sdp;
        out.push({ mode, ...enc, profiles, sdp_has_h264: /H264/i.test(sdp) });
        console.log(JSON.stringify({ mode, hint: enc.enc.hint, maxBitrate: enc.enc.maxBitrate, degradation: enc.enc.degradationPreference, profiles, settings: enc.enc.settings }));
      } catch (err) {
        out.push({ mode, error: String(err).slice(0, 400) });
        console.log(JSON.stringify({ mode, error: String(err).slice(0, 200) }));
      } finally {
        await page.close();
      }
    }
  } finally {
    await browser.close();
  }
  return out;
}

async function splitBench(url) {
  const browser = await launch();
  const samples = [];
  try {
    for (let i = 0; i < RUNS; i++) {
      for (const kind of ["source", "crop"]) {
        const page = await browser.newPage();
        try {
          await page.goto(url, { waitUntil: "load", timeout: 15000 });
          await page.evaluate(async (kind) => {
            const { cropStream } = await import("/area-capture.js");
            const canvas = document.createElement("canvas");
            canvas.width = 1920;
            canvas.height = 1080;
            const ctx = canvas.getContext("2d", { alpha: false });
            let n = 0;
            const paint = () => {
              n += 1;
              ctx.fillStyle = n % 2 ? "#204060" : "#183828";
              ctx.fillRect(0, 0, 1920, 1080);
            };
            paint();
            const stream = canvas.captureStream(30);
            const timer = setInterval(paint, 1000 / 30);
            window.__splitTimer = timer;
            window.__draws = 0;
            const orig = CanvasRenderingContext2D.prototype.drawImage;
            CanvasRenderingContext2D.prototype.drawImage = function (...args) {
              window.__draws += 1;
              return orig.apply(this, args);
            };
            let track = stream.getVideoTracks()[0];
            if (kind === "crop") {
              const cropped = await cropStream(stream, null, { fps: 30 });
              track = cropped.getVideoTracks()[0];
            } else {
              const video = document.createElement("video");
              video.muted = true;
              video.playsInline = true;
              video.srcObject = stream;
              video.style.cssText = "position:fixed;left:0;top:0;width:320px;height:180px";
              document.body.appendChild(video);
              await video.play();
            }
            window.__splitTrack = track;
          }, kind);
          const stop = startCpu();
          const counted = await page.evaluate(async (ms) => {
            const track = window.__splitTrack;
            const draws0 = window.__draws;
            const t0 = performance.now();
            let frames = 0;
            const reader = new MediaStreamTrackProcessor({ track }).readable.getReader();
            while (performance.now() - t0 < ms) {
              const remain = ms - (performance.now() - t0);
              const next = await Promise.race([
                reader.read(),
                new Promise((resolve) => setTimeout(() => resolve({ timeout: true }), Math.max(50, remain))),
              ]);
              if (next.timeout || next.done) break;
              frames += 1;
              next.value.close();
            }
            clearInterval(window.__splitTimer);
            return {
              frames,
              draws: window.__draws - draws0,
              duration_ms: performance.now() - t0,
              width: track.getSettings().width,
              height: track.getSettings().height,
            };
          }, WINDOW_MS);
          samples.push({ kind, i, ...counted, cpu: stop() });
          console.log(JSON.stringify({
            kind,
            i,
            frames: counted.frames,
            draws: counted.draws,
            gpu: samples.at(-1).cpu.gpu_cpu_pct,
            rend: samples.at(-1).cpu.renderer_cpu_pct,
          }));
        } catch (err) {
          samples.push({ kind, i, error: String(err).slice(0, 300) });
          console.log(JSON.stringify({ kind, i, error: String(err).slice(0, 200) }));
        } finally {
          await page.close();
        }
      }
    }
  } finally {
    await browser.close();
  }
  return samples;
}

const [mode, url, only] = process.argv.slice(2);
if (!mode || !url) {
  console.error("usage: node browser.mjs render|capture URL");
  process.exit(2);
}
mkdirSync("perf/results", { recursive: true });
if (mode === "render") {
  const result = await renderBench(url);
  writeFileSync("perf/results/first-render.json", JSON.stringify(result, null, 2) + "\n");
  console.log(JSON.stringify(result.summary, null, 2));
} else if (mode === "capture") {
  const result = await captureBench(url);
  const outPath = only ? `perf/results/capture-${only}.json` : "perf/results/capture.json";
  writeFileSync(outPath, JSON.stringify(result, null, 2) + "\n");
  const summary = {};
  for (const name of ["camera", "screen", "area"]) {
    const ok = result.samples.filter((s) => s.mode === name && !s.error && s.cpu);
    const cpu = ok.map((s) => s.cpu.renderer_cpu_pct);
    const frames = ok.map((s) => s.frames || s.presented || s.rvfc || 0);
    summary[name] = {
      ok: ok.length,
      failed: result.samples.filter((s) => s.mode === name && s.error).length,
      renderer_cpu_pct: cpu.length ? { median: median(cpu), min: Math.min(...cpu), max: Math.max(...cpu) } : null,
      frames: frames.length ? { median: median(frames), min: Math.min(...frames), max: Math.max(...frames) } : null,
      source: ok[0] && ok[0].source,
      size: ok[0] && { w: ok[0].width, h: ok[0].height },
    };
  }
  console.log(JSON.stringify(summary, null, 2));
} else if (mode === "split") {
  const samples = await splitBench(url);
  writeFileSync("perf/results/capture-split.json", JSON.stringify(samples, null, 2) + "\n");
  const summary = {};
  for (const kind of ["source", "crop"]) {
    const ok = samples.filter((s) => s.kind === kind && s.cpu);
    const gpu = ok.map((s) => s.cpu.gpu_cpu_pct);
    const rend = ok.map((s) => s.cpu.renderer_cpu_pct);
    summary[kind] = {
      ok: ok.length,
      gpu: gpu.length ? { median: median(gpu), min: Math.min(...gpu), max: Math.max(...gpu) } : null,
      renderer: rend.length ? { median: median(rend), min: Math.min(...rend), max: Math.max(...rend) } : null,
    };
  }
  console.log(JSON.stringify(summary, null, 2));
} else if (mode === "enc") {
  const result = await encBench(url);
  writeFileSync("perf/results/encoder.json", JSON.stringify(result, null, 2) + "\n");
} else {
  console.error("unknown mode");
  process.exit(2);
}
