import { byId, encodePath } from "./utils.js";
import { state } from "./state.js";

const MAX_CACHED_FRAMES = 60;
const STORYBOARD_POLL_MS = 1000;
const MAX_STORYBOARD_POLLS = 60;
const VIDEO_SEEK_MIN_DELTA_SEC = 0.4;

let activeEpisodeId = null;
let storyboard = null;
let spriteLoaded = false;
let previewDisabled = false;
let previewMode = "hidden"; // "hidden" | "sprite" | "video" | "image"
let lastTileIdx = -1;
let lastFallbackUrl = null;

let storyboardPollTimer = null;
let storyboardPollCount = 0;
let storyboardFetchController = null;
let storyboardRequestedDuration = 0;
let spritePreloader = null;

let previewVideoAttachedId = null;
let previewVideoFailed = false;
let previewVideoListenersBound = false;
let videoSeeking = false;
let queuedVideoSeekSec = null;
let lastVideoSeekedSec = null;

let previewFetchController = null;
let previewInFlight = false;
let previewFetchEpisodeId = null;
let previewFetchBucket = null;
let queuedBucket = null;
let lastHoverSec = null;

let dom = null;
const frameCache = new Map();

function getDom() {
  if (!dom) {
    dom = {
      frame: byId("seekPreviewFrame"),
      sprite: byId("seekPreviewSprite"),
      video: byId("seekPreviewVideo"),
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

function abortPreviewFetch() {
  if (previewFetchController) {
    previewFetchController.abort();
    previewFetchController = null;
  }
  previewInFlight = false;
  previewFetchEpisodeId = null;
  previewFetchBucket = null;
  queuedBucket = null;
}

function detachPreviewVideo() {
  previewVideoAttachedId = null;
  videoSeeking = false;
  queuedVideoSeekSec = null;
  lastVideoSeekedSec = null;
  const { video } = getDom();
  if (video && video.hasAttribute("src")) {
    video.removeAttribute("src");
    video.load();
  }
}

function setModeVisibility(mode) {
  const { frame, sprite, video, img } = getDom();
  if (!frame || !sprite || !img) return;
  frame.classList.toggle("hidden", mode === "hidden");
  sprite.classList.toggle("hidden", mode !== "sprite");
  video?.classList.toggle("hidden", mode !== "video");
  img.classList.toggle("hidden", mode !== "image");
  previewMode = mode;
}

function hidePreviewFrame() {
  if (previewMode === "hidden") return;
  lastTileIdx = -1;
  lastFallbackUrl = null;
  setModeVisibility("hidden");
}

function showSpriteFrame(sb, hoverSec) {
  const { interval, frameCount, cols, rows } = sb;
  const idx = Math.max(0, Math.min(frameCount - 1, Math.floor(hoverSec / interval)));
  if (previewMode === "sprite" && idx === lastTileIdx) return;

  const { sprite } = getDom();
  if (!sprite) return;

  if (previewMode !== "sprite") {
    lastFallbackUrl = null;
    setModeVisibility("sprite");
  }
  const col = idx % cols;
  const row = Math.floor(idx / cols);
  const colPct = cols > 1 ? (col / (cols - 1)) * 100 : 0;
  const rowPct = rows > 1 ? (row / (rows - 1)) * 100 : 0;
  sprite.style.backgroundPosition = `${colPct}% ${rowPct}%`;
  lastTileIdx = idx;
}

function showFallbackImage(objectUrl) {
  if (previewMode === "image" && objectUrl === lastFallbackUrl) return;
  const { img } = getDom();
  if (!img) return;

  if (previewMode !== "image") {
    lastTileIdx = -1;
    setModeVisibility("image");
  }
  if (objectUrl !== lastFallbackUrl) {
    img.src = objectUrl;
    lastFallbackUrl = objectUrl;
  }
}

function showPreviewVideoFrame() {
  if (previewMode !== "video") {
    lastTileIdx = -1;
    lastFallbackUrl = null;
    setModeVisibility("video");
  }
}

function startVideoSeek(video, targetSec) {
  videoSeeking = true;
  lastVideoSeekedSec = targetSec;
  try {
    if (typeof video.fastSeek === "function") {
      video.fastSeek(targetSec);
    } else {
      video.currentTime = targetSec;
    }
  } catch {
    videoSeeking = false;
  }
}

function bindPreviewVideoListeners(video) {
  if (previewVideoListenersBound || !video) return;
  previewVideoListenersBound = true;

  video.addEventListener("seeked", () => {
    const epId = activeEpisodeId;
    if (!epId || previewVideoAttachedId !== epId || spriteLoaded || state.remuxMode) {
      videoSeeking = false;
      return;
    }
    videoSeeking = false;
    if (lastHoverSec !== null) {
      showPreviewVideoFrame();
    }
    if (
      queuedVideoSeekSec !== null &&
      (lastVideoSeekedSec === null || Math.abs(queuedVideoSeekSec - lastVideoSeekedSec) >= VIDEO_SEEK_MIN_DELTA_SEC)
    ) {
      const nextSec = queuedVideoSeekSec;
      queuedVideoSeekSec = null;
      startVideoSeek(video, nextSec);
    } else {
      queuedVideoSeekSec = null;
    }
  });

  video.addEventListener("error", () => {
    const failedEpId = previewVideoAttachedId;
    if (!failedEpId) return;
    previewVideoFailed = true;
    detachPreviewVideo();
    if (activeEpisodeId === failedEpId && lastHoverSec !== null && !spriteLoaded) {
      queueServerPreview(failedEpId, lastHoverSec, state.currentEpisode?.duration_sec || 0);
    }
  });
}

function seekPreviewVideo(epId, hoverSec) {
  const { video } = getDom();
  if (!video) return false;
  bindPreviewVideoListeners(video);

  if (previewVideoAttachedId !== epId) {
    previewVideoAttachedId = epId;
    videoSeeking = false;
    queuedVideoSeekSec = null;
    lastVideoSeekedSec = null;
    video.src = `/api/episodes/${encodePath(epId)}/stream`;
  }

  if (videoSeeking) {
    queuedVideoSeekSec = hoverSec;
    return true;
  }

  if (
    lastVideoSeekedSec !== null &&
    Math.abs(hoverSec - lastVideoSeekedSec) < VIDEO_SEEK_MIN_DELTA_SEC &&
    video.readyState >= 2
  ) {
    showPreviewVideoFrame();
    return true;
  }

  startVideoSeek(video, hoverSec);
  return true;
}

async function fetchStoryboard(episodeId, durationSec) {
  if (!episodeId || activeEpisodeId !== episodeId) return;

  if (storyboardFetchController) {
    storyboardFetchController.abort();
  }
  storyboardFetchController = new AbortController();
  const { signal } = storyboardFetchController;

  const dur = Number.isFinite(durationSec) && durationSec > 0 ? durationSec : 0;
  storyboardRequestedDuration = dur;
  const url = `/api/episodes/${encodePath(episodeId)}/storyboard?duration=${encodeURIComponent(dur)}`;

  let data;
  try {
    const res = await fetch(url, { credentials: "same-origin", signal });
    if (!res.ok) return;
    data = await res.json();
  } catch {
    return;
  }

  if (activeEpisodeId !== episodeId || !data) return;

  if (data.ready && data.image_url) {
    cancelSpritePreloader();
    const imgUrl = data.image_url;
    const preloader = new Image();
    spritePreloader = preloader;
    preloader.onload = () => {
      if (spritePreloader === preloader) spritePreloader = null;
      if (activeEpisodeId !== episodeId) return;
      const { sprite } = getDom();
      if (!sprite) return;

      const cols = Math.max(1, Number(data.cols) || 1);
      const rows = Math.max(1, Number(data.rows) || 1);
      const interval = Math.max(0.1, Number(data.interval_sec) || 1);
      const frameCount = Math.max(1, Number(data.frame_count) || 1);

      storyboard = { interval, frameCount, cols, rows };
      sprite.style.backgroundImage = `url("${imgUrl}")`;
      sprite.style.backgroundSize = `${cols * 100}% ${rows * 100}%`;
      spriteLoaded = true;
      abortPreviewFetch();
      detachPreviewVideo();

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
      fetchStoryboard(episodeId, dur);
    }, STORYBOARD_POLL_MS);
  }
}

async function fetchOnDemandPreview(epId, bucket) {
  previewInFlight = true;
  previewFetchEpisodeId = epId;
  previewFetchBucket = bucket;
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
  } finally {
    if (previewFetchEpisodeId === epId && previewFetchBucket === bucket) {
      previewFetchController = null;
      previewInFlight = false;
      const next = queuedBucket;
      queuedBucket = null;
      if (
        next !== null &&
        next !== bucket &&
        activeEpisodeId === epId &&
        !previewDisabled &&
        lastHoverSec !== null &&
        !(storyboard && spriteLoaded)
      ) {
        if (frameCache.has(next)) {
          const cachedUrl = frameCache.get(next);
          frameCache.delete(next);
          frameCache.set(next, cachedUrl);
          showFallbackImage(cachedUrl);
        } else {
          fetchOnDemandPreview(epId, next);
        }
      }
    }
  }
}

function queueServerPreview(epId, hoverSec, durationSec) {
  if (previewDisabled) {
    hidePreviewFrame();
    return;
  }

  const step = durationSec > 3600 ? 5 : 2;
  const bucket = Math.max(0, Math.round(hoverSec / step) * step);

  if (frameCache.has(bucket)) {
    const url = frameCache.get(bucket);
    frameCache.delete(bucket);
    frameCache.set(bucket, url);
    queuedBucket = null;
    showFallbackImage(url);
    return;
  }

  if (previewInFlight) {
    if (previewFetchEpisodeId === epId && previewFetchBucket !== bucket) {
      queuedBucket = bucket;
    }
    return;
  }

  fetchOnDemandPreview(epId, bucket);
}

export function resetPreviewForEpisode(episode, durationSec = 0) {
  const prevEpisodeId = activeEpisodeId;
  stopStoryboardPolling();
  cancelSpritePreloader();
  abortPreviewFetch();
  detachPreviewVideo();

  if (!episode || episode.id !== prevEpisodeId) {
    revokeFrameCache();
    previewDisabled = false;
    previewVideoFailed = false;
  }

  storyboard = null;
  spriteLoaded = false;
  storyboardPollCount = 0;
  storyboardRequestedDuration = 0;
  lastHoverSec = null;

  const { sprite, img } = getDom();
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

  fetchStoryboard(episode.id, durationSec);
}

export function updatePreviewDuration(episodeId, durationSec) {
  if (
    !episodeId ||
    activeEpisodeId !== episodeId ||
    spriteLoaded ||
    !Number.isFinite(durationSec) ||
    durationSec < 2 ||
    storyboardRequestedDuration >= 2
  ) {
    return;
  }
  stopStoryboardPolling();
  storyboardPollCount = 0;
  fetchStoryboard(episodeId, durationSec);
}

export function updateHoverPreview(hoverSec, durationSec) {
  if (!state.currentEpisode || !Number.isFinite(hoverSec) || hoverSec < 0) {
    hidePreviewFrame();
    return;
  }

  lastHoverSec = hoverSec;

  if (storyboard && spriteLoaded) {
    showSpriteFrame(storyboard, hoverSec);
    return;
  }

  const epId = state.currentEpisode.id;
  if (!state.remuxMode && !previewVideoFailed && seekPreviewVideo(epId, hoverSec)) {
    return;
  }

  queueServerPreview(epId, hoverSec, durationSec);
}

export function hideHoverPreview() {
  lastHoverSec = null;
  queuedVideoSeekSec = null;
  queuedBucket = null;
}

export function clearHoverPreview() {
  resetPreviewForEpisode(null);
}
