import assert from "node:assert/strict";
import test from "node:test";
import {
  captureClock,
  contentBox,
  evenSourceRect,
  hiddenFrameDelayMs,
  mapPreviewPoint,
  mapPreviewRect,
  mapSourceRectToPreview,
  parseObjectPosition,
  regionForSourceSize,
} from "../src/area-capture.js";

test("object-position keywords and percentages", () => {
  assert.deepEqual(parseObjectPosition(""), { x: 0.5, y: 0.5 });
  assert.deepEqual(parseObjectPosition("center"), { x: 0.5, y: 0.5 });
  assert.deepEqual(parseObjectPosition("left top"), { x: 0, y: 0 });
  assert.deepEqual(parseObjectPosition("top left"), { x: 0, y: 0 });
  assert.deepEqual(parseObjectPosition("right"), { x: 1, y: 0.5 });
  assert.deepEqual(parseObjectPosition("bottom"), { x: 0.5, y: 1 });
  assert.deepEqual(parseObjectPosition("center right"), { x: 1, y: 0.5 });
  assert.deepEqual(parseObjectPosition("25% 75%"), { x: 0.25, y: 0.75 });
  assert.deepEqual(parseObjectPosition("50%"), { x: 0.5, y: 0.5 });
});

test("fill maps CSS pixels onto source pixels", () => {
  const metrics = {
    clientWidth: 100,
    clientHeight: 50,
    videoWidth: 200,
    videoHeight: 100,
    objectFit: "fill",
  };
  assert.deepEqual(contentBox(metrics), { x: 0, y: 0, width: 100, height: 50 });
  assert.deepEqual(mapPreviewRect({ x: 10, y: 5, width: 20, height: 10 }, metrics), {
    x: 20,
    y: 10,
    width: 40,
    height: 20,
  });
  const source = { x: 10, y: 5, width: 20, height: 10 };
  assert.deepEqual(mapPreviewRect(mapSourceRectToPreview(source, metrics), metrics), source);
});

test("contain drops the letterbox and cover maps the visible crop", () => {
  const contain = {
    clientWidth: 200,
    clientHeight: 200,
    videoWidth: 100,
    videoHeight: 50,
    objectFit: "contain",
  };
  assert.deepEqual(contentBox(contain), { x: 0, y: 50, width: 200, height: 100 });
  assert.deepEqual(mapPreviewRect({ x: 0, y: 50, width: 200, height: 100 }, contain), {
    x: 0,
    y: 0,
    width: 100,
    height: 50,
  });
  assert.deepEqual(mapPreviewRect({ x: 0, y: 0, width: 200, height: 40 }, contain), {
    x: 0,
    y: 0,
    width: 100,
    height: 0,
  });
  assert.deepEqual(mapPreviewRect({ x: 0, y: 40, width: 100, height: 40 }, contain), {
    x: 0,
    y: 0,
    width: 50,
    height: 15,
  });
  assert.deepEqual(mapPreviewPoint(100, 10, contain), { x: 50, y: 0 });
  assert.deepEqual(mapPreviewPoint(100, 100, contain), { x: 50, y: 25 });

  const pinned = { ...contain, objectPosition: { x: 0, y: 0 } };
  assert.deepEqual(contentBox(pinned), { x: 0, y: 0, width: 200, height: 100 });
  assert.deepEqual(mapPreviewRect({ x: 0, y: 0, width: 200, height: 100 }, pinned), {
    x: 0,
    y: 0,
    width: 100,
    height: 50,
  });

  const cover = {
    clientWidth: 100,
    clientHeight: 100,
    videoWidth: 200,
    videoHeight: 100,
    objectFit: "cover",
  };
  assert.deepEqual(mapPreviewRect({ x: 0, y: 0, width: 100, height: 100 }, cover), {
    x: 50,
    y: 0,
    width: 100,
    height: 100,
  });

  const scaleDown = {
    clientWidth: 200,
    clientHeight: 200,
    videoWidth: 100,
    videoHeight: 50,
    objectFit: "scale-down",
  };
  assert.deepEqual(contentBox(scaleDown), { x: 50, y: 75, width: 100, height: 50 });
  assert.deepEqual(mapPreviewRect({ x: 50, y: 75, width: 100, height: 50 }, scaleDown), {
    x: 0,
    y: 0,
    width: 100,
    height: 50,
  });
});

test("evenSourceRect clamps and forces even dimensions", () => {
  assert.deepEqual(evenSourceRect(null, 1920, 1080), { x: 0, y: 0, width: 1920, height: 1080 });
  assert.deepEqual(evenSourceRect(null, 641, 361), { x: 0, y: 0, width: 640, height: 360 });
  assert.deepEqual(evenSourceRect({ x: 10, y: 20, width: 80, height: 40 }, 200, 200), {
    x: 10,
    y: 20,
    width: 80,
    height: 40,
  });
  assert.deepEqual(evenSourceRect({ x: 1, y: 1, width: 101, height: 51 }, 400, 400), {
    x: 1,
    y: 1,
    width: 100,
    height: 50,
  });
  assert.deepEqual(evenSourceRect({ x: 399, y: 10, width: 50, height: 20 }, 400, 400), {
    x: 398,
    y: 10,
    width: 2,
    height: 20,
  });
  assert.deepEqual(evenSourceRect({ x: 500, y: 0, width: 10, height: 10 }, 400, 400), {
    x: 0,
    y: 0,
    width: 0,
    height: 0,
  });
  assert.deepEqual(evenSourceRect({ x: 50, y: 10, width: -20, height: 10 }, 400, 400), {
    x: 30,
    y: 10,
    width: 20,
    height: 10,
  });
});

test("regionForSourceSize keeps the same fraction when the source resizes", () => {
  const rect = { x: 160, y: 90, width: 80, height: 40 };
  assert.deepEqual(regionForSourceSize(rect, 320, 180, 320, 180), rect);
  assert.deepEqual(regionForSourceSize(rect, 320, 180, 640, 360), {
    x: 320,
    y: 180,
    width: 160,
    height: 80,
  });
  assert.deepEqual(regionForSourceSize(null, 320, 180, 641, 361), {
    x: 0,
    y: 0,
    width: 640,
    height: 360,
  });
});

test("a hidden tab uses a timer at the target frame interval", () => {
  assert.equal(captureClock(true, true), "timer");
  assert.equal(captureClock(true, false), "timer");
  assert.equal(captureClock(false, true), "video");
  assert.equal(captureClock(false, false), "raf");
  assert.equal(hiddenFrameDelayMs(30), 33);
  assert.equal(hiddenFrameDelayMs(15), 67);
  assert.equal(hiddenFrameDelayMs(0), 33);
  assert.equal(hiddenFrameDelayMs(1), 1000);
});
