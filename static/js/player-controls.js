import {
  ICONS,
  PLAYBACK_SPEEDS,
  byId,
  formatTime,
  hasValidIntro,
  hasValidOutro,
  onById,
  showToast,
  storageSet,
} from "./utils.js";
import { getEffectiveDuration, getEffectiveTime, state } from "./state.js";
import { skipIntro, updateSkipIntroVisibility } from "./intro.js";
import { hideHoverPreview, updateHoverPreview } from "./player-preview.js";
import { cycleAudioTrack, cycleSubtitles, startRemuxStream } from "./player-tracks.js";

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

let cachedSeekRect = null;
let cachedTipHalfW = 136;
let tipVisible = false;
let lastHoverLabel = "";
let lastHoverLeft = null;
let lastHoverRatio = 0;
let lastTouchTapAt = 0;
let lastTouchTapZone = "";
let singleTouchTapTimer = null;
let touchRippleTimer = null;
let lastTouchTapHandledAt = 0;

function getDom() {
  if (!dom) {
    dom = {
      video: byId("videoPlayer"),
      stage: byId("playerStage"),
      seekBar: byId("seekBar"),
      seekBuffered: byId("seekBuffered"),
      seekProgress: byId("seekProgress"),
      seekThumb: byId("seekThumb"),
      seekHoverTip: byId("seekHoverTip"),
      seekHoverTime: byId("seekHoverTime"),
      ctrlPlayBtn: byId("ctrlPlayBtn"),
      ctrlTimeDisplay: byId("ctrlTimeDisplay"),
      ctrlVolumeSlider: byId("ctrlVolumeSlider"),
      ctrlMuteBtn: byId("ctrlMuteBtn"),
      ctrlSpeedBtn: byId("ctrlSpeedBtn"),
      ctrlAutoplayBtn: byId("ctrlAutoplayBtn"),
      ctrlFullscreenBtn: byId("ctrlFullscreenBtn"),
      playerTouchCenter: byId("playerTouchCenter"),
      touchBackBtn: byId("touchBackBtn"),
      touchPlayBtn: byId("touchPlayBtn"),
      touchFwdBtn: byId("touchFwdBtn"),
      touchSeekRipple: byId("touchSeekRipple"),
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
  if (singleTouchTapTimer) {
    clearTimeout(singleTouchTapTimer);
    singleTouchTapTimer = null;
  }
  if (touchRippleTimer) {
    clearTimeout(touchRippleTimer);
    touchRippleTimer = null;
  }
  cachedSeekRect = null;
}

function showTouchSeekRipple(label, side) {
  const { touchSeekRipple } = getDom();
  if (!touchSeekRipple) return;
  touchSeekRipple.textContent = label;
  touchSeekRipple.classList.remove("hidden", "is-left", "is-right");
  touchSeekRipple.classList.add(side === "left" ? "is-left" : "is-right");
  if (touchRippleTimer) clearTimeout(touchRippleTimer);
  touchRippleTimer = setTimeout(() => {
    touchRippleTimer = null;
    touchSeekRipple.classList.add("hidden");
  }, 550);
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

function seekFromRatio(ratio, { commit = true } = {}) {
  const { video } = getDom();
  if (!video) return;
  const dur = getEffectiveDuration(video);
  if (!Number.isFinite(dur) || dur <= 0) return;
  const clampedRatio = Math.max(0, Math.min(1, ratio));
  const targetSec = clampedRatio * dur;
  if (state.remuxMode) {
    state.pendingRemuxSeekSec = targetSec;
    updateTimeAndSeekUI();
    if (commit) {
      const target = state.pendingRemuxSeekSec;
      state.pendingRemuxSeekSec = null;
      controlHooks.seekToTime(target);
    }
    return;
  }
  video.currentTime = targetSec;
  updateTimeAndSeekUI();
  updateSkipIntroVisibility();
}

function getSeekRect() {
  if (!cachedSeekRect || cachedSeekRect.width <= 0) {
    cachedSeekRect = getDom().seekBar.getBoundingClientRect();
  }
  return cachedSeekRect;
}

function clampHoverLeft(barWidth, ratio) {
  return Math.round(
    barWidth <= cachedTipHalfW * 2
      ? barWidth / 2
      : Math.max(cachedTipHalfW, Math.min(barWidth - cachedTipHalfW, ratio * barWidth))
  );
}

function hideSeekHover() {
  if (tipVisible) {
    tipVisible = false;
    getDom().seekHoverTip?.classList.add("hidden");
  }
  hideHoverPreview();
}

function bindCinemaControls() {
  const {
    video,
    stage,
    seekBar,
    seekHoverTip,
    seekHoverTime,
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

  video?.addEventListener("pointerup", (ev) => {
    if (ev.pointerType !== "touch") return;
    lastTouchTapHandledAt = Date.now();
    const rect = stage?.getBoundingClientRect();
    const relX = rect && rect.width > 0 ? (ev.clientX - rect.left) / rect.width : 0.5;
    const zone = relX < 0.35 ? "left" : relX > 0.65 ? "right" : "center";

    if (singleTouchTapTimer && lastTouchTapAt && lastTouchTapHandledAt - lastTouchTapAt < 280 && zone === lastTouchTapZone) {
      clearTimeout(singleTouchTapTimer);
      singleTouchTapTimer = null;
      lastTouchTapAt = 0;
      if (zone === "left") {
        seekRelative(-10);
        showTouchSeekRipple("↺ 10s", "left");
      } else if (zone === "right") {
        seekRelative(10);
        showTouchSeekRipple("10s ↻", "right");
      } else {
        togglePlayPause();
      }
      return;
    }

    lastTouchTapAt = lastTouchTapHandledAt;
    lastTouchTapZone = zone;
    if (singleTouchTapTimer) clearTimeout(singleTouchTapTimer);
    singleTouchTapTimer = setTimeout(() => {
      singleTouchTapTimer = null;
      if (!stage || !video) return;
      if (stage.classList.contains("controls-hidden")) {
        showControlsTemporarily();
      } else if (!video.paused) {
        stage.classList.add("controls-hidden");
        clearTimer("controlsHideTimer");
      } else {
        showControlsTemporarily();
      }
    }, 260);
  });

  video?.addEventListener("click", () => {
    if (Date.now() - lastTouchTapHandledAt < 450) return;
    if (state.clickToggleTimer) {
      clearTimer("clickToggleTimer");
      return;
    }
    state.clickToggleTimer = setTimeout(() => {
      state.clickToggleTimer = null;
      togglePlayPause();
    }, 180);
  });

  video?.addEventListener("dblclick", () => {
    if (Date.now() - lastTouchTapHandledAt < 450) return;
    clearTimer("clickToggleTimer");
    toggleFullscreen();
  });

  onById("touchPlayBtn", "click", (ev) => {
    ev.stopPropagation();
    togglePlayPause();
  });
  onById("touchBackBtn", "click", (ev) => {
    ev.stopPropagation();
    seekRelative(-10);
    showTouchSeekRipple("↺ 10s", "left");
  });
  onById("touchFwdBtn", "click", (ev) => {
    ev.stopPropagation();
    seekRelative(10);
    showTouchSeekRipple("10s ↻", "right");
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
    cachedSeekRect = null;
    updateTransportStateUI();
    showControlsTemporarily();
  };
  document.addEventListener("fullscreenchange", onFsChange);
  document.addEventListener("webkitfullscreenchange", onFsChange);
  window.addEventListener("resize", () => {
    cachedSeekRect = null;
  });

  if (seekHoverTip && typeof ResizeObserver === "function") {
    new ResizeObserver((entries) => {
      for (const entry of entries) {
        const w = entry.borderBoxSize?.[0]?.inlineSize ?? entry.contentRect?.width ?? 0;
        if (w <= 0) continue;
        cachedTipHalfW = Math.max(30, w / 2);
        if (tipVisible && cachedSeekRect && cachedSeekRect.width > 0) {
          const leftPx = clampHoverLeft(cachedSeekRect.width, lastHoverRatio);
          if (leftPx !== lastHoverLeft) {
            lastHoverLeft = leftPx;
            seekHoverTip.style.left = `${leftPx}px`;
          }
        }
      }
    }).observe(seekHoverTip);
  }

  // Interactive seek bar with cached geometry (0 forced reflows per move)
  seekBar?.addEventListener("pointerenter", () => {
    cachedSeekRect = seekBar.getBoundingClientRect();
  });

  seekBar?.addEventListener("pointerdown", (ev) => {
    state.isSeeking = true;
    seekBar.classList.add("dragging");
    seekBar.setPointerCapture?.(ev.pointerId);
    const rect = (cachedSeekRect = seekBar.getBoundingClientRect());
    if (rect.width > 0) {
      seekFromRatio((ev.clientX - rect.left) / rect.width, { commit: !state.remuxMode });
    }
  });

  seekBar?.addEventListener("pointermove", (ev) => {
    const dur = getEffectiveDuration(video);
    const rect = getSeekRect();
    const ratio = rect.width > 0 ? Math.max(0, Math.min(1, (ev.clientX - rect.left) / rect.width)) : 0;
    if (Number.isFinite(dur) && dur > 0) {
      lastHoverRatio = ratio;
      const hoverSec = ratio * dur;
      const ep = state.currentEpisode;
      const inHoverIntro =
        hasValidIntro(ep) && hoverSec >= ep.intro_start_sec && hoverSec <= ep.intro_end_sec;
      const inHoverOutro = hasValidOutro(ep, dur) && hoverSec >= ep.outro_start_sec;
      const label = inHoverIntro
        ? `${formatTime(hoverSec)} · Intro`
        : inHoverOutro
        ? `${formatTime(hoverSec)} · Credits`
        : formatTime(hoverSec);
      if (seekHoverTime && label !== lastHoverLabel) {
        lastHoverLabel = label;
        seekHoverTime.textContent = label;
      }
      updateHoverPreview(hoverSec, dur);
      if (seekHoverTip) {
        if (!tipVisible) {
          tipVisible = true;
          seekHoverTip.classList.remove("hidden");
        }
        const leftPx = clampHoverLeft(rect.width, ratio);
        if (leftPx !== lastHoverLeft) {
          lastHoverLeft = leftPx;
          seekHoverTip.style.left = `${leftPx}px`;
        }
      }
    }
    if (state.isSeeking) {
      seekFromRatio(ratio, { commit: false });
    }
  });

  const finishSeek = (ev, { commit }) => {
    if (!state.isSeeking) return;
    state.isSeeking = false;
    cachedSeekRect = null;
    seekBar?.classList.remove("dragging");
    if (seekBar?.hasPointerCapture?.(ev.pointerId)) {
      seekBar.releasePointerCapture?.(ev.pointerId);
    }
    if (commit) {
      if (state.remuxMode && state.pendingRemuxSeekSec !== null) {
        const target = state.pendingRemuxSeekSec;
        state.pendingRemuxSeekSec = null;
        controlHooks.seekToTime(target);
      }
      controlHooks.saveCurrentProgress({ immediate: true });
      if (ev.pointerType === "touch") hideSeekHover();
    } else {
      state.pendingRemuxSeekSec = null;
      hideSeekHover();
      updateTimeAndSeekUI();
    }
    showControlsTemporarily();
  };

  seekBar?.addEventListener("pointerup", (ev) => finishSeek(ev, { commit: true }));
  seekBar?.addEventListener("pointercancel", (ev) => finishSeek(ev, { commit: false }));

  seekBar?.addEventListener("pointerleave", () => {
    if (!state.isSeeking) {
      cachedSeekRect = null;
      hideSeekHover();
    }
  });

  // Shortcuts disclosure toggle
  if (toggleShortcutsBtn && shortcutsPanel) {
    toggleShortcutsBtn.addEventListener("click", () => {
      const open = shortcutsPanel.classList.toggle("hidden") === false;
      toggleShortcutsBtn.setAttribute("aria-expanded", String(open));
    });
  }
}

function bindKeyboardShortcuts() {
  const { video, stage, skipIntroOverlay, introEditorBar } = getDom();

  document.addEventListener("keydown", (ev) => {
    if (ev.key === "Escape") {
      if (controlHooks.closeOpenModal()) return;
      if (introEditorBar && !introEditorBar.classList.contains("hidden")) {
        introEditorBar.classList.add("hidden");
        return;
      }
    }

    if (state.view !== "watch" || controlHooks.isAnyModalOpen()) return;
    const tag = (ev.target && ev.target.tagName) || "";
    if (["INPUT", "TEXTAREA", "SELECT"].includes(tag)) return;
    if (tag === "BUTTON" && ev.code !== "Space") return;

    if (ev.code === "Space") {
      if (tag === "BUTTON" && stage && !stage.contains(ev.target)) return;
      ev.preventDefault();
      togglePlayPause();
      return;
    }

    const key = ev.key.length === 1 ? ev.key.toLowerCase() : ev.key;
    switch (key) {
      case "k":
        ev.preventDefault();
        togglePlayPause();
        break;
      case "ArrowRight":
        ev.preventDefault();
        seekRelative(10);
        break;
      case "ArrowLeft":
        ev.preventDefault();
        seekRelative(-10);
        break;
      case "ArrowUp":
        if (video) {
          ev.preventDefault();
          video.muted = false;
          video.volume = Math.min(1, Math.round((video.volume + 0.1) * 100) / 100);
          showControlsTemporarily();
        }
        break;
      case "ArrowDown":
        if (video) {
          ev.preventDefault();
          video.volume = Math.max(0, Math.round((video.volume - 0.1) * 100) / 100);
          showControlsTemporarily();
        }
        break;
      case "s":
        if (
          state.activeShow?.media_type !== "movie" &&
          skipIntroOverlay &&
          !skipIntroOverlay.classList.contains("hidden")
        ) {
          ev.preventDefault();
          skipIntro();
        }
        break;
      case "c":
        ev.preventDefault();
        cycleSubtitles({ fromKeyboard: true });
        showControlsTemporarily();
        break;
      case "m":
        ev.preventDefault();
        toggleMute();
        break;
      case "n":
        if (state.activeShow?.media_type !== "movie") {
          ev.preventDefault();
          controlHooks.goNextEpisode();
        }
        break;
      case "p":
        if (state.activeShow?.media_type !== "movie") {
          ev.preventDefault();
          controlHooks.goPrevEpisode();
        }
        break;
      case "f":
        ev.preventDefault();
        toggleFullscreen();
        break;
    }
  });
}

export function initPlayerControls(hooks = {}) {
  controlHooks = { ...controlHooks, ...hooks };
  getDom();
  bindCinemaControls();
  bindKeyboardShortcuts();
}
