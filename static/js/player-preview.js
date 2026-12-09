import { byId, encodePath } from "./utils.js";
import { state } from "./state.js";

const MAX_CACHED_FRAMES = 60;
const STORYBOARD_POLL_MS = 2500;
const MAX_STORYBOARD_POLLS = 25;
const HOVER_DEBOUNCE_MS = 85;

let activeEpisodeId = null;
let storyboard = null;
let spriteLoaded = false;
let previewDisabled = false;
let previewMode = "hidden"; // "hidden" | "sprite" | "image"
let lastTileIdx = -1;
let lastFallbackUrl = null;

let storyboardPollTimer = null;
let storyboardPollCount = 0;
let storyboardFetchController = null;
let spritePreloader = null;

let hoverDebounceTimer = null;
let previewFetchController = null;
let pendingBucket = null;
let lastHoverSec = null;

let dom = null;
const frameCache = new Map();

function getDom() {
  if (!dom) {
    dom = {
      frame: byId("seekPreviewFrame"),
      sprite: byId("seekPreviewSprite"),
      img: byId("seekPreviewImg"),
    };
  }
  return dom;
}

function revokeFrameCache() {
  for (const url of frameCache.values()) {
    URL.revokeObjectURL(url);
  }
  frameCache.clear();
}

function cacheFrame(bucket, objectUrl) {
  if (frameCache.has(bucket)) {
    const prev = frameCache.get(bucket);
    if (prev !== objectUrl) URL.revokeObjectURL(prev);
    frameCache.delete(bucket);
  }
  while (frameCache.size >= MAX_CACHED_FRAMES) {
    const oldestKey = frameCache.keys().next().value;
    const oldestUrl = frameCache.get(oldestKey);
    if (oldestUrl) URL.revokeObjectURL(oldestUrl);
    frameCache.delete(oldestKey);
  }
  frameCache.set(bucket, objectUrl);
}

function stopStoryboardPolling() {
  if (storyboardPollTimer) {
    clearTimeout(storyboardPollTimer);
    storyboardPollTimer = null;
  }
  if (storyboardFetchController) {
    storyboardFetchController.abort();
    storyboardFetchController = null;
  }
}

function cancelSpritePreloader() {
  if (spritePreloader) {
    spritePreloader.onload = null;
    spritePreloader.src = "";
    spritePreloader = null;
  }
}

function cancelHoverDebounce() {
  if (hoverDebounceTimer) {
    clearTimeout(hoverDebounceTimer);
    hoverDebounceTimer = null;
  }
  pendingBucket = null;
}

function abortPreviewFetch() {
  if (previewFetchController) {
    previewFetchController.abort();
    previewFetchController = null;
  }
}

function hidePreviewFrame() {
  if (previewMode === "hidden") return;
  previewMode = "hidden";
  lastTileIdx = -1;
  lastFallbackUrl = null;
  const { frame, sprite, img } = getDom();
  frame?.classList.add("hidden");
  sprite?.classList.add("hidden");
  img?.classList.add("hidden");
}

function showSpriteFrame(sb, hoverSec) {
  const { interval, frameCount, cols, frameW, frameH } = sb;
  const idx = Math.max(0, Math.min(frameCount - 1, Math.floor(hoverSec / interval)));
  if (previewMode === "sprite" && idx === lastTileIdx) return;

  const { frame, sprite, img } = getDom();
  if (!frame || !sprite || !img) return;

  if (previewMode !== "sprite") {
    frame.style.width = `${frameW}px`;
    frame.style.height = `${frameH}px`;
    sprite.classList.remove("hidden");
    img.classList.add("hidden");
    frame.classList.remove("hidden");
    previewMode = "sprite";
    lastFallbackUrl = null;
  }
  const col = idx % cols;
  const row = Math.floor(idx / cols);
  sprite.style.backgroundPosition = `${-col * frameW}px ${-row * frameH}px`;
  lastTileIdx = idx;
}

function showFallbackImage(objectUrl) {
  if (previewMode === "image" && objectUrl === lastFallbackUrl) return;
  const { frame, sprite, img } = getDom();
  if (!frame || !sprite || !img) return;

  if (previewMode !== "image") {
    frame.style.width = "";
    frame.style.height = "";
    img.classList.remove("hidden");
    sprite.classList.add("hidden");
    frame.classList.remove("hidden");
    previewMode = "image";
    lastTileIdx = -1;
  }
  if (objectUrl !== lastFallbackUrl) {
    img.src = objectUrl;
    lastFallbackUrl = objectUrl;
  }
}

async function fetchStoryboard(episode, durationSec) {
  if (!episode || activeEpisodeId !== episode.id) return;

  if (storyboardFetchController) {
    storyboardFetchController.abort();
  }
  storyboardFetchController = new AbortController();
  const { signal } = storyboardFetchController;

  const dur = Number.isFinite(durationSec) && durationSec > 0 ? durationSec : 0;
  const url = `/api/episodes/${encodePath(episode.id)}/storyboard?duration=${encodeURIComponent(dur)}`;

  let data;
  try {
    const res = await fetch(url, { credentials: "same-origin", signal });
    if (!res.ok) return;
    data = await res.json();
  } catch {
    return;
  }

  if (activeEpisodeId !== episode.id || !data) return;

  if (data.ready && data.image_url) {
    cancelSpritePreloader();
    const imgUrl = data.image_url;
    const preloader = new Image();
    spritePreloader = preloader;
    preloader.onload = () => {
      if (spritePreloader === preloader) spritePreloader = null;
      if (activeEpisodeId !== episode.id) return;
      const { sprite } = getDom();
      if (!sprite) return;

      const cols = Math.max(1, Number(data.cols) || 1);
      const rows = Math.max(1, Number(data.rows) || 1);
      const frameW = Math.max(1, Number(data.width) || 160);
      const frameH = Math.max(1, Number(data.height) || 90);
      const interval = Math.max(0.1, Number(data.interval_sec) || 1);
      const frameCount = Math.max(1, Number(data.frame_count) || 1);

      storyboard = { interval, frameCount, cols, frameW, frameH };
      sprite.style.backgroundImage = `url("${imgUrl}")`;
      sprite.style.backgroundSize = `${cols * frameW}px ${rows * frameH}px`;
      spriteLoaded = true;
      cancelHoverDebounce();
      abortPreviewFetch();

      if (lastHoverSec !== null) {
        showSpriteFrame(storyboard, lastHoverSec);
      }
    };
    preloader.src = imgUrl;
    return;
  }

  if (data.generating && storyboardPollCount < MAX_STORYBOARD_POLLS) {
    storyboardPollCount += 1;
    storyboardPollTimer = setTimeout(() => {
      storyboardPollTimer = null;
      fetchStoryboard(episode, dur);
    }, STORYBOARD_POLL_MS);
  }
}

async function fetchOnDemandPreview(epId, bucket) {
  abortPreviewFetch();
  previewFetchController = new AbortController();
  const { signal } = previewFetchController;

  const url = `/api/episodes/${encodePath(epId)}/preview?t=${encodeURIComponent(bucket)}`;
  try {
    const res = await fetch(url, { credentials: "same-origin", signal });
    if (!res.ok) {
      if (res.status === 404 && !state.ffmpegAvailable && activeEpisodeId === epId) {
        previewDisabled = true;
        hidePreviewFrame();
      }
      return;
    }

    const blob = await res.blob();
    if (activeEpisodeId !== epId) return;

    const objectUrl = URL.createObjectURL(blob);
    cacheFrame(bucket, objectUrl);

    if (
      activeEpisodeId === epId &&
      state.currentEpisode?.id === epId &&
      lastHoverSec !== null &&
      !(storyboard && spriteLoaded)
    ) {
      showFallbackImage(objectUrl);
    }
  } catch {
    // Aborted or offline: fail silently without disturbing playback
  }
}

export function isStoryboardLoaded(episodeId) {
  return Boolean(episodeId && activeEpisodeId === episodeId && spriteLoaded);
}

export function resetPreviewForEpisode(episode, durationSec = 0) {
  const prevEpisodeId = activeEpisodeId;
  stopStoryboardPolling();
  cancelSpritePreloader();
  cancelHoverDebounce();
  abortPreviewFetch();

  if (!episode || episode.id !== prevEpisodeId) {
    revokeFrameCache();
    previewDisabled = false;
  }

  storyboard = null;
  spriteLoaded = false;
  storyboardPollCount = 0;
  lastHoverSec = null;

  const { frame, sprite, img } = getDom();
  if (frame) {
    frame.style.width = "";
    frame.style.height = "";
  }
  if (sprite) {
    sprite.style.backgroundImage = "";
    sprite.style.backgroundPosition = "";
    sprite.style.backgroundSize = "";
  }
  if (img) {
    img.removeAttribute("src");
  }
  hidePreviewFrame();

  activeEpisodeId = episode ? episode.id : null;
  if (!episode) return;

  fetchStoryboard(episode, durationSec);
}

export function updateHoverPreview(hoverSec, durationSec) {
  if (!state.currentEpisode || !Number.isFinite(hoverSec) || hoverSec < 0) {
    hidePreviewFrame();
    return;
  }

  lastHoverSec = hoverSec;

  if (storyboard && spriteLoaded) {
    cancelHoverDebounce();
    showSpriteFrame(storyboard, hoverSec);
    return;
  }

  if (previewDisabled) {
    hidePreviewFrame();
    return;
  }

  const epId = state.currentEpisode.id;
  const step = durationSec > 3600 ? 5 : 2;
  const bucket = Math.max(0, Math.round(hoverSec / step) * step);

  if (frameCache.has(bucket)) {
    const url = frameCache.get(bucket);
    frameCache.delete(bucket);
    frameCache.set(bucket, url);
    cancelHoverDebounce();
    abortPreviewFetch();
    showFallbackImage(url);
    return;
  }

  if (hoverDebounceTimer && pendingBucket === bucket) {
    return;
  }

  cancelHoverDebounce();
  pendingBucket = bucket;
  hoverDebounceTimer = setTimeout(() => {
    hoverDebounceTimer = null;
    pendingBucket = null;
    if (activeEpisodeId !== epId || previewDisabled || (storyboard && spriteLoaded)) {
      return;
    }
    fetchOnDemandPreview(epId, bucket);
  }, HOVER_DEBOUNCE_MS);
}

export function hideHoverPreview() {
  lastHoverSec = null;
  cancelHoverDebounce();
}

export function clearHoverPreview() {
  resetPreviewForEpisode(null);
}
