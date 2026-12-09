import {
  api,
  byId,
  encodePath,
  formatTime,
  hasValidOutro,
  setHidden,
  showToast,
} from "./utils.js";
import { describeEpisodePosition, findGroupKeyForEpisode } from "./seasons.js";
import {
  getEffectiveDuration,
  getEffectiveTime,
  getEpisodeById,
  setLinkedList,
  state,
  updateEpisodeInState,
} from "./state.js";
import {
  hideSkipIntro,
  refreshIntroUI,
  syncIntroScanStatus,
  updateSeekIntroHighlight,
  updateSkipIntroVisibility,
} from "./intro.js";
import { renderSeasonSidebar, resetSidebarFilters } from "./sidebar.js";
import {
  clearVideoSubtitles,
  initPlayerTracks,
  loadEpisodeTracks,
  startRemuxStream,
  syncSubtitleTrackModes,
  updateAudioButtonUI,
} from "./player-tracks.js";
import {
  clearControlsTimers,
  exitFullscreenSafe,
  initPlayerControls,
  pinControlsVisible,
  showControlsTemporarily,
  updatePlayerControlsUI,
  updateTimeAndSeekUI,
  updateTransportStateUI,
} from "./player-controls.js";
import {
  clearHoverPreview,
  isStoryboardLoaded,
  resetPreviewForEpisode,
} from "./player-preview.js";

export { updatePlayerControlsUI };

let callbacks = {
  onBackToLibrary: async () => {},
  isAnyModalOpen: () => false,
  closeOpenModal: () => false,
};

let dom = null;

function getDom() {
  if (!dom) {
    dom = {
      video: byId("videoPlayer"),
      libraryView: byId("libraryView"),
      watchView: byId("watchView"),
      upNextCard: byId("upNextCard"),
      upNextLabel: byId("upNextLabel"),
      upNextTitle: byId("upNextTitle"),
      quickNextTitle: byId("quickNextTitle"),
      watchPositionLabel: byId("watchPositionLabel"),
      metaAdjacent: byId("metaAdjacent"),
      prevEpBtn: byId("prevEpBtn"),
      nextEpBtn: byId("nextEpBtn"),
      watchShowLink: byId("watchShowLink"),
      watchEpCode: byId("watchEpCode"),
      watchEpTitle: byId("watchEpTitle"),
      stageShowTitle: byId("stageShowTitle"),
      stageEpTitle: byId("stageEpTitle"),
      metaRelativePath: byId("metaRelativePath"),
      metaSortReason: byId("metaSortReason"),
      saveStatusPill: byId("saveStatusPill"),
      episodeList: byId("episodeList"),
      toggleDetailsBtn: byId("toggleDetailsBtn"),
      toggleShortcutsBtn: byId("toggleShortcutsBtn"),
      playerSpinner: byId("playerSpinner"),
      playerErrorBanner: byId("playerErrorBanner"),
      playerErrorPath: byId("playerErrorPath"),
      playerErrorMsg: byId("playerErrorMsg"),
    };
  }
  return dom;
}

const isMovieMode = () => state.activeShow?.media_type === "movie";

export function seekToTime(targetSec, { autoPlay = null } = {}) {
  const { video } = getDom();
  const dur = getEffectiveDuration(video);
  const clamped = dur > 0 ? Math.max(0, Math.min(dur - 0.25, targetSec)) : Math.max(0, targetSec);
  if (state.remuxMode && state.currentEpisode) {
    const shouldPlay = autoPlay !== null ? autoPlay : !video.paused;
    startRemuxStream(state.currentEpisode, clamped, state.activeAudioIndex, { autoPlay: shouldPlay });
    return;
  }
  video.currentTime = clamped;
  if (autoPlay === true) video.play().catch(() => {});
  updateTimeAndSeekUI();
  updateSkipIntroVisibility();
}

function setView(viewName) {
  state.view = viewName;
  const isLibrary = viewName === "library";
  getDom().libraryView.classList.toggle("hidden", !isLibrary);
  setHidden(["watchView", "navLibraryBtn"], isLibrary);
}

function cancelAutoplayCountdown() {
  if (!state.autoplayTimer && state.autoplayCountdown === 0) return;
  if (state.autoplayTimer) {
    clearInterval(state.autoplayTimer);
    state.autoplayTimer = null;
  }
  state.autoplayCountdown = 0;
  getDom().upNextLabel.textContent = "UP NEXT";
}

function startAutoplayCountdown() {
  cancelAutoplayCountdown();
  if (!state.autoplayNext || !state.currentEpisode?.next_id) return;
  const { upNextLabel } = getDom();
  state.autoplayCountdown = 5;
  upNextLabel.textContent = `UP NEXT IN ${state.autoplayCountdown}s`;
  state.autoplayTimer = setInterval(() => {
    state.autoplayCountdown -= 1;
    if (state.autoplayCountdown <= 0) {
      cancelAutoplayCountdown();
      goNextEpisode();
    } else {
      upNextLabel.textContent = `UP NEXT IN ${state.autoplayCountdown}s`;
    }
  }, 1000);
}

export function refreshCurrentLinksUI() {
  const ep = state.currentEpisode;
  if (!ep || !state.linkedList) return;
  const {
    watchPositionLabel,
    metaAdjacent,
    prevEpBtn,
    nextEpBtn,
    quickNextTitle,
    upNextTitle,
  } = getDom();

  if (isMovieMode()) {
    setHidden(["quickNextBtn", "ctrlNextEpBtn"], true);
    watchPositionLabel.textContent = "";
    metaAdjacent.textContent = "Standalone Movie";
    return;
  }
  watchPositionLabel.textContent = describeEpisodePosition(
    ep,
    state.linkedList,
    state.episodeGroups
  );
  const prevNode = getEpisodeById(ep.prev_id);
  const nextNode = getEpisodeById(ep.next_id);
  metaAdjacent.textContent = `${prevNode ? prevNode.display_code : "Start"} ← ${ep.display_code} → ${nextNode ? nextNode.display_code : "End"}`;

  prevEpBtn.disabled = !prevNode;
  prevEpBtn.textContent = prevNode ? `← ${prevNode.display_code}` : "← Prev";
  nextEpBtn.disabled = !nextNode;
  nextEpBtn.textContent = nextNode ? `Next: ${nextNode.display_code} →` : "End of Show";

  if (nextNode) {
    quickNextTitle.textContent = nextNode.display_code;
    upNextTitle.textContent = `${nextNode.display_code} · ${nextNode.title}`;
  }
  setHidden(["quickNextBtn", "ctrlNextEpBtn"], !nextNode);
}

export function loadEpisode(episode, { autoPlay = true } = {}) {
  cancelAutoplayCountdown();
  const canonical = getEpisodeById(episode.id) || episode;
  let startAt = 0;
  if (canonical.position_sec > 1) {
    const nearEnd =
      canonical.duration_sec > 0 && canonical.position_sec >= canonical.duration_sec * 0.95;
    startAt = nearEnd ? 0 : canonical.position_sec;
  }

  Object.assign(state, {
    currentEpisode: canonical,
    upNextDismissedFor: null,
    autoPlayOnLoad: autoPlay,
    remuxMode: false,
    remuxOffsetSec: 0,
    pendingRemuxSeekSec: null,
    audioTracks: [],
    activeAudioIndex: 0,
    needsRemuxHint: false,
    pendingSeekSec: startAt,
  });
  clearVideoSubtitles();
  updateAudioButtonUI();

  const targetGroupKey = findGroupKeyForEpisode(state.episodeGroups, canonical.id);
  if (targetGroupKey && state.activeGroupKey !== targetGroupKey) {
    state.activeGroupKey = targetGroupKey;
  }

  setHidden(
    ["playerErrorBanner", "upNextCard", "skipIntroOverlay", "introEditorBar", "introEditorError"],
    true
  );

  const isMovie = isMovieMode();
  const {
    video,
    watchShowLink,
    watchEpCode,
    watchEpTitle,
    stageShowTitle,
    stageEpTitle,
    metaRelativePath,
    metaSortReason,
    saveStatusPill,
  } = getDom();

  watchShowLink.textContent = state.activeShow.name;
  watchEpCode.textContent = isMovie ? "" : canonical.display_code;
  watchEpTitle.textContent = isMovie ? state.activeShow.name : canonical.title;
  stageShowTitle.textContent = isMovie ? "Movie" : state.activeShow.name;
  stageEpTitle.textContent = isMovie
    ? state.activeShow.name
    : `${canonical.display_code} · ${canonical.title}`;

  metaRelativePath.textContent = canonical.relative_path;
  metaRelativePath.title = canonical.file_path;
  metaSortReason.textContent = isMovie
    ? "Standalone Movie"
    : `${canonical.sort_reason} (${Math.round(canonical.confidence * 100)}%)`;

  refreshCurrentLinksUI();
  saveStatusPill.textContent =
    startAt > 1 ? `Resuming ${formatTime(startAt)}` : "Starting at 0:00";

  video.pause();
  video.src = `/api/episodes/${encodePath(canonical.id)}/stream`;
  video.load();

  loadEpisodeTracks(canonical.id, ++state.tracksRequestToken);
  resetPreviewForEpisode(canonical, canonical.duration_sec || 0);
  if (isMovie) {
    hideSkipIntro();
  } else {
    refreshIntroUI();
  }
  updatePlayerControlsUI();
  if (!isMovie) renderSeasonSidebar({ scrollToActive: true });
}

export async function openShow(showId, opts = {}) {
  try {
    const encodedId = encodePath(showId);
    const data = await api(`/api/shows/${encodedId}?autosync=1`);
    state.activeShow = data.show;
    setLinkedList(data.linked_list);

    const isMovie = isMovieMode();
    const { watchView, toggleDetailsBtn, toggleShortcutsBtn } = getDom();
    watchView.classList.toggle("movie-mode", isMovie);
    resetSidebarFilters();
    setHidden(["detailsPanel", "shortcutsPanel"], true);
    for (const btn of [toggleDetailsBtn, toggleShortcutsBtn]) {
      btn.setAttribute("aria-expanded", "false");
    }
    setView("watch");

    if (data.diff && (data.diff.added > 0 || data.diff.removed > 0)) {
      showToast(`Folder updated: +${data.diff.added} / -${data.diff.removed} files`, "success");
    }

    if (opts.advanceNextImmediately && !isMovie) {
      const nextData = await api(`/api/shows/${encodedId}/next`, { method: "POST", body: "{}" });
      setLinkedList(nextData.linked_list);
    }

    const current = getEpisodeById(state.linkedList.current_id) || state.linkedList.episodes[0];
    if (!current) {
      showToast("No playable video files found in this folder.");
      if (!isMovie) renderSeasonSidebar();
      return;
    }

    state.activeGroupKey = findGroupKeyForEpisode(state.episodeGroups, current.id);
    loadEpisode(current, { autoPlay: Boolean(opts.autoPlay) });

    // Sync with any active server-side intro scan or start one for unscanned multi-episode shows
    const eps = state.linkedList.episodes || [];
    if (!isMovie && eps.length >= 2) {
      syncIntroScanStatus(state.activeShow.id);
    }
  } catch (err) {
    if (err.status === 401 && state.authEnabled) return;
    showToast(`Could not open show: ${err.message}`);
  }
}

/* ==================== PROGRESS SAVING & NAVIGATION ==================== */

export async function saveCurrentProgress({ immediate = false, watched = null, useBeacon = false } = {}) {
  const ep = state.currentEpisode;
  if (!ep) return;
  const now = Date.now();
  if (!immediate && now - state.lastSavedAt < 4500) return;

  const { video, saveStatusPill, episodeList } = getDom();
  const pos = getEffectiveTime(video);
  const dur = getEffectiveDuration(video);
  const payload = {
    position_sec: Math.max(0, Number.isFinite(pos) ? pos : ep.position_sec),
    duration_sec: dur > 0 ? dur : null,
  };
  if (watched !== null) payload.watched = watched;

  state.lastSavedAt = now;
  const endpoint = `/api/episodes/${encodePath(ep.id)}/progress`;

  if (useBeacon && navigator.sendBeacon) {
    navigator.sendBeacon(endpoint, new Blob([JSON.stringify(payload)], { type: "application/json" }));
    return;
  }

  try {
    const res = await api(endpoint, { method: "PATCH", body: JSON.stringify(payload) });
    const updated = res.episode;
    updateEpisodeInState(updated);
    saveStatusPill.textContent = `Saved ${formatTime(updated.position_sec)}`;

    const bar = episodeList.querySelector(
      `[data-ep-progress="${CSS.escape(String(updated.id))}"]`
    );
    if (bar) {
      bar.style.width = `${updated.progress_percent}%`;
      bar.classList.toggle("complete", Boolean(updated.watched));
    }
  } catch {
    // Non-fatal during periodic saves
  }
}

async function stepEpisode(direction) {
  if (!state.activeShow) return;
  cancelAutoplayCountdown();
  await saveCurrentProgress({ immediate: true });
  const isNext = direction === "next";
  try {
    const res = await api(`/api/shows/${encodePath(state.activeShow.id)}/${direction}`, {
      method: "POST",
      body: "{}",
    });
    setLinkedList(res.linked_list);
    if (!res.episode) {
      showToast(
        isNext ? "You've reached the last episode of this show." : "Already at the first episode."
      );
      return;
    }
    loadEpisode(res.episode, { autoPlay: true });
  } catch (err) {
    showToast(`Could not go to ${isNext ? "next" : "previous"} episode: ${err.message}`);
  }
}

const goNextEpisode = () => stepEpisode("next");
const goPrevEpisode = () => stepEpisode("prev");

function teardownWatchView({ clearSrc = false } = {}) {
  cancelAutoplayCountdown();
  clearControlsTimers();
  clearHoverPreview();
  state.introScanToken += 1;
  state.introScanning = false;
  exitFullscreenSafe();
  const { video, watchView } = getDom();
  if (video) {
    video.pause();
    if (clearSrc) {
      video.removeAttribute("src");
      video.load();
    }
  }
  watchView?.classList.remove("movie-mode");
  setView("library");
}

export function stopPlaybackForLogout() {
  state.activeShow = null;
  state.currentEpisode = null;
  teardownWatchView({ clearSrc: true });
}

export async function backToLibrary() {
  if (state.view === "library") return;
  await saveCurrentProgress({ immediate: true });
  teardownWatchView();
  await callbacks.onBackToLibrary();
}

/* ==================== VIDEO EVENT BINDINGS ==================== */

function onLoadedMetadata() {
  const { video } = getDom();
  if (!state.remuxMode && state.pendingSeekSec > 0) {
    const maxSeek = Math.max(0, (video.duration || state.pendingSeekSec) - 0.5);
    video.currentTime = Math.min(state.pendingSeekSec, maxSeek);
  }
  state.pendingSeekSec = null;

  if (
    state.currentEpisode &&
    (!state.currentEpisode.duration_sec || state.currentEpisode.duration_sec <= 0) &&
    Number.isFinite(video.duration) &&
    video.duration > 0 &&
    !isStoryboardLoaded(state.currentEpisode.id)
  ) {
    resetPreviewForEpisode(state.currentEpisode, video.duration);
  }

  syncSubtitleTrackModes();
  if (isMovieMode()) {
    setHidden(["seekIntroRange", "seekOutroMarker"], true);
    hideSkipIntro();
  } else {
    updateSeekIntroHighlight();
    updateSkipIntroVisibility();
  }
  updatePlayerControlsUI();

  if (state.autoPlayOnLoad) {
    video.play().catch(() => {
      // Autoplay blocked by browser policy; user can click play
    });
  }
}

function onTimeUpdate() {
  const { video, upNextCard } = getDom();
  saveCurrentProgress({ immediate: false });
  updateTimeAndSeekUI();

  if (isMovieMode()) return;

  const dur = getEffectiveDuration(video);
  const cur = getEffectiveTime(video);
  const ep = state.currentEpisode;
  if (ep?.next_id && Number.isFinite(dur) && dur > 0) {
    const hasOutro = hasValidOutro(ep, dur);
    const shouldShow = hasOutro ? cur >= ep.outro_start_sec : dur > 45 && dur - cur <= 15;
    const shouldHide = hasOutro ? cur < ep.outro_start_sec - 1 : dur - cur > 16;
    const isVisible = !upNextCard.classList.contains("hidden");

    if (shouldShow && state.upNextDismissedFor !== ep.id) {
      if (!isVisible) upNextCard.classList.remove("hidden");
    } else if (shouldHide && isVisible) {
      upNextCard.classList.add("hidden");
      cancelAutoplayCountdown();
    }
  }
  updateSkipIntroVisibility();
}

function onPause() {
  saveCurrentProgress({ immediate: true });
  updateTransportStateUI();
  pinControlsVisible();
}

async function onEnded() {
  await saveCurrentProgress({ immediate: true, watched: true });
  updatePlayerControlsUI();
  hideSkipIntro();
  pinControlsVisible();
  if (!isMovieMode()) {
    renderSeasonSidebar();
    if (state.currentEpisode?.next_id) {
      getDom().upNextCard.classList.remove("hidden");
      startAutoplayCountdown();
    }
  }
}

function onVideoError() {
  const { playerSpinner, playerErrorBanner, playerErrorPath, playerErrorMsg } = getDom();
  playerSpinner.classList.add("hidden");
  const ep = state.currentEpisode;
  if (!ep) return;
  playerErrorBanner.classList.remove("hidden");
  playerErrorPath.textContent = ep.file_path;
  playerErrorMsg.textContent =
    "Your browser could not natively decode this DVD rip's codec (common with raw .vob, .avi, or AC3 audio). " +
    (state.ffmpegAvailable
      ? "Remuxing to H.264/AAC .mp4 will make it play smoothly in-browser."
      : "Convert or remux to H.264/AAC .mp4 (e.g. via HandBrake or ffmpeg) for direct browser playback.");
}

function saveProgressBeacon() {
  if (state.view === "watch" && state.currentEpisode) {
    saveCurrentProgress({ immediate: true, useBeacon: true });
  }
}

function bindVideoEvents() {
  const { video, playerSpinner: spinner } = getDom();

  for (const [ev, hide] of [
    ["loadstart", false],
    ["waiting", false],
    ["canplay", true],
    ["playing", true],
  ]) {
    video.addEventListener(ev, () => spinner.classList.toggle("hidden", hide));
  }

  video.addEventListener("loadedmetadata", onLoadedMetadata);
  video.addEventListener("timeupdate", onTimeUpdate);
  video.addEventListener("progress", updateTimeAndSeekUI);
  video.addEventListener("volumechange", updateTransportStateUI);
  video.addEventListener("pause", onPause);
  video.addEventListener("ended", onEnded);
  video.addEventListener("error", onVideoError);
  video.addEventListener("play", () => {
    updateTransportStateUI();
    showControlsTemporarily();
  });
  video.addEventListener("seeked", () => {
    saveCurrentProgress({ immediate: true });
    updateTimeAndSeekUI();
    updateSkipIntroVisibility();
  });

  window.addEventListener("beforeunload", saveProgressBeacon);
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "hidden") saveProgressBeacon();
  });
}

export function initPlayer(hooks = {}) {
  callbacks = { ...callbacks, ...hooks };
  getDom();
  initPlayerTracks({ onControlsUpdate: updatePlayerControlsUI });
  initPlayerControls({
    seekToTime,
    saveCurrentProgress,
    goNextEpisode,
    goPrevEpisode,
    cancelAutoplayCountdown,
    isAnyModalOpen: () => callbacks.isAnyModalOpen(),
    closeOpenModal: () => callbacks.closeOpenModal(),
  });
  bindVideoEvents();
}
