// Intro/outro UI overlay, manual editor facade, and scan orchestration wiring.

import {
  api,
  byId,
  encodePath,
  formatTime,
  hasValidIntro,
  hasValidOutro,
  onById,
  parseTimeInput,
  setError,
  showToast,
} from "./utils.js";
import {
  getEffectiveDuration,
  getEffectiveTime,
  state,
  updateEpisodeInState,
} from "./state.js";
import {
  configureIntroScan,
  runIntroDetection,
  syncIntroScanStatus,
} from "./intro-scan.js";
import {
  getVaultItemEntry,
  getVaultUserState,
  saveVaultItemMetadata,
  saveVaultUserState,
} from "./vault-api.js";

export { syncIntroScanStatus };

let callbacks = {
  onIntroUpdated: () => {},
  onAfterSkipIntro: () => {},
  onSeekTo: null,
};

let dom = null;
let lastSkipTimeText = "";
let lastSkipVisible = null;

function getDom() {
  if (!dom) {
    dom = {
      video: byId("videoPlayer"),
      skipIntroOverlay: byId("skipIntroOverlay"),
      skipIntroTime: byId("skipIntroTime"),
      upNextCard: byId("upNextCard"),
      seekIntroRange: byId("seekIntroRange"),
      seekOutroMarker: byId("seekOutroMarker"),
      metaIntroStatus: byId("metaIntroStatus"),
      introStartInput: byId("introStartInput"),
      introEndInput: byId("introEndInput"),
      introEditorBar: byId("introEditorBar"),
      introEditorError: byId("introEditorError"),
      detectIntrosBtn: byId("detectIntrosBtn"),
      toggleIntroEditorBtn: byId("toggleIntroEditorBtn"),
    };
  }
  return dom;
}

function setScanningState(scanning) {
  state.introScanning = Boolean(scanning);
  const { detectIntrosBtn } = getDom();
  if (detectIntrosBtn) {
    detectIntrosBtn.disabled = state.introScanning;
    detectIntrosBtn.textContent = state.introScanning ? "Scanning…" : "↻ Re-scan Intro";
  }
}

function seekVideo(target, opts = {}) {
  const { video } = getDom();
  if (callbacks.onSeekTo) {
    callbacks.onSeekTo(target, opts);
  } else if (video) {
    video.currentTime = target;
    if (opts.autoPlay) video.play().catch(() => {});
  }
}

export function hideSkipIntro() {
  if (lastSkipVisible === false) return;
  lastSkipVisible = false;
  getDom().skipIntroOverlay?.classList.add("hidden");
}

export function updateSeekIntroHighlight() {
  const { video, seekIntroRange, seekOutroMarker } = getDom();
  const ep = state.currentEpisode;
  const dur = getEffectiveDuration(video);

  if (seekIntroRange) {
    if (!hasValidIntro(ep) || !Number.isFinite(dur) || dur <= 0) {
      seekIntroRange.classList.add("hidden");
    } else {
      const startPct = Math.max(0, Math.min(100, (ep.intro_start_sec / dur) * 100));
      const endPct = Math.max(startPct, Math.min(100, (ep.intro_end_sec / dur) * 100));
      seekIntroRange.style.left = `${startPct}%`;
      seekIntroRange.style.width = `${Math.max(0.6, endPct - startPct)}%`;
      seekIntroRange.title = `Intro: ${formatTime(ep.intro_start_sec)} – ${formatTime(ep.intro_end_sec)}`;
      seekIntroRange.classList.remove("hidden");
    }
  }

  if (seekOutroMarker) {
    if (hasValidOutro(ep, dur) && Number.isFinite(dur) && dur > 0) {
      const outroPct = Math.max(0, Math.min(100, (ep.outro_start_sec / dur) * 100));
      seekOutroMarker.style.left = `${outroPct}%`;
      seekOutroMarker.style.width = `${Math.max(0.5, 100 - outroPct)}%`;
      seekOutroMarker.title = `Credits / Outro: ${formatTime(ep.outro_start_sec)}`;
      seekOutroMarker.classList.remove("hidden");
    } else {
      seekOutroMarker.classList.add("hidden");
    }
  }
}

export function updateSkipIntroVisibility() {
  const { video, skipIntroOverlay, skipIntroTime, upNextCard } = getDom();
  if (!skipIntroOverlay) return;
  const ep = state.currentEpisode;
  const upNextVisible = Boolean(upNextCard && !upNextCard.classList.contains("hidden"));
  let shouldShow = false;

  if (hasValidIntro(ep) && !upNextVisible) {
    const cur = getEffectiveTime(video);
    shouldShow =
      Number.isFinite(cur) && cur >= ep.intro_start_sec && cur < ep.intro_end_sec - 0.5;
  }

  if (shouldShow && skipIntroTime) {
    const nextText = `→ ${formatTime(ep.intro_end_sec)}`;
    if (nextText !== lastSkipTimeText) {
      lastSkipTimeText = nextText;
      skipIntroTime.textContent = nextText;
    }
  }
  if (shouldShow !== lastSkipVisible) {
    lastSkipVisible = shouldShow;
    skipIntroOverlay.classList.toggle("hidden", !shouldShow);
  }
}

export function skipIntro() {
  const ep = state.currentEpisode;
  if (!hasValidIntro(ep)) return;
  const { video } = getDom();
  const dur = getEffectiveDuration(video);
  const target =
    Number.isFinite(dur) && dur > 1
      ? Math.min(ep.intro_end_sec, dur - 0.5)
      : ep.intro_end_sec;
  seekVideo(Math.max(0, target));
  updateSkipIntroVisibility();
  callbacks.onAfterSkipIntro();
}

export function refreshIntroUI(statusOverride = null) {
  const {
    metaIntroStatus,
    introStartInput,
    introEndInput,
    introEditorBar,
    detectIntrosBtn,
    toggleIntroEditorBtn,
  } = getDom();
  const ep = state.currentEpisode;
  const canManage = state.activeShow?.can_manage !== false;
  const hasMultipleEps = !state.linkedList || state.linkedList.episodes.length >= 2;
  const validIntro = hasValidIntro(ep);

  toggleIntroEditorBtn?.classList.toggle("hidden", !canManage);
  detectIntrosBtn?.classList.toggle("hidden", !canManage || !hasMultipleEps);
  if (!canManage) introEditorBar?.classList.add("hidden");
  if (!state.introScanning) setScanningState(false);

  if (metaIntroStatus) {
    if (statusOverride) {
      metaIntroStatus.textContent = statusOverride;
      metaIntroStatus.classList.remove("hidden");
    } else {
      metaIntroStatus.textContent = "";
      metaIntroStatus.classList.add("hidden");
    }
  }

  if (introStartInput) introStartInput.value = validIntro ? formatTime(ep.intro_start_sec) : "";
  if (introEndInput) introEndInput.value = validIntro ? formatTime(ep.intro_end_sec) : "";

  lastSkipVisible = null;
  updateSeekIntroHighlight();
  updateSkipIntroVisibility();
}

configureIntroScan({
  setScanningState,
  refreshIntroUI,
  onIntroUpdated: () => callbacks.onIntroUpdated(),
});

async function persistVaultIntroChange(ep, spanOrNull) {
  const itemId = state.activeShow?.id || ep.show_id;
  if (!itemId) throw new Error("Missing vault item ID.");
  const curState = getVaultUserState(itemId);
  const nextEpState = { ...(curState.episodes?.[ep.id] || {}) };
  let metaPatch;
  let uiPatch;

  if (spanOrNull) {
    const { startSec, endSec } = spanOrNull;
    nextEpState.intro_start_sec = startSec;
    nextEpState.intro_end_sec = endSec;
    nextEpState.intro_source = "manual";
    delete nextEpState.intro_cleared;
    metaPatch = { intro_start_sec: startSec, intro_end_sec: endSec, intro_source: "manual" };
    uiPatch = { id: ep.id, ...metaPatch };
  } else {
    delete nextEpState.intro_start_sec;
    delete nextEpState.intro_end_sec;
    nextEpState.intro_cleared = true;
    nextEpState.intro_source = "manual";
    metaPatch = { intro_start_sec: null, intro_end_sec: null, intro_source: "none" };
    uiPatch = { id: ep.id, ...metaPatch };
  }

  await saveVaultUserState(itemId, {
    ...curState,
    version: 1,
    episodes: { ...(curState.episodes || {}), [ep.id]: nextEpState },
  });

  if (state.activeShow?.can_manage !== false) {
    const entry = getVaultItemEntry(itemId);
    if (entry && Array.isArray(entry.metadata?.episodes)) {
      const nextEps = entry.metadata.episodes.map((e) =>
        e.id === ep.id ? { ...e, ...metaPatch } : e
      );
      await saveVaultItemMetadata(itemId, { ...entry.metadata, episodes: nextEps });
    }
  }

  updateEpisodeInState(uiPatch);
}

async function saveManualIntro() {
  const ep = state.currentEpisode;
  if (!ep) return false;
  const { introEditorError, introStartInput, introEndInput } = getDom();
  setError(introEditorError, "");

  const startSec = parseTimeInput(introStartInput?.value);
  const endSec = parseTimeInput(introEndInput?.value);
  if (startSec === null || endSec === null || endSec <= startSec + 1) {
    setError(introEditorError, "Enter valid start & end times (e.g. 0:30 and 1:30).");
    return false;
  }

  try {
    if (state.e2eeEnabled) {
      await persistVaultIntroChange(ep, { startSec, endSec });
    } else {
      const res = await api(`/api/episodes/${encodePath(ep.id)}/intro`, {
        method: "PATCH",
        body: JSON.stringify({ intro_start_sec: startSec, intro_end_sec: endSec }),
      });
      updateEpisodeInState(res.episode);
    }
    refreshIntroUI();
    callbacks.onIntroUpdated();
    showToast(`Saved intro: ${formatTime(startSec)} – ${formatTime(endSec)}`, "success");
    return true;
  } catch (err) {
    setError(introEditorError, err.message);
    return false;
  }
}

async function saveAndCloseEditor() {
  if (await saveManualIntro()) {
    getDom().introEditorBar?.classList.add("hidden");
  }
}

export function initIntro(hooks = {}) {
  callbacks = { ...callbacks, ...hooks };
  const {
    video: videoPlayer,
    introEditorBar,
    introEditorError,
    introStartInput,
    introEndInput,
  } = getDom();

  const skipIntroBtn = onById("skipIntroBtn", "click", (ev) => {
    ev.stopPropagation();
    skipIntroBtn?.blur();
    skipIntro();
  });

  onById("detectIntrosBtn", "click", () => {
    if (!state.activeShow || state.introScanning || state.activeShow.can_manage === false) return;
    runIntroDetection(state.activeShow.id, { force: false, silent: false });
  });

  onById("toggleIntroEditorBtn", "click", () => {
    if (!introEditorBar) return;
    const willOpen = introEditorBar.classList.contains("hidden");
    introEditorBar.classList.toggle("hidden");
    setError(introEditorError, "");
    if (willOpen && state.currentEpisode && introStartInput && introEndInput) {
      const ep = state.currentEpisode;
      const valid = hasValidIntro(ep);
      const curTime = getEffectiveTime(videoPlayer);
      introStartInput.value = formatTime(valid ? ep.intro_start_sec : curTime);
      introEndInput.value = formatTime(valid ? ep.intro_end_sec : curTime + 60);
      introStartInput.focus();
    }
  });

  onById("closeIntroEditorBtn", "click", () => {
    introEditorBar?.classList.add("hidden");
  });

  onById("markIntroStartBtn", "click", () => {
    if (introStartInput) introStartInput.value = formatTime(getEffectiveTime(videoPlayer));
  });

  onById("markIntroEndBtn", "click", () => {
    if (introEndInput) introEndInput.value = formatTime(getEffectiveTime(videoPlayer));
  });

  onById("saveIntroBtn", "click", saveAndCloseEditor);

  onById("testIntroBtn", "click", async () => {
    if (!(await saveManualIntro()) || !state.currentEpisode) return;
    const start = state.currentEpisode.intro_start_sec || 0;
    seekVideo(Math.max(0, start - 2), { autoPlay: true });
    updateSkipIntroVisibility();
  });

  for (const input of [introStartInput, introEndInput]) {
    input?.addEventListener("keydown", (ev) => {
      if (ev.key === "Enter") saveAndCloseEditor();
    });
  }

  onById("clearIntroBtn", "click", async () => {
    const ep = state.currentEpisode;
    if (!ep) return;
    try {
      if (state.e2eeEnabled) {
        await persistVaultIntroChange(ep, null);
      } else {
        const res = await api(`/api/episodes/${encodePath(ep.id)}/intro`, {
          method: "PATCH",
          body: JSON.stringify({ clear: true }),
        });
        updateEpisodeInState(res.episode);
      }
      introEditorBar?.classList.add("hidden");
      refreshIntroUI();
      callbacks.onIntroUpdated();
      showToast("Cleared intro for this episode");
    } catch (err) {
      showToast(`Failed to clear intro: ${err.message}`);
    }
  });
}
