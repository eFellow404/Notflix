import {
  api,
  byId,
  encodePath,
  hasValidOutro,
  setHidden,
  showToast,
} from "./utils.js";
import { findGroupKeyForEpisode } from "./seasons.js";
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
  resetPreviewForEpisode,
  updatePreviewDuration,
} from "./player-preview.js";

export { updatePlayerControlsUI };

let callbacks = {
  onBackToLibrary: async () => {},
  onResetLibraryFilters: () => {},
  isAnyModalOpen: () => false,
  closeOpenModal: () => false,
};

let dom = null;
let returningToLibrary = false;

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
      prevEpBtn: byId("prevEpBtn"),
      nextEpBtn: byId("nextEpBtn"),
      watchShowLink: byId("watchShowLink"),
      watchEpCode: byId("watchEpCode"),
      watchEpTitle: byId("watchEpTitle"),
      stageShowTitle: byId("stageShowTitle"),
      stageEpTitle: byId("stageEpTitle"),
      episodeList: byId("episodeList"),
      toggleShortcutsBtn: byId("toggleShortcutsBtn"),
      playerSpinner: byId("playerSpinner"),
      playerErrorBanner: byId("playerErrorBanner"),
      playerErrorMsg: byId("playerErrorMsg"),
    };
  }
  return dom;
}

const isMovieMode = () => state.activeShow?.media_type === "movie";

export function seekToTime(targetSec, { autoPlay = null } = {}) {
  const { video } = getDom();
  if (!video) return;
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
  getDom().libraryView?.classList.toggle("hidden", !isLibrary);
  setHidden(["watchView", "navLibraryBtn"], isLibrary);
}

function cancelAutoplayCountdown() {
  if (!state.autoplayTimer && state.autoplayCountdown === 0) return;
  if (state.autoplayTimer) {
    clearInterval(state.autoplayTimer);
    state.autoplayTimer = null;
  }
  state.autoplayCountdown = 0;
  const { upNextLabel } = getDom();
  if (upNextLabel) upNextLabel.textContent = "UP NEXT";
}

function startAutoplayCountdown() {
  cancelAutoplayCountdown();
  if (!state.autoplayNext || !state.currentEpisode?.next_id) return;
  const { upNextLabel } = getDom();
  state.autoplayCountdown = 5;
  if (upNextLabel) upNextLabel.textContent = `UP NEXT IN ${state.autoplayCountdown}s`;
  state.autoplayTimer = setInterval(() => {
    if (!state.autoplayNext || !state.currentEpisode?.next_id) {
      cancelAutoplayCountdown();
      return;
    }
    state.autoplayCountdown -= 1;
    if (state.autoplayCountdown <= 0) {
      cancelAutoplayCountdown();
      goNextEpisode();
    } else if (upNextLabel) {
      upNextLabel.textContent = `UP NEXT IN ${state.autoplayCountdown}s`;
    }
  }, 1000);
}

export function refreshCurrentLinksUI() {
  const ep = state.currentEpisode;
  if (!ep || !state.linkedList) return;
  const { prevEpBtn, nextEpBtn, quickNextTitle, upNextTitle } = getDom();

  if (isMovieMode()) {
    setHidden(["quickNextBtn", "ctrlNextEpBtn"], true);
    return;
  }

  const prevNode = getEpisodeById(ep.prev_id);
  const nextNode = getEpisodeById(ep.next_id);

  if (prevEpBtn) {
    prevEpBtn.disabled = !prevNode;
    prevEpBtn.textContent = prevNode ? `← ${prevNode.display_code}` : "← Prev";
  }
  if (nextEpBtn) {
    nextEpBtn.disabled = !nextNode;
    nextEpBtn.textContent = nextNode ? `Next: ${nextNode.display_code} →` : "End of Show";
  }

  if (nextNode) {
    if (quickNextTitle) quickNextTitle.textContent = nextNode.display_code;
    if (upNextTitle) upNextTitle.textContent = `${nextNode.display_code} · ${nextNode.title}`;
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
  } = getDom();

  if (watchShowLink) watchShowLink.textContent = `← ${state.activeShow.name}`;
  if (watchEpCode) watchEpCode.textContent = isMovie ? "" : canonical.display_code;
  if (watchEpTitle) watchEpTitle.textContent = isMovie ? state.activeShow.name : canonical.title;
  if (stageShowTitle) stageShowTitle.textContent = isMovie ? "Movie" : state.activeShow.name;
  if (stageEpTitle) {
    stageEpTitle.textContent = isMovie
      ? state.activeShow.name
      : `${canonical.display_code} · ${canonical.title}`;
  }

  refreshCurrentLinksUI();

  if (video) {
    video.pause();
    video.src = `/api/episodes/${encodePath(canonical.id)}/stream`;
    video.load();
  }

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
    const { watchView, toggleShortcutsBtn } = getDom();
    watchView?.classList.toggle("movie-mode", isMovie);
    resetSidebarFilters();
    setHidden(["shortcutsPanel"], true);
    toggleShortcutsBtn?.setAttribute("aria-expanded", "false");
    setView("watch");

    if (!opts.fromPopState && window.history?.pushState) {
      if (window.history.state?.view === "watch") {
        window.history.replaceState({ view: "watch", showId }, "");
      } else {
        window.history.pushState({ view: "watch", showId }, "");
      }
    }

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

function snapshotProgressPayload(watched = null) {
  const ep = state.currentEpisode;
  if (!ep) return null;
  const { video } = getDom();
  const pos = getEffectiveTime(video);
  const dur = getEffectiveDuration(video);
  const payload = {
    position_sec: Math.max(0, Number.isFinite(pos) ? pos : ep.position_sec),
    duration_sec: dur > 0 ? dur : null,
  };
  if (watched !== null) payload.watched = watched;
  return {
    epId: ep.id,
    endpoint: `/api/episodes/${encodePath(ep.id)}/progress`,
    payload,
  };
}

function fireBackgroundProgressSave(snapshot) {
  if (!snapshot) return null;
  state.lastSavedAt = Date.now();
  const body = JSON.stringify(snapshot.payload);
  if (navigator.sendBeacon) {
    const sent = navigator.sendBeacon(
      snapshot.endpoint,
      new Blob([body], { type: "application/json" })
    );
    if (sent) return null;
  }
  return api(snapshot.endpoint, {
    method: "PATCH",
    body,
    keepalive: true,
  }).catch(() => {});
}

export async function saveCurrentProgress({ immediate = false, watched = null, useBeacon = false } = {}) {
  const snapshot = snapshotProgressPayload(watched);
  if (!snapshot) return;
  const now = Date.now();
  if (!immediate && now - state.lastSavedAt < 4500) return;

  state.lastSavedAt = now;

  if (useBeacon && navigator.sendBeacon) {
    navigator.sendBeacon(
      snapshot.endpoint,
      new Blob([JSON.stringify(snapshot.payload)], { type: "application/json" })
    );
    return;
  }

  try {
    const res = await api(snapshot.endpoint, {
      method: "PATCH",
      body: JSON.stringify(snapshot.payload),
    });
    const updated = res.episode;
    updateEpisodeInState(updated);

    const bar = getDom().episodeList?.querySelector(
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

export function backToLibrary({ fromPopState = false } = {}) {
  if (returningToLibrary) return;

  if (state.view === "library") {
    callbacks.onResetLibraryFilters?.();
    window.scrollTo({ top: 0, behavior: "smooth" });
    void callbacks.onBackToLibrary();
    return;
  }

  returningToLibrary = true;
  try {
    const snapshot = snapshotProgressPayload();
    state.currentEpisode = null;
    state.activeShow = null;
    teardownWatchView({ clearSrc: true });
    if (!fromPopState && window.history?.pushState && window.history.state?.view === "watch") {
      window.history.pushState({ view: "library" }, "");
    }
    const pendingSave = fireBackgroundProgressSave(snapshot);
    if (pendingSave) {
      pendingSave.finally(() => callbacks.onBackToLibrary());
    } else {
      void callbacks.onBackToLibrary();
    }
  } finally {
    returningToLibrary = false;
  }
}

/* ==================== VIDEO EVENT BINDINGS ==================== */

function onLoadedMetadata() {
  const { video } = getDom();
  if (!video) return;
  if (!state.remuxMode && state.pendingSeekSec > 0) {
    const maxSeek = Math.max(0, (video.duration || state.pendingSeekSec) - 0.5);
    video.currentTime = Math.min(state.pendingSeekSec, maxSeek);
  }
  state.pendingSeekSec = null;

  if (
    state.currentEpisode &&
    (!state.currentEpisode.duration_sec || state.currentEpisode.duration_sec <= 0) &&
    Number.isFinite(video.duration) &&
    video.duration > 0
  ) {
    updatePreviewDuration(state.currentEpisode.id, video.duration);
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
  if (state.view !== "watch" || !state.currentEpisode) return;
  const { video, upNextCard } = getDom();
  saveCurrentProgress({ immediate: false });
  updateTimeAndSeekUI();

  if (isMovieMode()) return;

  const dur = getEffectiveDuration(video);
  const cur = getEffectiveTime(video);
  const ep = state.currentEpisode;
  if (ep?.next_id && Number.isFinite(dur) && dur > 0 && upNextCard) {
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
  if (state.view !== "watch" || !state.currentEpisode) return;
  saveCurrentProgress({ immediate: true });
  updateTransportStateUI();
  pinControlsVisible();
}

async function onEnded() {
  if (state.view !== "watch" || !state.currentEpisode) return;
  await saveCurrentProgress({ immediate: true, watched: true });
  updatePlayerControlsUI();
  hideSkipIntro();
  pinControlsVisible();
  if (!isMovieMode()) {
    renderSeasonSidebar();
    const ep = state.currentEpisode;
    if (ep?.next_id && state.upNextDismissedFor !== ep.id) {
      if (state.autoplayNext) {
        getDom().upNextCard?.classList.remove("hidden");
        startAutoplayCountdown();
      } else {
        cancelAutoplayCountdown();
      }
    }
  }
}

function onVideoError() {
  const { playerSpinner, playerErrorBanner, playerErrorMsg } = getDom();
  playerSpinner?.classList.add("hidden");
  const ep = state.currentEpisode;
  if (!ep || !playerErrorBanner || !playerErrorMsg) return;
  playerErrorBanner.classList.remove("hidden");
  playerErrorMsg.textContent =
    "Your browser could not natively decode this video's codec (common with raw .vob, .avi, or AC3 audio). " +
    (state.ffmpegAvailable
      ? "Click Fix Audio (Remux) to stream browser-compatible audio."
      : "Convert or remux to H.264/AAC .mp4 for direct browser playback.");
}

function saveProgressBeacon() {
  if (state.view === "watch" && state.currentEpisode) {
    saveCurrentProgress({ immediate: true, useBeacon: true });
  }
}

function bindVideoEvents() {
  const { video, playerSpinner: spinner } = getDom();
  if (!video) return;

  for (const [ev, hide] of [
    ["loadstart", false],
    ["waiting", false],
    ["canplay", true],
    ["playing", true],
  ]) {
    video.addEventListener(ev, () => spinner?.classList.toggle("hidden", hide));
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
    if (state.view !== "watch" || !state.currentEpisode) return;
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
    startAutoplayCountdown,
    cancelAutoplayCountdown,
    isAnyModalOpen: () => callbacks.isAnyModalOpen(),
    closeOpenModal: () => callbacks.closeOpenModal(),
  });
  bindVideoEvents();
}
