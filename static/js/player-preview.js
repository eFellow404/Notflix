// Scrub-bar storyboard sprite loader and hover preview coordinator.

import { byId, encodePath } from "./utils.js";
import { state } from "./state.js";
import { getProviderCapabilities } from "./provider.js";
import {
  abortPreviewFetch,
  clearFallbackQueues,
  configurePreviewFallback,
  detachPreviewVideo,
  isPreviewVideoFailed,
  queueServerPreview,
  resetFallbackEpisodeState,
  seekPreviewVideo,
} from "./player-preview-fallback.js";

const STORYBOARD_POLL_MS = 1000;
const MAX_STORYBOARD_POLLS = 60;

let activeEpisodeId = null;
let storyboard = null;
let spriteLoaded = false;
let previewMode = "hidden"; // "hidden" | "sprite" | "video" | "image"
let lastTileIdx = -1;
let lastFallbackUrl = null;

let storyboardPollTimer = null;
let storyboardPollCount = 0;
let storyboardFetchController = null;
let storyboardRequestedDuration = 0;
let spritePreloader = null;
let directStoryboardUrl = null;
let lastHoverSec = null;

let dom = null;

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

function revokeDirectStoryboardUrl() {
  if (directStoryboardUrl) {
    URL.revokeObjectURL(directStoryboardUrl);
    directStoryboardUrl = null;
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

configurePreviewFallback({
  getContext: () => ({ activeEpisodeId, spriteLoaded, lastHoverSec }),
  onShowVideo: showPreviewVideoFrame,
  onShowImage: showFallbackImage,
  onHide: hidePreviewFrame,
});

function applyLoadedStoryboard(episodeId, imgUrl, meta) {
  cancelSpritePreloader();
  const preloader = new Image();
  spritePreloader = preloader;
  preloader.onload = () => {
    if (spritePreloader === preloader) spritePreloader = null;
    if (activeEpisodeId !== episodeId) return;
    const { sprite } = getDom();
    if (!sprite) return;

    const cols = Math.max(1, Number(meta.cols) || 1);
    const rows = Math.max(1, Number(meta.rows) || 1);
    const interval = Math.max(0.1, Number(meta.interval_sec) || 1);
    const frameCount = Math.max(1, Number(meta.frame_count) || 1);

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
}

export function loadDirectStoryboard(episodeId, imageUrl, meta) {
  if (!episodeId || !imageUrl || !meta) return false;
  if (activeEpisodeId !== episodeId) {
    if (imageUrl.startsWith("blob:")) URL.revokeObjectURL(imageUrl);
    return false;
  }
  if (directStoryboardUrl && directStoryboardUrl !== imageUrl) {
    revokeDirectStoryboardUrl();
  }
  directStoryboardUrl = imageUrl.startsWith("blob:") ? imageUrl : null;
  applyLoadedStoryboard(episodeId, imageUrl, meta);
  return true;
}

async function fetchStoryboard(episodeId, durationSec) {
  if (!episodeId || activeEpisodeId !== episodeId || !getProviderCapabilities().canUseServerPreview) {
    return;
  }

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
    applyLoadedStoryboard(episodeId, data.image_url, data);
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

export function resetPreviewForEpisode(episode, durationSec = 0) {
  const prevEpisodeId = activeEpisodeId;
  stopStoryboardPolling();
  cancelSpritePreloader();
  revokeDirectStoryboardUrl();
  resetFallbackEpisodeState(!episode || episode.id !== prevEpisodeId);

  storyboard = null;
  spriteLoaded = false;
  storyboardPollCount = 0;
  storyboardRequestedDuration = 0;
  lastHoverSec = null;

  const { sprite } = getDom();
  if (sprite) {
    sprite.style.backgroundImage = "";
    sprite.style.backgroundPosition = "";
    sprite.style.backgroundSize = "";
  }
  hidePreviewFrame();

  activeEpisodeId = episode ? episode.id : null;
  if (!episode || !getProviderCapabilities().canUseServerPreview) return;

  fetchStoryboard(episode.id, durationSec);
}

export function updatePreviewDuration(episodeId, durationSec) {
  if (
    !getProviderCapabilities().canUseServerPreview ||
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
  if (!state.remuxMode && !isPreviewVideoFailed() && seekPreviewVideo(epId, hoverSec)) {
    return;
  }

  queueServerPreview(epId, hoverSec, durationSec);
}

export function hideHoverPreview() {
  lastHoverSec = null;
  clearFallbackQueues();
}

export function clearHoverPreview() {
  resetPreviewForEpisode(null);
}
