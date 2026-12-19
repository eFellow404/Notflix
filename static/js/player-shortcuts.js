// Touch tap/double-tap gestures (with touch/mouse dedup) and keyboard shortcuts for playback.

import { byId, onById } from "./utils.js";
import { state } from "./state.js";
import { skipIntro } from "./intro.js";
import { cycleSubtitles } from "./player-tracks.js";

let hooks = {
  getDom: () => ({}),
  togglePlayPause: () => {},
  toggleMute: () => {},
  toggleFullscreen: () => {},
  seekRelative: () => {},
  showControlsTemporarily: () => {},
  clearTimer: () => {},
  goNextEpisode: () => {},
  goPrevEpisode: () => {},
  isAnyModalOpen: () => false,
  closeOpenModal: () => false,
};

let lastTouchTapAt = 0;
let lastTouchTapZone = "";
let singleTouchTapTimer = null;
let touchRippleTimer = null;
let lastTouchTapHandledAt = 0;

export function clearTouchTimers() {
  if (singleTouchTapTimer) {
    clearTimeout(singleTouchTapTimer);
    singleTouchTapTimer = null;
  }
  if (touchRippleTimer) {
    clearTimeout(touchRippleTimer);
    touchRippleTimer = null;
  }
}

export function showTouchSeekRipple(label, side) {
  const touchSeekRipple = byId("touchSeekRipple");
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

function bindTouchAndPointerGestures() {
  const { video, stage } = hooks.getDom();

  video?.addEventListener("pointerup", (ev) => {
    if (ev.pointerType !== "touch") return;
    lastTouchTapHandledAt = Date.now();
    const rect = stage?.getBoundingClientRect();
    const relX = rect && rect.width > 0 ? (ev.clientX - rect.left) / rect.width : 0.5;
    const zone = relX < 0.35 ? "left" : relX > 0.65 ? "right" : "center";

    if (
      singleTouchTapTimer &&
      lastTouchTapAt &&
      lastTouchTapHandledAt - lastTouchTapAt < 280 &&
      zone === lastTouchTapZone
    ) {
      clearTimeout(singleTouchTapTimer);
      singleTouchTapTimer = null;
      lastTouchTapAt = 0;
      if (zone === "left") {
        hooks.seekRelative(-10);
        showTouchSeekRipple("↺ 10s", "left");
      } else if (zone === "right") {
        hooks.seekRelative(10);
        showTouchSeekRipple("10s ↻", "right");
      } else {
        hooks.togglePlayPause();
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
        hooks.showControlsTemporarily();
      } else if (!video.paused) {
        stage.classList.add("controls-hidden");
        hooks.clearTimer("controlsHideTimer");
      } else {
        hooks.showControlsTemporarily();
      }
    }, 260);
  });

  video?.addEventListener("click", () => {
    if (Date.now() - lastTouchTapHandledAt < 450) return;
    if (state.clickToggleTimer) {
      hooks.clearTimer("clickToggleTimer");
      return;
    }
    state.clickToggleTimer = setTimeout(() => {
      state.clickToggleTimer = null;
      hooks.togglePlayPause();
    }, 180);
  });

  video?.addEventListener("dblclick", () => {
    if (Date.now() - lastTouchTapHandledAt < 450) return;
    hooks.clearTimer("clickToggleTimer");
    hooks.toggleFullscreen();
  });

  onById("touchPlayBtn", "click", (ev) => {
    ev.stopPropagation();
    hooks.togglePlayPause();
  });
  onById("touchBackBtn", "click", (ev) => {
    ev.stopPropagation();
    hooks.seekRelative(-10);
    showTouchSeekRipple("↺ 10s", "left");
  });
  onById("touchFwdBtn", "click", (ev) => {
    ev.stopPropagation();
    hooks.seekRelative(10);
    showTouchSeekRipple("10s ↻", "right");
  });
}

function bindKeyboardShortcuts() {
  const { video, stage, skipIntroOverlay, introEditorBar } = hooks.getDom();

  document.addEventListener("keydown", (ev) => {
    if (ev.key === "Escape") {
      if (hooks.closeOpenModal()) return;
      if (introEditorBar && !introEditorBar.classList.contains("hidden")) {
        introEditorBar.classList.add("hidden");
        return;
      }
    }

    if (state.view !== "watch" || hooks.isAnyModalOpen()) return;
    const tag = (ev.target && ev.target.tagName) || "";
    if (["INPUT", "TEXTAREA", "SELECT"].includes(tag)) return;
    if (tag === "BUTTON" && ev.code !== "Space") return;

    if (ev.code === "Space") {
      if (tag === "BUTTON" && stage && !stage.contains(ev.target)) return;
      ev.preventDefault();
      hooks.togglePlayPause();
      return;
    }

    const key = ev.key.length === 1 ? ev.key.toLowerCase() : ev.key;
    switch (key) {
      case "k":
        ev.preventDefault();
        hooks.togglePlayPause();
        break;
      case "ArrowRight":
        ev.preventDefault();
        hooks.seekRelative(10);
        break;
      case "ArrowLeft":
        ev.preventDefault();
        hooks.seekRelative(-10);
        break;
      case "ArrowUp":
        if (video) {
          ev.preventDefault();
          video.muted = false;
          video.volume = Math.min(1, Math.round((video.volume + 0.1) * 100) / 100);
          hooks.showControlsTemporarily();
        }
        break;
      case "ArrowDown":
        if (video) {
          ev.preventDefault();
          video.volume = Math.max(0, Math.round((video.volume - 0.1) * 100) / 100);
          hooks.showControlsTemporarily();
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
        hooks.showControlsTemporarily();
        break;
      case "m":
        ev.preventDefault();
        hooks.toggleMute();
        break;
      case "n":
        if (state.activeShow?.media_type !== "movie") {
          ev.preventDefault();
          hooks.goNextEpisode();
        }
        break;
      case "p":
        if (state.activeShow?.media_type !== "movie") {
          ev.preventDefault();
          hooks.goPrevEpisode();
        }
        break;
      case "f":
        ev.preventDefault();
        hooks.toggleFullscreen();
        break;
    }
  });
}

export function initPlayerShortcuts(nextHooks = {}) {
  hooks = { ...hooks, ...nextHooks };
  bindTouchAndPointerGestures();
  bindKeyboardShortcuts();
}
