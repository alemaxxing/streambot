import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createServer } from "node:http";
import { existsSync, readFileSync } from "node:fs";
import test from "node:test";
import puppeteer from "puppeteer-core";

const moduleSource = readFileSync(new URL("../src/area-capture.js", import.meta.url));

function chromePath() {
  if (process.env.CHROME_PATH && existsSync(process.env.CHROME_PATH)) return process.env.CHROME_PATH;
  const candidates = [
    "/usr/local/bin/google-chrome",
    "/usr/bin/google-chrome",
    "/usr/bin/google-chrome-stable",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
  ];
  for (const candidate of candidates) {
    if (existsSync(candidate)) return candidate;
  }
  const found = spawnSync(
    "bash",
    ["-lc", "command -v google-chrome || command -v google-chrome-stable || command -v chromium"],
    { encoding: "utf8" },
  );
  const path = (found.stdout || "").trim().split("\n")[0];
  if (found.status === 0 && path) return path;
  throw new Error("Chrome not found. Set CHROME_PATH.");
}

function listen() {
  const server = createServer((req, res) => {
    const url = (req.url || "/").split("?")[0];
    if (url === "/area-capture.js") {
      res.writeHead(200, { "content-type": "text/javascript; charset=utf-8" });
      res.end(moduleSource);
      return;
    }
    res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
    res.end("<!doctype html><html><head><meta charset=utf-8></head><body></body></html>");
  });
  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => resolve(server));
  });
}

test("cropStream matches the chosen region", { timeout: 60000 }, async () => {
  const server = await listen();
  const address = server.address();
  const origin = `http://127.0.0.1:${address.port}`;
  const browser = await puppeteer.launch({
    executablePath: chromePath(),
    headless: true,
    args: [
      "--no-sandbox",
      "--disable-dev-shm-usage",
      "--autoplay-policy=no-user-gesture-required",
      "--use-fake-ui-for-media-stream",
      "--use-fake-device-for-media-stream",
    ],
  });
  try {
    const page = await browser.newPage();
    page.on("pageerror", (err) => {
      console.error("pageerror:", err);
    });
    await page.setViewport({ width: 800, height: 600, deviceScaleFactor: 1 });
    await page.goto(origin, { waitUntil: "load" });
    const result = await page.evaluate(runInPage);
    assert.ok(result.areaFps >= 24, "area fps " + result.areaFps);
    assert.ok(result.hiddenColors >= 2, "hidden colors " + result.hiddenColors);
    assert.equal(result.white.settings.width, 80, JSON.stringify(result.white));
    assert.equal(result.white.settings.height, 40, JSON.stringify(result.white));
    assert.equal(result.white.width, 80);
    assert.equal(result.white.height, 40);
    assert.ok(result.white.pixel[0] > 200 && result.white.pixel[1] > 200 && result.white.pixel[2] > 200, JSON.stringify(result.white.pixel));
    assert.equal(result.white.audioSame, true);
    assert.equal(result.audioLiveAfterOutputStop, true);

    assert.equal(result.red.settings.width, 80);
    assert.equal(result.red.settings.height, 40);
    assert.ok(result.red.pixel[0] > 180 && result.red.pixel[1] < 80 && result.red.pixel[2] < 80, JSON.stringify(result.red.pixel));
    assert.equal(result.outputEnded, true);
    assert.equal(result.audioLiveAfterSourceEnd, true);

    assert.deepEqual(result.pickerFill, { x: 40, y: 20, width: 80, height: 40 });
    assert.deepEqual(result.pickerResized, { x: 40, y: 20, width: 120, height: 40 });
    assert.deepEqual(result.pickerMoved, { x: 60, y: 20, width: 120, height: 40 });
    assert.equal(result.pickerReset, null);
    assert.ok(Math.abs(result.pickerContain.x - 64) <= 2, JSON.stringify(result.pickerContain));
    assert.ok(Math.abs(result.pickerContain.y - 26) <= 2, JSON.stringify(result.pickerContain));
    assert.ok(Math.abs(result.pickerContain.width - 128) <= 2, JSON.stringify(result.pickerContain));
    assert.ok(Math.abs(result.pickerContain.height - 64) <= 2, JSON.stringify(result.pickerContain));
    assert.ok(result.pickerContain.y < 40, JSON.stringify(result.pickerContain));
  } finally {
    await browser.close();
    await new Promise((resolve) => server.close(resolve));
  }
});

async function runInPage() {
  const { cropStream, attachAreaPicker } = await import("/area-capture.js");
  document.body.style.margin = "0";

  function paint(ctx) {
    ctx.fillStyle = "#ff0000";
    ctx.fillRect(0, 0, 160, 90);
    ctx.fillStyle = "#00ff00";
    ctx.fillRect(160, 0, 160, 90);
    ctx.fillStyle = "#0000ff";
    ctx.fillRect(0, 90, 160, 90);
    ctx.fillStyle = "#ffffff";
    ctx.fillRect(160, 90, 160, 90);
  }

  const pattern = document.createElement("canvas");
  pattern.width = 320;
  pattern.height = 180;
  pattern.style.cssText = "position:fixed;left:-4000px;top:0";
  const pctx = pattern.getContext("2d", { alpha: false });
  paint(pctx);
  document.body.appendChild(pattern);
  const patternStream = pattern.captureStream(30);
  const patternTimer = setInterval(() => paint(pctx), 33);

  const audioCtx = new AudioContext();
  await audioCtx.resume();
  const osc = audioCtx.createOscillator();
  const dest = audioCtx.createMediaStreamDestination();
  osc.frequency.value = 440;
  osc.connect(dest);
  osc.start();
  const audio = dest.stream.getAudioTracks()[0];
  const sourceVideo = patternStream.getVideoTracks()[0];
  const input = new MediaStream([sourceVideo, audio]);

  const pace = await cropStream(input, null, { fps: 30 });
  const paceVideo = document.createElement("video");
  paceVideo.muted = true;
  paceVideo.playsInline = true;
  paceVideo.srcObject = pace;
  paceVideo.style.cssText = "position:fixed;left:0;top:0;width:160px;height:90px";
  document.body.appendChild(paceVideo);
  await paceVideo.play();
  let paceFrames = 0;
  const paceStart = performance.now();
  await new Promise((resolve) => {
    const step = () => {
      paceFrames++;
      if (performance.now() - paceStart >= 2000) resolve();
      else paceVideo.requestVideoFrameCallback(step);
    };
    paceVideo.requestVideoFrameCallback(step);
  });
  const areaFps = paceFrames / 2;
  pace.getVideoTracks().forEach((track) => track.stop());
  paceVideo.remove();

  async function sample(track) {
    const video = document.createElement("video");
    video.muted = true;
    video.playsInline = true;
    video.srcObject = new MediaStream([track]);
    video.style.cssText = "position:fixed;left:0;top:0;width:160px;height:90px";
    document.body.appendChild(video);
    await video.play();
    const canvas = document.createElement("canvas");
    const ctx = canvas.getContext("2d", { willReadFrequently: true });
    ctx.imageSmoothingEnabled = false;
    const deadline = performance.now() + 4000;
    let pixel = [0, 0, 0, 0];
    let width = 0;
    let height = 0;
    while (performance.now() < deadline) {
      if (video.requestVideoFrameCallback) {
        await new Promise((resolve) => video.requestVideoFrameCallback(() => resolve()));
      } else {
        await new Promise((resolve) => setTimeout(resolve, 50));
      }
      if (!video.videoWidth) continue;
      width = video.videoWidth;
      height = video.videoHeight;
      canvas.width = width;
      canvas.height = height;
      ctx.drawImage(video, 0, 0, width, height);
      const data = ctx.getImageData(Math.floor(width / 2), Math.floor(height / 2), 1, 1).data;
      pixel = [data[0], data[1], data[2], data[3]];
      if (pixel[0] + pixel[1] + pixel[2] > 40) break;
    }
    const settings = track.getSettings();
    video.pause();
    video.srcObject = null;
    video.remove();
    return {
      pixel,
      width,
      height,
      settings: { width: settings.width, height: settings.height },
    };
  }

  async function waitEnded(track) {
    if (track.readyState === "ended") return;
    await new Promise((resolve) => {
      const timer = setTimeout(resolve, 1500);
      track.addEventListener("ended", () => {
        clearTimeout(timer);
        resolve();
      }, { once: true });
    });
  }

  const whiteRect = { x: 160, y: 90, width: 80, height: 40 };
  const whiteStream = await cropStream(input, whiteRect, { fps: 15 });
  const whiteTrack = whiteStream.getVideoTracks()[0];
  const white = await sample(whiteTrack);
  white.audioSame = whiteStream.getAudioTracks()[0] === audio;
  whiteTrack.stop();
  const audioLiveAfterOutputStop = audio.readyState === "live";

  const redStream = await cropStream(input, { x: 0, y: 0, width: 81, height: 41 }, { fps: 15 });
  const redTrack = redStream.getVideoTracks()[0];
  const red = await sample(redTrack);
  sourceVideo.stop();
  await waitEnded(redTrack);
  const outputEnded = redTrack.readyState === "ended";
  const audioLiveAfterSourceEnd = audio.readyState === "live";

  clearInterval(patternTimer);
  pattern.remove();
  osc.stop();
  await audioCtx.close();

  function fire(target, type, clientX, clientY) {
    target.dispatchEvent(new PointerEvent(type, {
      bubbles: true,
      cancelable: true,
      clientX,
      clientY,
      button: 0,
      buttons: type === "pointerup" ? 0 : 1,
      pointerId: 1,
      pointerType: "mouse",
    }));
  }

  function clientPoint(overlay, cssX, cssY) {
    const bounds = overlay.getBoundingClientRect();
    return { x: bounds.left + cssX, y: bounds.top + cssY };
  }

  async function preview(width, height, cssWidth, cssHeight, fit) {
    const canvas = document.createElement("canvas");
    canvas.width = width;
    canvas.height = height;
    const ctx = canvas.getContext("2d");
    ctx.fillStyle = "#808080";
    ctx.fillRect(0, 0, width, height);
    const stream = canvas.captureStream(10);
    const video = document.createElement("video");
    video.muted = true;
    video.playsInline = true;
    video.srcObject = stream;
    video.style.cssText = `position:absolute;left:0;top:0;width:${cssWidth}px;height:${cssHeight}px;object-fit:${fit};border:0;margin:0;padding:0`;
    document.body.appendChild(video);
    await video.play();
    const deadline = performance.now() + 2000;
    while ((!video.videoWidth || video.clientWidth !== cssWidth) && performance.now() < deadline) {
      await new Promise((resolve) => requestAnimationFrame(resolve));
    }
    return { video, stream };
  }

  const filled = await preview(320, 180, 160, 90, "fill");
  const picker = attachAreaPicker(filled.video);
  const overlay = document.querySelector(".sb-area-root");
  let start = clientPoint(overlay, 20, 10);
  let end = clientPoint(overlay, 60, 30);
  fire(overlay, "pointerdown", start.x, start.y);
  fire(overlay, "pointermove", end.x, end.y);
  fire(overlay, "pointerup", end.x, end.y);
  const pickerFill = picker.rect();

  const east = overlay.querySelector('[data-handle="e"]');
  start = clientPoint(overlay, 60, 20);
  end = clientPoint(overlay, 80, 20);
  fire(east, "pointerdown", start.x, start.y);
  fire(overlay, "pointermove", end.x, end.y);
  fire(overlay, "pointerup", end.x, end.y);
  const pickerResized = picker.rect();

  const selection = overlay.querySelector(".sb-area-sel");
  start = clientPoint(overlay, 50, 20);
  end = clientPoint(overlay, 60, 20);
  fire(selection, "pointerdown", start.x, start.y);
  fire(overlay, "pointermove", end.x, end.y);
  fire(overlay, "pointerup", end.x, end.y);
  const pickerMoved = picker.rect();

  overlay.querySelector(".sb-area-full").click();
  const pickerReset = picker.rect();
  picker.destroy();
  filled.video.remove();
  filled.stream.getTracks().forEach((track) => track.stop());

  const contained = await preview(320, 180, 200, 200, "contain");
  const containPicker = attachAreaPicker(contained.video);
  const containOverlay = document.querySelector(".sb-area-root");
  start = clientPoint(containOverlay, 40, 60);
  end = clientPoint(containOverlay, 120, 100);
  fire(containOverlay, "pointerdown", start.x, start.y);
  fire(containOverlay, "pointermove", end.x, end.y);
  fire(containOverlay, "pointerup", end.x, end.y);
  const pickerContain = containPicker.rect();
  containPicker.destroy();
  contained.video.remove();
  contained.stream.getTracks().forEach((track) => track.stop());

  let hiddenColors = 0;
  const hiddenDesc = Object.getOwnPropertyDescriptor(Document.prototype, "hidden");
  Object.defineProperty(Document.prototype, "hidden", {
    configurable: true,
    get() {
      return true;
    },
  });
  try {
    if (!document.hidden) throw new Error("could not mark the document hidden");
    const canvas = document.createElement("canvas");
    canvas.width = 32;
    canvas.height = 32;
    const ctx = canvas.getContext("2d", { alpha: false });
    let n = 0;
    const paint = () => {
      n = (n + 40) % 256;
      ctx.fillStyle = "rgb(" + n + ",0,0)";
      ctx.fillRect(0, 0, 32, 32);
    };
    paint();
    const stream = canvas.captureStream(30);
    const timer = setInterval(paint, 30);
    const changing = new MediaStream([stream.getVideoTracks()[0]]);
    const cropped = await cropStream(changing, null, { fps: 30 });
    const video = document.createElement("video");
    video.muted = true;
    video.playsInline = true;
    video.srcObject = cropped;
    video.style.cssText = "position:fixed;left:0;top:0;width:32px;height:32px";
    document.body.appendChild(video);
    await video.play();
    const sample = document.createElement("canvas");
    sample.width = 32;
    sample.height = 32;
    const sctx = sample.getContext("2d", { willReadFrequently: true });
    const colors = new Set();
    const start = performance.now();
    while (performance.now() - start < 1000) {
      await Promise.race([
        new Promise((resolve) => {
          if (video.requestVideoFrameCallback) video.requestVideoFrameCallback(() => resolve());
          else setTimeout(resolve, 50);
        }),
        new Promise((resolve) => setTimeout(resolve, 100)),
      ]);
      if (video.videoWidth >= 2) {
        sctx.drawImage(video, 0, 0);
        colors.add(sctx.getImageData(16, 16, 1, 1).data[0]);
      }
    }
    hiddenColors = colors.size;
    clearInterval(timer);
    cropped.getTracks().forEach((track) => track.stop());
    stream.getTracks().forEach((track) => track.stop());
    video.remove();
  } finally {
    if (hiddenDesc) Object.defineProperty(Document.prototype, "hidden", hiddenDesc);
  }

  return {
    areaFps,
    hiddenColors,
    white,
    red,
    audioLiveAfterOutputStop,
    outputEnded,
    audioLiveAfterSourceEnd,
    pickerFill,
    pickerResized,
    pickerMoved,
    pickerReset,
    pickerContain,
  };
}
