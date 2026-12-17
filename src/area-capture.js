/**
 * Area capture for the browser go-live page.
 *
 * Region Capture (CropTarget / cropTo) only works for a capture of the current
 * tab, so a shared screen, window, or other tab is cropped here instead. The
 * video track is drawn at its native resolution and canvas.captureStream
 * returns just the chosen rectangle. Width and height are forced to even
 * numbers because H264 rejects odd dimensions. There is no recording and no
 * transcoding: the result is a MediaStream the page can hand to a WHIP
 * RTCPeerConnection. A hidden tab throttles requestVideoFrameCallback, so the
 * crop then draws from a worker timer at the target frame rate and returns to
 * the video callback when the tab is visible.
 *
 * How that page should call this:
 *
 *   import { attachAreaPicker, cropStream } from "/area-capture.js";
 *
 *   const display = await navigator.mediaDevices.getDisplayMedia({
 *     video: true,
 *     audio: true,
 *   });
 *   const preview = document.querySelector("video");
 *   preview.srcObject = display;
 *   await preview.play();
 *   const picker = attachAreaPicker(preview);
 *   // Drag on the preview to choose a rectangle. picker.rect() is in source
 *   // pixels (not CSS pixels), or null for the whole frame. picker.reset()
 *   // clears the selection.
 *   const cropped = await cropStream(display, picker.rect(), { fps: 30 });
 *   for (const track of cropped.getTracks()) {
 *     peerConnection.addTrack(track, cropped);
 *   }
 *
 * Stop the cropped video tracks when the broadcast ends. Audio tracks on the
 * result are the display stream's own tracks, not copies.
 */

export function parseObjectPosition(value) {
  const parts = String(value || "")
    .trim()
    .toLowerCase()
    .split(/\s+/)
    .filter(Boolean);
  if (parts.length === 0) return { x: 0.5, y: 0.5 };
  if (parts.length === 1) {
    if (isVertical(parts[0])) return { x: 0.5, y: keywordOrPercent(parts[0]) };
    return { x: keywordOrPercent(parts[0]), y: 0.5 };
  }
  let horizontal = parts[0];
  let vertical = parts[1];
  if (isVertical(horizontal) || isHorizontal(vertical)) {
    const swap = horizontal;
    horizontal = vertical;
    vertical = swap;
  }
  return { x: keywordOrPercent(horizontal), y: keywordOrPercent(vertical) };
}

function isVertical(token) {
  return token === "top" || token === "bottom";
}

function isHorizontal(token) {
  return token === "left" || token === "right";
}

function keywordOrPercent(token) {
  if (token === "left" || token === "top") return 0;
  if (token === "right" || token === "bottom") return 1;
  if (token === "center") return 0.5;
  if (token.endsWith("%")) {
    const number = Number(token.slice(0, -1));
    if (Number.isFinite(number)) return number / 100;
  }
  return 0.5;
}

/**
 * The picture's box inside the preview element, in CSS pixels relative to the
 * element's padding edge. object-fit contain/cover letterbox and crop are
 * included. object-position defaults to center.
 */
export function contentBox(metrics) {
  const elementWidth = numberOrZero(metrics.clientWidth);
  const elementHeight = numberOrZero(metrics.clientHeight);
  const sourceWidth = numberOrZero(metrics.videoWidth);
  const sourceHeight = numberOrZero(metrics.videoHeight);
  const fit = metrics.objectFit || "fill";
  const position = metrics.objectPosition || { x: 0.5, y: 0.5 };
  const posX = numberOr(position.x, 0.5);
  const posY = numberOr(position.y, 0.5);
  if (!elementWidth || !elementHeight || !sourceWidth || !sourceHeight) {
    return { x: 0, y: 0, width: elementWidth, height: elementHeight };
  }
  if (fit !== "contain" && fit !== "cover" && fit !== "none" && fit !== "scale-down") {
    return { x: 0, y: 0, width: elementWidth, height: elementHeight };
  }
  const scaleX = elementWidth / sourceWidth;
  const scaleY = elementHeight / sourceHeight;
  let scale = 1;
  if (fit === "contain") scale = Math.min(scaleX, scaleY);
  else if (fit === "cover") scale = Math.max(scaleX, scaleY);
  else if (fit === "scale-down") scale = Math.min(1, scaleX, scaleY);
  const width = sourceWidth * scale;
  const height = sourceHeight * scale;
  return {
    x: (elementWidth - width) * posX,
    y: (elementHeight - height) * posY,
    width,
    height,
  };
}

/**
 * Map a rectangle drawn on the preview (CSS pixels, relative to the video
 * element's padding edge) into source pixels. Areas in the letterbox are
 * dropped. The result is not even-adjusted; pass it through evenSourceRect
 * before encoding.
 */
export function mapPreviewRect(previewRect, metrics) {
  const box = contentBox(metrics);
  const sourceWidth = numberOrZero(metrics.videoWidth);
  const sourceHeight = numberOrZero(metrics.videoHeight);
  if (!box.width || !box.height || !sourceWidth || !sourceHeight) {
    return { x: 0, y: 0, width: 0, height: 0 };
  }
  const left = numberOrZero(previewRect.x);
  const top = numberOrZero(previewRect.y);
  const right = left + numberOrZero(previewRect.width);
  const bottom = top + numberOrZero(previewRect.height);
  const x0 = Math.max(left, box.x);
  const y0 = Math.max(top, box.y);
  const x1 = Math.min(right, box.x + box.width);
  const y1 = Math.min(bottom, box.y + box.height);
  const scaleX = sourceWidth / box.width;
  const scaleY = sourceHeight / box.height;
  return {
    x: (x0 - box.x) * scaleX,
    y: (y0 - box.y) * scaleY,
    width: Math.max(0, x1 - x0) * scaleX,
    height: Math.max(0, y1 - y0) * scaleY,
  };
}

export function mapPreviewPoint(cssX, cssY, metrics) {
  const mapped = mapPreviewRect({ x: cssX, y: cssY, width: 0, height: 0 }, metrics);
  const maxX = numberOrZero(metrics.videoWidth);
  const maxY = numberOrZero(metrics.videoHeight);
  return {
    x: Math.min(maxX, Math.max(0, mapped.x)),
    y: Math.min(maxY, Math.max(0, mapped.y)),
  };
}

/** Inverse of mapPreviewRect for a rectangle already in source pixels. */
export function mapSourceRectToPreview(sourceRect, metrics) {
  const box = contentBox(metrics);
  const sourceWidth = numberOrZero(metrics.videoWidth);
  const sourceHeight = numberOrZero(metrics.videoHeight);
  if (!sourceWidth || !sourceHeight) return { x: 0, y: 0, width: 0, height: 0 };
  return {
    x: box.x + (numberOrZero(sourceRect.x) / sourceWidth) * box.width,
    y: box.y + (numberOrZero(sourceRect.y) / sourceHeight) * box.height,
    width: (numberOrZero(sourceRect.width) / sourceWidth) * box.width,
    height: (numberOrZero(sourceRect.height) / sourceHeight) * box.height,
  };
}

/**
 * Clamp a source-pixel rectangle into the frame and force an even width and
 * height. A null rect is the full frame. A region that misses the frame is
 * empty. A region thinner than 2 pixels is widened to 2 when the frame allows
 * it, shifting inward so it still fits.
 */
export function evenSourceRect(rect, srcW, srcH) {
  const sourceWidth = Math.max(0, Math.floor(numberOrZero(srcW)));
  const sourceHeight = Math.max(0, Math.floor(numberOrZero(srcH)));
  let x = 0;
  let y = 0;
  let width = sourceWidth;
  let height = sourceHeight;
  if (rect) {
    x = numberOrZero(rect.x);
    y = numberOrZero(rect.y);
    width = numberOrZero(rect.width);
    height = numberOrZero(rect.height);
  }
  if (width < 0) {
    x += width;
    width = -width;
  }
  if (height < 0) {
    y += height;
    height = -height;
  }
  const rawLeft = Math.round(x);
  const rawTop = Math.round(y);
  const rawRight = Math.round(x + width);
  const rawBottom = Math.round(y + height);
  if (rawRight <= 0 || rawBottom <= 0 || rawLeft >= sourceWidth || rawTop >= sourceHeight) {
    return { x: 0, y: 0, width: 0, height: 0 };
  }
  let left = clamp(rawLeft, 0, sourceWidth);
  let top = clamp(rawTop, 0, sourceHeight);
  const right = clamp(rawRight, 0, sourceWidth);
  const bottom = clamp(rawBottom, 0, sourceHeight);
  let evenWidth = right - left;
  let evenHeight = bottom - top;
  evenWidth -= evenWidth % 2;
  evenHeight -= evenHeight % 2;
  if (evenWidth < 2 && sourceWidth >= 2) {
    evenWidth = 2;
    if (left + evenWidth > sourceWidth) left = sourceWidth - evenWidth;
  }
  if (evenHeight < 2 && sourceHeight >= 2) {
    evenHeight = 2;
    if (top + evenHeight > sourceHeight) top = sourceHeight - evenHeight;
  }
  return { x: left, y: top, width: evenWidth, height: evenHeight };
}

/**
 * The same relative region after the shared source changes size. The output
 * canvas stays at the size of the original rect; this is only the sample
 * rectangle inside the new frame.
 */
export function regionForSourceSize(rect, baseWidth, baseHeight, nextWidth, nextHeight) {
  const baseW = Math.max(0, Math.floor(numberOrZero(baseWidth)));
  const baseH = Math.max(0, Math.floor(numberOrZero(baseHeight)));
  const nextW = Math.max(0, Math.floor(numberOrZero(nextWidth)));
  const nextH = Math.max(0, Math.floor(numberOrZero(nextHeight)));
  const fitted = evenSourceRect(rect, baseW, baseH);
  if (nextW === baseW && nextH === baseH) return fitted;
  if (!baseW || !baseH) return evenSourceRect(rect, nextW, nextH);
  return evenSourceRect(
    {
      x: (fitted.x / baseW) * nextW,
      y: (fitted.y / baseH) * nextH,
      width: (fitted.width / baseW) * nextW,
      height: (fitted.height / baseH) * nextH,
    },
    nextW,
    nextH,
  );
}

/** Which clock `cropStream` uses. Hidden tabs throttle video and animation frames. */
export function captureClock(hidden, hasVideoFrameCallback) {
  if (hidden) return "timer";
  if (hasVideoFrameCallback) return "video";
  return "raf";
}

/** Milliseconds between draws while the page is hidden. `fps` 0 uses 30. */
export function hiddenFrameDelayMs(fps) {
  const rate = fps > 0 ? fps : 30;
  return Math.max(1, Math.round(1000 / rate));
}

function startHiddenClock(intervalMs, onTick) {
  const interval = Math.max(1, Math.round(intervalMs));
  const script = "setInterval(function(){postMessage(0)}," + interval + ")";
  try {
    const blob = new Blob([script], { type: "application/javascript" });
    const url = URL.createObjectURL(blob);
    const worker = new Worker(url);
    worker.onmessage = function () {
      onTick();
    };
    return function () {
      worker.onmessage = null;
      worker.terminate();
      URL.revokeObjectURL(url);
    };
  } catch {
    const id = setInterval(onTick, interval);
    return function () {
      clearInterval(id);
    };
  }
}

/**
 * Crop `displayStream` to `rect` (source pixels; null is the full frame) and
 * return a MediaStream. The video track is canvas.captureStream at `options.fps`
 * (default 30). Audio tracks from the display stream are attached as-is.
 * If the source resolution changes, the same fraction of the picture is
 * sampled into the original output size. When the source video track ends,
 * the cropped video track is stopped.
 */
export async function cropStream(displayStream, rect, options) {
  if (!displayStream || typeof displayStream.getVideoTracks !== "function") {
    throw new Error("cropStream: displayStream must be a MediaStream");
  }
  const sourceTrack = displayStream.getVideoTracks()[0];
  if (!sourceTrack) throw new Error("cropStream: display stream has no video track");
  if (sourceTrack.readyState === "ended") throw new Error("cropStream: video track ended");
  const fps = resolveFps(options);
  const snapshot = rect
    ? { x: numberOrZero(rect.x), y: numberOrZero(rect.y), width: numberOrZero(rect.width), height: numberOrZero(rect.height) }
    : null;

  const video = document.createElement("video");
  video.muted = true;
  video.playsInline = true;
  video.autoplay = true;
  video.srcObject = new MediaStream([sourceTrack]);
  // Kept in the document so Chrome actually produces frames. Off-screen, not display:none.
  if (!document.body) throw new Error("cropStream: document is not ready");
  video.style.cssText = "position:fixed;left:-10000px;top:0;opacity:0.02;pointer-events:none";
  document.body.appendChild(video);
  try {
    await Promise.race([
      video.play(),
      rejectAfter(5000, "cropStream: video.play() timed out"),
    ]);
    await waitForSize(video, sourceTrack);
  } catch (err) {
    releaseVideo(video);
    throw err;
  }

  const baseW = video.videoWidth;
  const baseH = video.videoHeight;
  video.style.width = baseW + "px";
  video.style.height = baseH + "px";
  const fitted = evenSourceRect(snapshot, baseW, baseH);
  if (fitted.width < 2 || fitted.height < 2) {
    releaseVideo(video);
    throw new Error("cropStream: region is empty");
  }

  const canvas = document.createElement("canvas");
  canvas.width = fitted.width;
  canvas.height = fitted.height;
  const ctx = canvas.getContext("2d", { alpha: false });
  if (!ctx) {
    releaseVideo(video);
    throw new Error("cropStream: canvas is unavailable");
  }
  const draw = () => {
    const sw = video.videoWidth;
    const sh = video.videoHeight;
    if (sw < 2 || sh < 2 || video.readyState < 2) return;
    const src = regionForSourceSize(snapshot, baseW, baseH, sw, sh);
    if (src.width < 2 || src.height < 2) return;
    // 1:1 crops stay crisp. A resized source is scaled into the original output size.
    ctx.imageSmoothingEnabled = src.width !== canvas.width || src.height !== canvas.height;
    ctx.drawImage(video, src.x, src.y, src.width, src.height, 0, 0, canvas.width, canvas.height);
  };
  draw();

  const output = canvas.captureStream(fps);
  const audios = displayStream.getAudioTracks();
  for (let i = 0; i < audios.length; i++) output.addTrack(audios[i]);

  let stopped = false;
  let frameId = 0;
  let frameKind = "";
  let stopTimer = null;
  let arm = () => {};
  const clearPending = () => {
    if (stopTimer) {
      stopTimer();
      stopTimer = null;
    }
    if (frameKind === "video" && typeof video.cancelVideoFrameCallback === "function") {
      video.cancelVideoFrameCallback(frameId);
    } else if (frameKind === "raf") {
      cancelAnimationFrame(frameId);
    }
    frameKind = "";
    frameId = 0;
  };
  const onVisibility = () => {
    if (!stopped) arm();
  };
  const stopOutput = () => {
    if (stopped) return;
    stopped = true;
    document.removeEventListener("visibilitychange", onVisibility);
    clearPending();
    sourceTrack.removeEventListener("ended", stopOutput);
    const produced = output.getVideoTracks();
    for (let i = 0; i < produced.length; i++) {
      produced[i].removeEventListener("ended", stopOutput);
      if (produced[i].readyState !== "ended") produced[i].stop();
    }
    releaseVideo(video);
  };
  // Canvas capture tracks set readyState to "ended" without firing the event,
  // so the draw loop watches both. getDisplayMedia does fire "ended".
  const outputIsEnded = () => {
    if (sourceTrack.readyState === "ended") return true;
    const produced = output.getVideoTracks();
    for (let i = 0; i < produced.length; i++) {
      if (produced[i].readyState === "ended") return true;
    }
    return false;
  };
  arm = () => {
    if (stopped) return;
    clearPending();
    const mode = captureClock(
      typeof document !== "undefined" && document.hidden,
      typeof video.requestVideoFrameCallback === "function",
    );
    if (mode === "timer") {
      frameKind = "timer";
      stopTimer = startHiddenClock(hiddenFrameDelayMs(fps), () => {
        if (stopped || !document.hidden) return;
        if (outputIsEnded()) {
          stopOutput();
          return;
        }
        draw();
      });
      return;
    }
    const next = () => {
      if (stopped) return;
      if (outputIsEnded()) {
        stopOutput();
        return;
      }
      draw();
      arm();
    };
    if (mode === "video") {
      frameKind = "video";
      frameId = video.requestVideoFrameCallback(next);
      return;
    }
    frameKind = "raf";
    frameId = requestAnimationFrame(next);
  };
  arm();
  document.addEventListener("visibilitychange", onVisibility);
  sourceTrack.addEventListener("ended", stopOutput);
  const produced = output.getVideoTracks();
  for (let i = 0; i < produced.length; i++) produced[i].addEventListener("ended", stopOutput);
  return output;
}

function resolveFps(options) {
  if (!options || options.fps == null) return 30;
  const fps = Number(options.fps);
  if (!Number.isFinite(fps) || fps < 0) throw new Error("cropStream: fps must be a non-negative number");
  return fps;
}

function waitForSize(video, track) {
  if (video.videoWidth >= 2 && video.videoHeight >= 2) return Promise.resolve();
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => finish(new Error("cropStream: timed out waiting for a video frame")), 5000);
    const check = () => {
      if (video.videoWidth >= 2 && video.videoHeight >= 2) finish(null);
    };
    const onEnd = () => finish(new Error("cropStream: video track ended"));
    function finish(err) {
      clearTimeout(timer);
      video.removeEventListener("resize", check);
      video.removeEventListener("loadeddata", check);
      track.removeEventListener("ended", onEnd);
      if (err) reject(err);
      else resolve();
    }
    video.addEventListener("resize", check);
    video.addEventListener("loadeddata", check);
    track.addEventListener("ended", onEnd);
    check();
  });
}

function releaseVideo(video) {
  video.pause();
  video.srcObject = null;
  video.remove();
}

function rejectAfter(ms, message) {
  return new Promise((_, reject) => {
    setTimeout(() => reject(new Error(message)), ms);
  });
}

/**
 * Overlay a drag-rectangle on `preview`. `rect()` returns the selection in
 * source pixels, or null for the full frame. `reset()` clears it. `destroy()`
 * removes the overlay. `onChange` runs when the selection is committed.
 */
export function attachAreaPicker(preview, options) {
  if (typeof HTMLVideoElement === "undefined" || !(preview instanceof HTMLVideoElement)) {
    throw new Error("attachAreaPicker: preview must be a video element");
  }
  if (!document.body) throw new Error("attachAreaPicker: document is not ready");
  const onChange = options && typeof options.onChange === "function" ? options.onChange : () => {};
  ensureStyle();

  const overlay = document.createElement("div");
  overlay.className = "sb-area-root";
  overlay.setAttribute("aria-label", "Crop area");
  const selection = document.createElement("div");
  selection.className = "sb-area-sel";
  const handles = ["nw", "n", "ne", "e", "se", "s", "sw", "w"];
  for (let i = 0; i < handles.length; i++) {
    const handle = document.createElement("div");
    handle.className = "sb-area-handle";
    handle.dataset.handle = handles[i];
    handle.style.left = handleLeft(handles[i]);
    handle.style.top = handleTop(handles[i]);
    handle.style.cursor = handleCursor(handles[i]);
    selection.appendChild(handle);
  }
  const button = document.createElement("button");
  button.type = "button";
  button.className = "sb-btn sb-btn-secondary sb-btn-sm sb-area-full";
  button.textContent = "Full frame";
  overlay.append(selection, button);
  document.body.appendChild(overlay);

  let committed = null;
  let current = null;
  let drag = null;

  const place = () => {
    const bounds = preview.getBoundingClientRect();
    const style = getComputedStyle(preview);
    const borderLeft = parseFloat(style.borderLeftWidth) || 0;
    const borderTop = parseFloat(style.borderTopWidth) || 0;
    overlay.style.left = bounds.left + borderLeft + "px";
    overlay.style.top = bounds.top + borderTop + "px";
    overlay.style.width = preview.clientWidth + "px";
    overlay.style.height = preview.clientHeight + "px";
    render();
  };

  const render = () => {
    const metrics = readMetrics(preview);
    const shown = current || evenSourceRect(null, metrics.videoWidth, metrics.videoHeight);
    const css = mapSourceRectToPreview(shown, metrics);
    selection.style.display = metrics.videoWidth >= 2 ? "block" : "none";
    selection.style.left = css.x + "px";
    selection.style.top = css.y + "px";
    selection.style.width = Math.max(0, css.width) + "px";
    selection.style.height = Math.max(0, css.height) + "px";
    button.disabled = current == null;
  };

  const apply = (rect, metrics, notify) => {
    const full = evenSourceRect(null, metrics.videoWidth, metrics.videoHeight);
    const next = rect && rect.width >= 2 && rect.height >= 2 && !sameRect(rect, full) ? rect : null;
    const changed = !sameRect(committed, next);
    committed = next;
    current = next;
    render();
    if (notify && changed) onChange(current);
  };

  const onDown = (ev) => {
    if (ev.button !== 0) return;
    if (ev.target.closest && ev.target.closest("button")) return;
    const metrics = readMetrics(preview);
    if (metrics.videoWidth < 2 || metrics.videoHeight < 2) return;
    ev.preventDefault();
    const point = pointFromEvent(ev, metrics);
    const handle = ev.target.dataset ? ev.target.dataset.handle || "" : "";
    const onSelection = ev.target.closest && ev.target.closest(".sb-area-sel");
    let mode = "new";
    let startRect = null;
    if (handle) {
      mode = "resize";
      startRect = current || evenSourceRect(null, metrics.videoWidth, metrics.videoHeight);
    } else if (onSelection && current) {
      mode = "move";
      startRect = {
        x: current.x,
        y: current.y,
        width: current.width,
        height: current.height,
      };
    }
    drag = { mode, handle, startPoint: point, startRect, origin: current };
    try {
      overlay.setPointerCapture(ev.pointerId);
    } catch (err) {
      // Untrusted events (tests) have no active pointer to capture.
    }
  };

  const onMove = (ev) => {
    if (!drag) return;
    const metrics = readMetrics(preview);
    const point = pointFromEvent(ev, metrics);
    if (drag.mode === "move") {
      current = moveRect(drag.startRect, drag.startPoint, point, metrics);
      render();
      return;
    }
    if (drag.mode === "resize") {
      current = resizeRect(drag.handle, drag.startRect, point, metrics);
      const full = evenSourceRect(null, metrics.videoWidth, metrics.videoHeight);
      if (sameRect(current, full)) current = null;
      render();
      return;
    }
    const raw = rectBetween(drag.startPoint, point);
    if (raw.width < 1 && raw.height < 1) return;
    current = raw;
    render();
  };

  const onUp = (ev) => {
    if (!drag) return;
    const finished = drag;
    drag = null;
    const metrics = readMetrics(preview);
    const point = pointFromEvent(ev, metrics);
    if (finished.mode === "new") {
      const raw = rectBetween(finished.startPoint, point);
      if (raw.width < 2 && raw.height < 2) {
        current = finished.origin;
        render();
        return;
      }
      apply(evenSourceRect(raw, metrics.videoWidth, metrics.videoHeight), metrics, true);
      return;
    }
    if (finished.mode === "move") {
      apply(moveRect(finished.startRect, finished.startPoint, point, metrics), metrics, true);
      return;
    }
    apply(resizeRect(finished.handle, finished.startRect, point, metrics), metrics, true);
  };

  const onPreviewResize = () => {
    if (current && preview.videoWidth >= 2 && preview.videoHeight >= 2) {
      apply(evenSourceRect(current, preview.videoWidth, preview.videoHeight), readMetrics(preview), true);
      return;
    }
    place();
  };

  button.addEventListener("click", (ev) => {
    ev.preventDefault();
    ev.stopPropagation();
    reset();
  });
  overlay.addEventListener("pointerdown", onDown);
  overlay.addEventListener("pointermove", onMove);
  overlay.addEventListener("pointerup", onUp);
  overlay.addEventListener("pointercancel", onUp);
  window.addEventListener("scroll", place, true);
  window.addEventListener("resize", place);
  preview.addEventListener("resize", onPreviewResize);
  const observer = new ResizeObserver(place);
  observer.observe(preview);
  place();

  function reset() {
    if (drag) return;
    apply(null, readMetrics(preview), true);
  }

  function destroy() {
    observer.disconnect();
    window.removeEventListener("scroll", place, true);
    window.removeEventListener("resize", place);
    preview.removeEventListener("resize", onPreviewResize);
    overlay.remove();
  }

  return {
    rect() {
      return current ? { x: current.x, y: current.y, width: current.width, height: current.height } : null;
    },
    reset,
    destroy,
  };
}

function readMetrics(video) {
  const style = getComputedStyle(video);
  return {
    clientWidth: video.clientWidth,
    clientHeight: video.clientHeight,
    videoWidth: video.videoWidth,
    videoHeight: video.videoHeight,
    objectFit: style.objectFit || "fill",
    objectPosition: parseObjectPosition(style.objectPosition),
  };
}

function pointFromEvent(ev, metrics) {
  const bounds = ev.currentTarget.getBoundingClientRect();
  return mapPreviewPoint(ev.clientX - bounds.left, ev.clientY - bounds.top, metrics);
}

function rectBetween(a, b) {
  return {
    x: Math.min(a.x, b.x),
    y: Math.min(a.y, b.y),
    width: Math.abs(b.x - a.x),
    height: Math.abs(b.y - a.y),
  };
}

function moveRect(start, anchor, point, metrics) {
  let x = Math.round(start.x + (point.x - anchor.x));
  let y = Math.round(start.y + (point.y - anchor.y));
  const maxX = Math.max(0, metrics.videoWidth - start.width);
  const maxY = Math.max(0, metrics.videoHeight - start.height);
  x = clamp(x, 0, maxX);
  y = clamp(y, 0, maxY);
  return { x, y, width: start.width, height: start.height };
}

function resizeRect(handle, start, point, metrics) {
  let left = start.x;
  let top = start.y;
  let right = start.x + start.width;
  let bottom = start.y + start.height;
  if (handle.indexOf("w") !== -1) left = point.x;
  if (handle.indexOf("e") !== -1) right = point.x;
  if (handle.indexOf("n") !== -1) top = point.y;
  if (handle.indexOf("s") !== -1) bottom = point.y;
  if (right < left) {
    const swap = left;
    left = right;
    right = swap;
  }
  if (bottom < top) {
    const swap = top;
    top = bottom;
    bottom = swap;
  }
  return evenSourceRect(
    { x: left, y: top, width: right - left, height: bottom - top },
    metrics.videoWidth,
    metrics.videoHeight,
  );
}

function sameRect(a, b) {
  if (a == null || b == null) return a == null && b == null;
  return a.x === b.x && a.y === b.y && a.width === b.width && a.height === b.height;
}

function handleLeft(name) {
  if (name.indexOf("w") !== -1) return "0%";
  if (name.indexOf("e") !== -1) return "100%";
  return "50%";
}

function handleTop(name) {
  if (name.indexOf("n") !== -1) return "0%";
  if (name.indexOf("s") !== -1) return "100%";
  return "50%";
}

function handleCursor(name) {
  if (name === "n" || name === "s") return "ns-resize";
  if (name === "e" || name === "w") return "ew-resize";
  if (name === "ne" || name === "sw") return "nesw-resize";
  return "nwse-resize";
}

function ensureStyle() {
  if (document.getElementById("sb-area-picker-style")) return;
  const style = document.createElement("style");
  style.id = "sb-area-picker-style";
  style.textContent = [
    ".sb-area-root{position:fixed;z-index:30;box-sizing:border-box;overflow:hidden;touch-action:none;user-select:none;cursor:crosshair}",
    ".sb-area-root *{box-sizing:border-box}",
    ".sb-area-sel{position:absolute;z-index:1;border:1px solid var(--text,#fff);outline:1px solid var(--bg,#111);box-shadow:0 0 0 9999px rgba(0,0,0,.45);touch-action:none}",
    ".sb-area-handle{position:absolute;width:12px;height:12px;background:var(--text,#fff);border:1px solid var(--bg,#111);transform:translate(-50%,-50%);touch-action:none}",
    ".sb-area-full{position:absolute;z-index:2;top:6px;left:6px}",
  ].join("");
  document.head.appendChild(style);
}

function numberOrZero(value) {
  const number = Number(value);
  return Number.isFinite(number) ? number : 0;
}

function numberOr(value, fallback) {
  const number = Number(value);
  return Number.isFinite(number) ? number : fallback;
}

function clamp(value, min, max) {
  if (value < min) return min;
  if (value > max) return max;
  return value;
}
