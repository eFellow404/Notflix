// Fallback seek-bar preview providers: hidden <video> fastSeek queue & server JPEG frame queue
// backed by a bounded LRU object-URL cache.

import { byId, encodePath } from "./utils.js";
import { state } from "./state.js";
import { getMediaProvider, getProviderCapabilities } from "./provider.js";

const MAX_CACHED_FRAMES = 60;
const VIDEO_SEEK_MIN_DELTA_SEC = 0.4;

let previewVideoAttachedId = null;
let previewVideoFailed = false;
let previewVideoListenersBound = false;
let videoSeeking = false;
let queuedVideoSeekSec = null;
let lastVideoSeekedSec = null;

let previewDisabled = false;
let previewFetchController = null;
let previewInFlight = false;
let previewFetchEpisodeId = null;
let previewFetchBucket = null;
let queuedBucket = null;

const frameCache = new Map();

let hooks = {
  getContext: () => ({ activeEpisodeId: null, spriteLoaded: false, lastHoverSec: null }),
  onShowVideo: () => {},
  onShowImage: () => {},
  onHide: () => {},
};

export function configurePreviewFallback(nextHooks = {}) {
  hooks = { ...hooks, ...nextHooks };
}

function getFallbackDom() {
  return {
    video: byId("seekPreviewVideo"),
    img: byId("seekPreviewImg"),
  };
}

export function isPreviewVideoFailed() {
  return previewVideoFailed;
}

export function resetFallbackEpisodeState(episodeChanged) {
  abortPreviewFetch();
  detachPreviewVideo();
  if (episodeChanged) {
    revokeFrameCache();
    previewDisabled = false;
    previewVideoFailed = false;
  }
  const { img } = getFallbackDom();
  if (img) img.removeAttribute("src");
}

export function clearFallbackQueues() {
  queuedVideoSeekSec = null;
  queuedBucket = null;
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

export function abortPreviewFetch() {
  if (previewFetchController) {
    previewFetchController.abort();
    previewFetchController = null;
  }
  previewInFlight = false;
  previewFetchEpisodeId = null;
  previewFetchBucket = null;
  queuedBucket = null;
}

export function detachPreviewVideo() {
  previewVideoAttachedId = null;
  videoSeeking = false;
  queuedVideoSeekSec = null;
  lastVideoSeekedSec = null;
  const { video } = getFallbackDom();
  if (video && video.hasAttribute("src")) {
    video.removeAttribute("src");
    video.load();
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
    const { activeEpisodeId, spriteLoaded, lastHoverSec } = hooks.getContext();
    if (!activeEpisodeId || previewVideoAttachedId !== activeEpisodeId || spriteLoaded || state.remuxMode) {
      videoSeeking = false;
      return;
    }
    videoSeeking = false;
    if (lastHoverSec !== null) {
      hooks.onShowVideo();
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
    const { activeEpisodeId, spriteLoaded, lastHoverSec } = hooks.getContext();
    if (activeEpisodeId === failedEpId && lastHoverSec !== null && !spriteLoaded) {
      queueServerPreview(failedEpId, lastHoverSec, state.currentEpisode?.duration_sec || 0);
    }
  });
}

export function seekPreviewVideo(epId, hoverSec) {
  const { video } = getFallbackDom();
  if (!video) return false;
  bindPreviewVideoListeners(video);

  if (previewVideoAttachedId !== epId) {
    previewVideoAttachedId = epId;
    videoSeeking = false;
    queuedVideoSeekSec = null;
    lastVideoSeekedSec = null;
    const ep = state.currentEpisode?.id === epId ? state.currentEpisode : { id: epId };
    const previewUrl = getMediaProvider().getPreviewVideoUrl(ep);
    if (!previewUrl) {
      previewVideoAttachedId = null;
      return false;
    }
    video.src = previewUrl;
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
    hooks.onShowVideo();
    return true;
  }

  startVideoSeek(video, hoverSec);
  return true;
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
    const ctx = hooks.getContext();
    if (!res.ok) {
      if (res.status === 404 && !state.ffmpegAvailable && ctx.activeEpisodeId === epId) {
        previewDisabled = true;
        hooks.onHide();
      }
      return;
    }

    const blob = await res.blob();
    if (hooks.getContext().activeEpisodeId !== epId) return;

    const objectUrl = URL.createObjectURL(blob);
    cacheFrame(bucket, objectUrl);

    const latest = hooks.getContext();
    if (
      latest.activeEpisodeId === epId &&
      state.currentEpisode?.id === epId &&
      latest.lastHoverSec !== null &&
      !latest.spriteLoaded
    ) {
      hooks.onShowImage(objectUrl);
    }
  } catch {
    // Aborted or offline: fail silently without disturbing playback
  } finally {
    if (previewFetchEpisodeId === epId && previewFetchBucket === bucket) {
      previewFetchController = null;
      previewInFlight = false;
      const next = queuedBucket;
      queuedBucket = null;
      const latest = hooks.getContext();
      if (
        next !== null &&
        next !== bucket &&
        latest.activeEpisodeId === epId &&
        !previewDisabled &&
        latest.lastHoverSec !== null &&
        !latest.spriteLoaded
      ) {
        if (frameCache.has(next)) {
          const cachedUrl = frameCache.get(next);
          frameCache.delete(next);
          frameCache.set(next, cachedUrl);
          hooks.onShowImage(cachedUrl);
        } else {
          fetchOnDemandPreview(epId, next);
        }
      }
    }
  }
}

export function queueServerPreview(epId, hoverSec, durationSec) {
  if (previewDisabled || !getProviderCapabilities().canUseServerPreview) {
    hooks.onHide();
    return;
  }

  const step = durationSec > 3600 ? 5 : 2;
  const bucket = Math.max(0, Math.round(hoverSec / step) * step);

  if (frameCache.has(bucket)) {
    const url = frameCache.get(bucket);
    frameCache.delete(bucket);
    frameCache.set(bucket, url);
    queuedBucket = null;
    hooks.onShowImage(url);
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
