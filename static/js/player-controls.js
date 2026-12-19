// Cinema player transport controls, fullscreen lifecycle, and UI sync facade.

import {
  ICONS,
  PLAYBACK_SPEEDS,
  byId,
  formatTime,
  onById,
  showToast,
  storageSet,
} from "./utils.js";
import { getEffectiveDuration, getEffectiveTime, state } from "./state.js";
import { updateSkipIntroVisibility } from "./intro.js";
import { cycleAudioTrack, cycleSubtitles, startRemuxStream } from "./player-tracks.js";
import { initPlayerSeek, resetSeekRect } from "./player-seek.js";
import { clearTouchTimers, initPlayerShortcuts } from "./player-shortcuts.js";

let controlHooks = {
  seekToTime: () => {},
  saveCurrentProgress: async () => {},
  goNextEpisode: () => {},
  goPrevEpisode: () => {},
  startAutoplayCountdown: () => {},
  cancelAutoplayCountdown: () => {},
  isAnyModalOpen: () => false,
  closeOpenModal: () => false,
};

let dom = null;
let lastControlsShowAt = 0;
let lastTimeText = "";
let lastPct = -1;
let lastAriaVal = -1;
let lastBufferedWidth = "";
let lastPlayIconKey = "";
let lastVol = null;
let lastMuteIconKey = "";
let lastFsIconKey = "";
let lastSpeedText = "";
let lastAutoplay = null;

function getDom() {
  if (!dom) {
    dom = {
      video: byId("videoPlayer"),
      stage: byId("playerStage"),
      seekBar: byId("seekBar"),
      seekBuffered: byId("seekBuffered"),
      seekProgress: byId("seekProgress"),
      seekThumb: byId("seekThumb"),
      ctrlPlayBtn: byId("ctrlPlayBtn"),
      ctrlTimeDisplay: byId("ctrlTimeDisplay"),
      ctrlVolumeSlider: byId("ctrlVolumeSlider"),
      ctrlMuteBtn: byId("ctrlMuteBtn"),
      ctrlSpeedBtn: byId("ctrlSpeedBtn"),
      ctrlAutoplayBtn: byId("ctrlAutoplayBtn"),
      ctrlFullscreenBtn: byId("ctrlFullscreenBtn"),
      touchPlayBtn: byId("touchPlayBtn"),
      playerControls: byId("playerControls"),
      upNextCard: byId("upNextCard"),
      skipIntroOverlay: byId("skipIntroOverlay"),
      introEditorBar: byId("introEditorBar"),
      shortcutsPanel: byId("shortcutsPanel"),
      toggleShortcutsBtn: byId("toggleShortcutsBtn"),
    };
  }
  return dom;
}

function getFullscreenElement() {
  return document.fullscreenElement || document.webkitFullscreenElement || null;
}

export function exitFullscreenSafe() {
  if (!getFullscreenElement()) return;
  try {
    screen.orientation?.unlock?.();
  } catch {
    // Ignore orientation unlock restrictions
  }
  (document.exitFullscreen || document.webkitExitFullscreen)?.call(document)?.catch?.(() => {});
}

function isStageFullscreen() {
  return getFullscreenElement() === getDom().stage;
}

function toggleFullscreen() {
  const { stage, video } = getDom();
  if (!stage) return;
  if (getFullscreenElement()) {
    exitFullscreenSafe();
  } else {
    const req = stage.requestFullscreen || stage.webkitRequestFullscreen;
    if (typeof req === "function") {
      Promise.resolve(req.call(stage))
        .then(() => {
          if (window.matchMedia?.("(pointer: coarse)")?.matches) {
            screen.orientation?.lock?.("landscape")?.catch?.(() => {});
          }
        })
        .catch(() => {
          if (video && typeof video.webkitEnterFullscreen === "function") {
            video.webkitEnterFullscreen();
          }
        });
    } else if (video && typeof video.webkitEnterFullscreen === "function") {
      video.webkitEnterFullscreen();
    }
  }
}

function clearTimer(key) {
  if (state[key]) {
    clearTimeout(state[key]);
    state[key] = null;
  }
}

export function clearControlsTimers() {
  clearTimer("controlsHideTimer");
  clearTimer("clickToggleTimer");
  clearTouchTimers();
  resetSeekRect();
}

export function pinControlsVisible() {
  getDom().stage?.classList.remove("controls-hidden");
  clearTimer("controlsHideTimer");
}

export function showControlsTemporarily({ fromMouseMove = false } = {}) {
  const { stage, video } = getDom();
  if (!stage || !video) return;
  const now = Date.now();
  if (fromMouseMove && !stage.classList.contains("controls-hidden") && now - lastControlsShowAt < 150) {
    return;
  }
  lastControlsShowAt = now;
  stage.classList.remove("controls-hidden");
  clearTimer("controlsHideTimer");
  if (!video.paused && !state.isSeeking) {
    state.controlsHideTimer = setTimeout(() => {
      if (!video.paused && !state.isSeeking) {
        stage.classList.add("controls-hidden");
      }
    }, 2600);
  }
}

function togglePlayPause() {
  const { video } = getDom();
  if (!video) return;
  if (video.paused) {
    video.play().catch(() => {});
  } else {
    video.pause();
  }
  showControlsTemporarily();
}

function toggleMute() {
  const { video } = getDom();
  if (!video) return;
  video.muted = !video.muted;
  updateTransportStateUI();
  showControlsTemporarily();
}

function seekRelative(deltaSec) {
  const { video } = getDom();
  if (!video) return;
  const dur = getEffectiveDuration(video);
  const maxSec = dur > 0 ? dur : Infinity;
  controlHooks.seekToTime(Math.max(0, Math.min(maxSec, getEffectiveTime(video) + deltaSec)));
  showControlsTemporarily();
}

function cyclePlaybackSpeed() {
  const { video } = getDom();
  if (!video) return;
  const cur = video.playbackRate || 1;
  const idx = PLAYBACK_SPEEDS.findIndex((s) => Math.abs(s - cur) < 0.01);
  const next = PLAYBACK_SPEEDS[(idx + 1) % PLAYBACK_SPEEDS.length];
  video.playbackRate = next;
  updateTransportStateUI();
  showToast(`Playback speed: ${next}×`);
}

// Hot-path UI update (timeupdate / progress / scrubbing): ZERO .innerHTML writes
export function updateTimeAndSeekUI() {
  const { video: v, ctrlTimeDisplay, seekProgress, seekThumb, seekBar, seekBuffered } = getDom();
  if (!v) return;
  const dur = getEffectiveDuration(v);
  const cur =
    state.isSeeking && state.remuxMode && state.pendingRemuxSeekSec !== null
      ? state.pendingRemuxSeekSec
      : getEffectiveTime(v);
  const pct = dur > 0 ? Math.max(0, Math.min(100, (cur / dur) * 100)) : 0;

  const timeText = `${formatTime(cur)} / ${formatTime(dur)}`;
  if (ctrlTimeDisplay && timeText !== lastTimeText) {
    lastTimeText = timeText;
    ctrlTimeDisplay.textContent = timeText;
  }

  if (pct !== lastPct) {
    lastPct = pct;
    const pctStr = `${pct}%`;
    if (seekProgress) seekProgress.style.width = pctStr;
    if (seekThumb) seekThumb.style.left = pctStr;
  }

  const roundedPct = Math.round(pct);
  if (seekBar && roundedPct !== lastAriaVal) {
    lastAriaVal = roundedPct;
    seekBar.setAttribute("aria-valuenow", String(roundedPct));
  }

  let bufWidth = "0%";
  if (dur > 0 && v.buffered && v.buffered.length > 0) {
    const bufEnd =
      (state.remuxMode ? state.remuxOffsetSec : 0) + v.buffered.end(v.buffered.length - 1);
    bufWidth = `${Math.max(0, Math.min(100, (bufEnd / dur) * 100))}%`;
  }
  if (seekBuffered && bufWidth !== lastBufferedWidth) {
    lastBufferedWidth = bufWidth;
    seekBuffered.style.width = bufWidth;
  }
}

// Event-driven UI update: only writes SVG icons on actual state transitions
export function updateTransportStateUI() {
  const {
    video: v,
    ctrlPlayBtn,
    touchPlayBtn,
    ctrlVolumeSlider,
    ctrlMuteBtn,
    ctrlSpeedBtn,
    ctrlAutoplayBtn,
    ctrlFullscreenBtn,
  } = getDom();
  if (!v) return;

  const playKey = v.paused ? "play" : "pause";
  if (playKey !== lastPlayIconKey) {
    lastPlayIconKey = playKey;
    if (ctrlPlayBtn) ctrlPlayBtn.innerHTML = ICONS[playKey];
    if (touchPlayBtn) touchPlayBtn.innerHTML = ICONS[playKey];
  }

  const effectiveVol = v.muted ? 0 : v.volume;
  if (ctrlVolumeSlider && effectiveVol !== lastVol) {
    lastVol = effectiveVol;
    ctrlVolumeSlider.value = String(effectiveVol);
  }

  const muteKey = effectiveVol === 0 ? "volMute" : effectiveVol < 0.5 ? "volLow" : "volHigh";
  if (ctrlMuteBtn && muteKey !== lastMuteIconKey) {
    lastMuteIconKey = muteKey;
    ctrlMuteBtn.innerHTML = ICONS[muteKey];
  }

  const speedText = `${v.playbackRate || 1}×`;
  if (ctrlSpeedBtn && speedText !== lastSpeedText) {
    lastSpeedText = speedText;
    ctrlSpeedBtn.textContent = speedText;
  }

  if (ctrlAutoplayBtn && state.autoplayNext !== lastAutoplay) {
    lastAutoplay = state.autoplayNext;
    const statusWord = state.autoplayNext ? "On" : "Off";
    ctrlAutoplayBtn.classList.toggle("is-on", state.autoplayNext);
    ctrlAutoplayBtn.setAttribute("aria-pressed", String(state.autoplayNext));
    ctrlAutoplayBtn.setAttribute("aria-label", `Autoplay: ${statusWord}`);
    ctrlAutoplayBtn.innerHTML = `<span class="hide-xs">Autoplay: </span><span class="show-xs-inline" aria-hidden="true">Auto: </span>${statusWord}`;
  }

  const fsKey = isStageFullscreen() ? "fsExit" : "fsEnter";
  if (ctrlFullscreenBtn && fsKey !== lastFsIconKey) {
    lastFsIconKey = fsKey;
    ctrlFullscreenBtn.innerHTML = ICONS[fsKey];
  }
}

export function updatePlayerControlsUI() {
  updateTimeAndSeekUI();
  updateTransportStateUI();
}

function bindCinemaControls() {
  const {
    video,
    stage,
    ctrlVolumeSlider,
    playerControls,
    upNextCard,
    shortcutsPanel,
    toggleShortcutsBtn,
  } = getDom();

  onById("nextEpBtn", "click", () => controlHooks.goNextEpisode());
  onById("quickNextBtn", "click", (ev) => {
    ev.stopPropagation();
    controlHooks.goNextEpisode();
  });
  onById("upNextPlayBtn", "click", () => controlHooks.goNextEpisode());
  onById("prevEpBtn", "click", () => controlHooks.goPrevEpisode());

  onById("upNextDismissBtn", "click", () => {
    controlHooks.cancelAutoplayCountdown();
    if (state.currentEpisode) state.upNextDismissedFor = state.currentEpisode.id;
    upNextCard?.classList.add("hidden");
    updateSkipIntroVisibility();
  });

  onById("btnFixAudioRemux", "click", async () => {
    const ep = state.currentEpisode;
    if (!ep) return;
    const pos = getEffectiveTime(video) || ep.position_sec || 0;
    const audioIdx = state.audioTracks[0]?.index ?? state.activeAudioIndex ?? 0;
    const ok = await startRemuxStream(ep, pos, audioIdx, { autoPlay: true });
    if (ok) showToast("Reloading episode via ffmpeg remux…");
  });

  stage?.addEventListener("mousemove", () => showControlsTemporarily({ fromMouseMove: true }));
  stage?.addEventListener("mouseenter", () => showControlsTemporarily());
  playerControls?.addEventListener("click", (ev) => ev.stopPropagation());

  const bindCtrlBtn = (id, fn) => {
    const btn = onById(id, "click", () => {
      btn.blur();
      fn();
    });
  };

  bindCtrlBtn("ctrlPlayBtn", togglePlayPause);
  bindCtrlBtn("ctrlBackBtn", () => seekRelative(-10));
  bindCtrlBtn("ctrlFwdBtn", () => seekRelative(10));
  bindCtrlBtn("ctrlMuteBtn", toggleMute);
  bindCtrlBtn("ctrlSubBtn", () => {
    cycleSubtitles({ fromKeyboard: false });
    showControlsTemporarily();
  });
  bindCtrlBtn("ctrlAudioBtn", () => {
    cycleAudioTrack();
    showControlsTemporarily();
  });
  bindCtrlBtn("ctrlSpeedBtn", cyclePlaybackSpeed);
  bindCtrlBtn("ctrlAutoplayBtn", () => {
    state.autoplayNext = !state.autoplayNext;
    storageSet("notflix_autoplay", state.autoplayNext ? "1" : "0");
    updateTransportStateUI();
    showToast(`Autoplay next episode: ${state.autoplayNext ? "On" : "Off"}`);
    if (!state.autoplayNext) {
      controlHooks.cancelAutoplayCountdown();
      upNextCard?.classList.add("hidden");
      updateSkipIntroVisibility();
    } else if (
      video?.ended &&
      state.activeShow?.media_type !== "movie" &&
      state.currentEpisode?.next_id &&
      state.upNextDismissedFor !== state.currentEpisode.id
    ) {
      upNextCard?.classList.remove("hidden");
      controlHooks.startAutoplayCountdown();
    }
  });
  bindCtrlBtn("ctrlNextEpBtn", () => controlHooks.goNextEpisode());
  bindCtrlBtn("ctrlFullscreenBtn", toggleFullscreen);

  ctrlVolumeSlider?.addEventListener("input", () => {
    if (!video) return;
    const vol = Number(ctrlVolumeSlider.value);
    video.volume = vol;
    video.muted = vol === 0;
    storageSet("notflix_volume", String(vol));
    updateTransportStateUI();
  });

  const onFsChange = () => {
    resetSeekRect();
    updateTransportStateUI();
    showControlsTemporarily();
  };
  document.addEventListener("fullscreenchange", onFsChange);
  document.addEventListener("webkitfullscreenchange", onFsChange);

  if (toggleShortcutsBtn && shortcutsPanel) {
    toggleShortcutsBtn.addEventListener("click", () => {
      const open = shortcutsPanel.classList.toggle("hidden") === false;
      toggleShortcutsBtn.setAttribute("aria-expanded", String(open));
    });
  }
}

export function initPlayerControls(hooks = {}) {
  controlHooks = { ...controlHooks, ...hooks };
  getDom();
  bindCinemaControls();
  initPlayerSeek({
    getVideo: () => getDom().video,
    seekToTime: (...args) => controlHooks.seekToTime(...args),
    saveCurrentProgress: (...args) => controlHooks.saveCurrentProgress(...args),
    updateTimeAndSeekUI,
    showControlsTemporarily,
  });
  initPlayerShortcuts({
    getDom,
    togglePlayPause,
    toggleMute,
    toggleFullscreen,
    seekRelative,
    showControlsTemporarily,
    clearTimer,
    goNextEpisode: () => controlHooks.goNextEpisode(),
    goPrevEpisode: () => controlHooks.goPrevEpisode(),
    isAnyModalOpen: () => controlHooks.isAnyModalOpen(),
    closeOpenModal: () => controlHooks.closeOpenModal(),
  });
}
