// Interactive seek bar with cached geometry (zero forced reflows per pointermove)
// and ResizeObserver-backed hover tooltip clamping.

import { byId, formatTime, hasValidIntro, hasValidOutro } from "./utils.js";
import { getEffectiveDuration, state } from "./state.js";
import { updateSkipIntroVisibility } from "./intro.js";
import { hideHoverPreview, updateHoverPreview } from "./player-preview.js";

let hooks = {
  getVideo: () => byId("videoPlayer"),
  seekToTime: () => {},
  saveCurrentProgress: async () => {},
  updateTimeAndSeekUI: () => {},
  showControlsTemporarily: () => {},
};

let dom = null;
let cachedSeekRect = null;
let cachedTipHalfW = 136;
let tipVisible = false;
let lastHoverLabel = "";
let lastHoverLeft = null;
let lastHoverRatio = 0;

function getDom() {
  if (!dom) {
    dom = {
      seekBar: byId("seekBar"),
      seekHoverTip: byId("seekHoverTip"),
      seekHoverTime: byId("seekHoverTime"),
    };
  }
  return dom;
}

export function resetSeekRect() {
  cachedSeekRect = null;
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

export function hideSeekHover() {
  if (tipVisible) {
    tipVisible = false;
    getDom().seekHoverTip?.classList.add("hidden");
  }
  hideHoverPreview();
}

function seekFromRatio(ratio, { commit = true } = {}) {
  const video = hooks.getVideo();
  if (!video) return;
  const dur = getEffectiveDuration(video);
  if (!Number.isFinite(dur) || dur <= 0) return;
  const clampedRatio = Math.max(0, Math.min(1, ratio));
  const targetSec = clampedRatio * dur;
  if (state.remuxMode) {
    state.pendingRemuxSeekSec = targetSec;
    hooks.updateTimeAndSeekUI();
    if (commit) {
      const target = state.pendingRemuxSeekSec;
      state.pendingRemuxSeekSec = null;
      hooks.seekToTime(target);
    }
    return;
  }
  video.currentTime = targetSec;
  hooks.updateTimeAndSeekUI();
  updateSkipIntroVisibility();
}

export function initPlayerSeek(nextHooks = {}) {
  hooks = { ...hooks, ...nextHooks };
  const { seekBar, seekHoverTip, seekHoverTime } = getDom();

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
    const video = hooks.getVideo();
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
        hooks.seekToTime(target);
      }
      hooks.saveCurrentProgress({ immediate: true });
      if (ev.pointerType === "touch") hideSeekHover();
    } else {
      state.pendingRemuxSeekSec = null;
      hideSeekHover();
      hooks.updateTimeAndSeekUI();
    }
    hooks.showControlsTemporarily();
  };

  seekBar?.addEventListener("pointerup", (ev) => finishSeek(ev, { commit: true }));
  seekBar?.addEventListener("pointercancel", (ev) => finishSeek(ev, { commit: false }));

  seekBar?.addEventListener("pointerleave", () => {
    if (!state.isSeeking) {
      cachedSeekRect = null;
      hideSeekHover();
    }
  });
}
