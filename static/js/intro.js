import {
  api,
  byId,
  encodePath,
  formatTime,
  hasValidIntro,
  hasValidOutro,
  parseTimeInput,
  pluralize,
  setError,
  setHidden,
  showToast,
} from "./utils.js";
import {
  getEffectiveDuration,
  getEffectiveTime,
  getEpisodeById,
  setLinkedList,
  state,
  updateEpisodeInState,
} from "./state.js";

let callbacks = {
  onIntroUpdated: () => {},
  onAfterSkipIntro: () => {},
  onSeekTo: null,
};

const INTRO_SOURCE_LABELS = {
  chapters: "chapters",
  audio: "audio match",
  visual: "visual match",
  manual: "manual",
};

const POLL_INTERVAL_MS = 1200;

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
    detectIntrosBtn.textContent = state.introScanning ? "Scanning…" : "✦ Detect";
  }
}

function isScanCancelled(token, showId) {
  return token !== state.introScanToken || !state.activeShow || state.activeShow.id !== showId;
}

function seekVideo(target, opts = {}) {
  const { video } = getDom();
  if (callbacks.onSeekTo) {
    callbacks.onSeekTo(target, opts);
  } else {
    video.currentTime = target;
    if (opts.autoPlay) video.play().catch(() => {});
  }
}

export function hideSkipIntro() {
  if (lastSkipVisible === false) return;
  lastSkipVisible = false;
  getDom().skipIntroOverlay.classList.add("hidden");
}

export function updateSeekIntroHighlight() {
  const { video, seekIntroRange, seekOutroMarker } = getDom();
  const ep = state.currentEpisode;
  const dur = getEffectiveDuration(video);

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
  const ep = state.currentEpisode;
  const upNextVisible = !upNextCard.classList.contains("hidden");
  let shouldShow = false;

  if (hasValidIntro(ep) && !upNextVisible) {
    const cur = getEffectiveTime(video);
    shouldShow =
      Number.isFinite(cur) && cur >= ep.intro_start_sec && cur < ep.intro_end_sec - 0.5;
  }

  if (shouldShow) {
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
  const { metaIntroStatus, introStartInput, introEndInput, introEditorBar } = getDom();
  const ep = state.currentEpisode;
  const canManage = state.activeShow?.can_manage !== false;
  const validIntro = hasValidIntro(ep);

  setHidden(["detectIntrosBtn", "toggleIntroEditorBtn"], !canManage);
  if (!canManage) introEditorBar?.classList.add("hidden");
  if (!state.introScanning) setScanningState(false);

  if (statusOverride) {
    metaIntroStatus.textContent = statusOverride;
  } else if (validIntro) {
    const srcLabel = INTRO_SOURCE_LABELS[ep.intro_source] || "detected";
    const pct = ep.intro_confidence > 0 ? ` · ${Math.round(ep.intro_confidence * 100)}%` : "";
    metaIntroStatus.textContent = `${formatTime(ep.intro_start_sec)} – ${formatTime(ep.intro_end_sec)} (${srcLabel}${pct})`;
  } else if (state.linkedList && state.linkedList.episodes.length < 2) {
    metaIntroStatus.textContent = canManage
      ? "Single episode (click Set to add)"
      : "Single episode";
  } else {
    metaIntroStatus.textContent = "Not detected yet";
  }

  introStartInput.value = validIntro ? formatTime(ep.intro_start_sec) : "";
  introEndInput.value = validIntro ? formatTime(ep.intro_end_sec) : "";

  lastSkipVisible = null;
  updateSeekIntroHighlight();
  updateSkipIntroVisibility();
}

function syncEpisodeIntroFromLinkedList() {
  if (!state.linkedList || !state.currentEpisode) return;
  const updated = getEpisodeById(state.currentEpisode.id);
  if (updated) {
    state.currentEpisode = updated;
  }
  refreshIntroUI();
  callbacks.onIntroUpdated();
}

function applyShowIntroResponse(data) {
  if (data.show) state.activeShow = data.show;
  if (data.linked_list) setLinkedList(data.linked_list);
  syncEpisodeIntroFromLinkedList();
}

function notifyScanResult(res, { silent = false } = {}) {
  if (res.error) {
    if (!silent) showToast(`Intro detection failed: ${res.error}`);
    return;
  }
  const detectedCount = res.detected_count || 0;
  if (detectedCount > 0) {
    showToast(
      `Detected intro on ${pluralize(detectedCount, "episode")} (${res.method || "auto"})`,
      "success"
    );
  } else if (!silent) {
    showToast("No shared intro found — click Set to mark it manually.");
  }
}

function formatStatusText(status) {
  if (status?.ffmpeg_downloading) {
    const pct =
      typeof status.ffmpeg_progress === "number" && Number.isFinite(status.ffmpeg_progress)
        ? Math.round(status.ffmpeg_progress)
        : null;
    return pct !== null
      ? `Downloading audio engine (${pct}%)…`
      : "Downloading audio engine…";
  }
  const phase = status?.phase || "";
  const total = Number(status?.total) || 0;
  const completed = Number(status?.completed) || 0;
  if (total > 0 && completed > 0) {
    const base = phase || "Analyzing episodes";
    if (base.includes(`${completed}/${total}`) || /\(\s*\d+\s*\/\s*\d+\s*\)/.test(base)) {
      return base;
    }
    return `${base} (${completed}/${total})`;
  }
  return phase || "Analyzing episodes…";
}

async function pollIntroStatus(
  showId,
  { token, silent = false, initialStatus = null } = {}
) {
  setScanningState(true);
  let lastDetectedCount = Number(initialStatus?.detected_count) || 0;
  if (initialStatus) {
    refreshIntroUI(formatStatusText(initialStatus));
  }

  try {
    let firstPoll = !initialStatus;
    while (!isScanCancelled(token, showId)) {
      if (!firstPoll) {
        await new Promise((resolve) => setTimeout(resolve, POLL_INTERVAL_MS));
        if (isScanCancelled(token, showId)) return;
      }
      firstPoll = false;

      const status = await api(`/api/shows/${encodePath(showId)}/intro-status`);
      if (isScanCancelled(token, showId)) return;

      if (status.scanning) {
        const curDetected = Number(status.detected_count) || 0;
        if (curDetected > lastDetectedCount) {
          lastDetectedCount = curDetected;
          try {
            const data = await api(`/api/shows/${encodePath(showId)}`);
            if (isScanCancelled(token, showId)) return;
            applyShowIntroResponse(data);
          } catch {
            // Non-fatal; final poll will reconcile full show state
          }
        }
        refreshIntroUI(formatStatusText(status));
        continue;
      }

      const data = await api(`/api/shows/${encodePath(showId)}`);
      if (isScanCancelled(token, showId)) return;
      applyShowIntroResponse(data);
      notifyScanResult(status, { silent });
      return;
    }
  } catch (err) {
    if (err.status === 401 && state.authEnabled) return;
    if (!isScanCancelled(token, showId)) {
      refreshIntroUI();
      if (!silent) {
        showToast(`Intro detection failed: ${err.message}`);
      }
    }
  } finally {
    if (token === state.introScanToken) setScanningState(false);
  }
}

export async function syncIntroScanStatus(showId) {
  const token = ++state.introScanToken;

  try {
    const status = await api(`/api/shows/${encodePath(showId)}/intro-status`);
    if (isScanCancelled(token, showId)) return;

    if (status.scanning === true) {
      await pollIntroStatus(showId, { token, silent: true, initialStatus: status });
      return;
    }

    const eps = state.linkedList?.episodes || [];
    const canManage = state.activeShow?.can_manage !== false;
    if (!state.activeShow?.intro_scanned_at && !eps.some(hasValidIntro) && canManage) {
      await runIntroDetection(showId, { force: false, silent: true });
    }
  } catch {
    // Non-fatal if background intro status check fails
  }
}

async function runIntroDetection(showId, { force = false, silent = false } = {}) {
  const token = ++state.introScanToken;

  setScanningState(true);
  refreshIntroUI("Starting intro detection…");

  try {
    const res = await api(`/api/shows/${encodePath(showId)}/detect-intros`, {
      method: "POST",
      body: JSON.stringify({ force }),
    });
    if (isScanCancelled(token, showId)) return;

    if (res.scanning === true) {
      await pollIntroStatus(showId, { token, silent, initialStatus: res });
      return;
    }

    applyShowIntroResponse(res);
    notifyScanResult(res, { silent });
  } catch (err) {
    if (err.status === 401 && state.authEnabled) return;
    if (!isScanCancelled(token, showId)) {
      refreshIntroUI();
      if (!silent) showToast(`Intro detection failed: ${err.message}`);
    }
  } finally {
    if (token === state.introScanToken) setScanningState(false);
  }
}

async function saveManualIntro() {
  const ep = state.currentEpisode;
  if (!ep) return false;
  const { introEditorError, introStartInput, introEndInput } = getDom();
  setError(introEditorError, "");

  const startSec = parseTimeInput(introStartInput.value);
  const endSec = parseTimeInput(introEndInput.value);
  if (startSec === null || endSec === null || endSec <= startSec + 1) {
    setError(introEditorError, "Enter valid start & end times (e.g. 0:30 and 1:30).");
    return false;
  }

  try {
    const res = await api(`/api/episodes/${encodePath(ep.id)}/intro`, {
      method: "PATCH",
      body: JSON.stringify({ intro_start_sec: startSec, intro_end_sec: endSec }),
    });
    updateEpisodeInState(res.episode);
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
    getDom().introEditorBar.classList.add("hidden");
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
    detectIntrosBtn,
    toggleIntroEditorBtn,
  } = getDom();
  const skipIntroBtn = byId("skipIntroBtn");

  skipIntroBtn.addEventListener("click", (ev) => {
    ev.stopPropagation();
    skipIntroBtn.blur();
    skipIntro();
  });

  detectIntrosBtn.addEventListener("click", () => {
    if (!state.activeShow || state.introScanning || state.activeShow.can_manage === false) return;
    runIntroDetection(state.activeShow.id, { force: false, silent: false });
  });

  toggleIntroEditorBtn.addEventListener("click", () => {
    const willOpen = introEditorBar.classList.contains("hidden");
    introEditorBar.classList.toggle("hidden");
    setError(introEditorError, "");
    if (willOpen && state.currentEpisode) {
      const ep = state.currentEpisode;
      const valid = hasValidIntro(ep);
      const curTime = getEffectiveTime(videoPlayer);
      introStartInput.value = formatTime(valid ? ep.intro_start_sec : curTime);
      introEndInput.value = formatTime(valid ? ep.intro_end_sec : curTime + 60);
      introStartInput.focus();
    }
  });

  byId("closeIntroEditorBtn").addEventListener("click", () => {
    introEditorBar.classList.add("hidden");
  });

  byId("markIntroStartBtn").addEventListener("click", () => {
    introStartInput.value = formatTime(getEffectiveTime(videoPlayer));
  });

  byId("markIntroEndBtn").addEventListener("click", () => {
    introEndInput.value = formatTime(getEffectiveTime(videoPlayer));
  });

  byId("saveIntroBtn").addEventListener("click", saveAndCloseEditor);

  byId("testIntroBtn").addEventListener("click", async () => {
    if (!(await saveManualIntro()) || !state.currentEpisode) return;
    const start = state.currentEpisode.intro_start_sec || 0;
    seekVideo(Math.max(0, start - 2), { autoPlay: true });
    updateSkipIntroVisibility();
  });

  for (const input of [introStartInput, introEndInput]) {
    input.addEventListener("keydown", (ev) => {
      if (ev.key === "Enter") saveAndCloseEditor();
    });
  }

  byId("clearIntroBtn").addEventListener("click", async () => {
    const ep = state.currentEpisode;
    if (!ep) return;
    try {
      const res = await api(`/api/episodes/${encodePath(ep.id)}/intro`, {
        method: "PATCH",
        body: JSON.stringify({ clear: true }),
      });
      updateEpisodeInState(res.episode);
      introEditorBar.classList.add("hidden");
      refreshIntroUI();
      callbacks.onIntroUpdated();
      showToast("Cleared intro for this episode");
    } catch (err) {
      showToast(`Failed to clear intro: ${err.message}`);
    }
  });
}
