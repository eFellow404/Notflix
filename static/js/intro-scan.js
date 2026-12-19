// Intro/outro detection polling (plaintext server & zero-knowledge E2EE browser scan).

import { api, encodePath, showToast } from "./utils.js";
import { getEpisodeById, setLinkedList, state } from "./state.js";
import { runBrowserIntroDetection } from "./client-media.js";
import {
  buildVaultShowData,
  decryptVaultSubtitles,
  ensureSwKeyForBlob,
  getVaultBlobMeta,
  getVaultItemEntry,
  saveVaultItemMetadata,
} from "./vault-api.js";

const POLL_INTERVAL_MS = 1200;

let scanHooks = {
  setScanningState: () => {},
  refreshIntroUI: () => {},
  onIntroUpdated: () => {},
};

export function configureIntroScan(hooks = {}) {
  scanHooks = { ...scanHooks, ...hooks };
}

function isScanCancelled(token, showId) {
  return token !== state.introScanToken || !state.activeShow || state.activeShow.id !== showId;
}

function syncEpisodeIntroFromLinkedList() {
  if (!state.linkedList || !state.currentEpisode) return;
  const updated = getEpisodeById(state.currentEpisode.id);
  if (updated) {
    state.currentEpisode = updated;
  }
  scanHooks.refreshIntroUI();
  scanHooks.onIntroUpdated();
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
    showToast("Intro detected", "success");
  } else if (!silent) {
    showToast("No shared intro found — click Intro to mark it manually.");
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
  return phase || "Scanning…";
}

async function pollIntroStatus(
  showId,
  { token, silent = false, initialStatus = null } = {}
) {
  scanHooks.setScanningState(true);
  let lastDetectedCount = Number(initialStatus?.detected_count) || 0;
  if (initialStatus) {
    scanHooks.refreshIntroUI(formatStatusText(initialStatus));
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
        scanHooks.refreshIntroUI(formatStatusText(status));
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
      scanHooks.refreshIntroUI();
      if (!silent) {
        showToast(`Intro detection failed: ${err.message}`);
      }
    }
  } finally {
    if (token === state.introScanToken) {
      scanHooks.setScanningState(false);
      scanHooks.refreshIntroUI();
    }
  }
}

export async function syncIntroScanStatus(showId) {
  if (state.e2eeEnabled) return;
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
    if (!state.activeShow?.intro_scanned_at && eps.length >= 2 && canManage) {
      await runIntroDetection(showId, { force: false, silent: true });
    }
  } catch {
    // Non-fatal if background intro status check fails
  }
}

async function prepareE2eeScanInputs(showId, metaEps, token) {
  const inputs = [];
  for (const ep of metaEps) {
    if (isScanCancelled(token, showId)) return null;
    if (!ep?.blob_id) continue;
    const blobMeta = getVaultBlobMeta(showId, ep.blob_id);
    await ensureSwKeyForBlob(showId, blobMeta, ep.mime_type || "video/mp4");

    const decryptedSubs =
      Array.isArray(ep.subtitles) && ep.subtitles.length > 0
        ? await decryptVaultSubtitles(showId, ep.subtitles)
        : [];
    const subtitleVtts = decryptedSubs.map((s) => s.vttText);

    inputs.push({
      id: ep.id,
      season: ep.season ?? 1,
      durationSec: ep.duration_sec || 0,
      fileOrUrl: `/e2ee-media/${encodeURIComponent(ep.blob_id)}`,
      chapters: Array.isArray(ep.chapters) ? ep.chapters : null,
      subtitleVtts,
    });
  }
  return inputs;
}

function mergeE2eeIntroResults(metaEps, resultMap) {
  let detectedCount = 0;
  const nextEps = metaEps.map((ep) => {
    const r = resultMap.get(String(ep.id));
    if (!r) return ep;
    const hasIntro = r.intro_start_sec !== null && r.intro_end_sec !== null;
    if (hasIntro) detectedCount += 1;
    return {
      ...ep,
      intro_start_sec: hasIntro ? r.intro_start_sec : ep.intro_start_sec ?? null,
      intro_end_sec: hasIntro ? r.intro_end_sec : ep.intro_end_sec ?? null,
      intro_confidence: hasIntro ? r.intro_confidence ?? null : ep.intro_confidence ?? null,
      intro_source: hasIntro ? r.intro_source || "visual" : ep.intro_source || "none",
      outro_start_sec:
        r.outro_start_sec !== null && r.outro_start_sec !== undefined
          ? r.outro_start_sec
          : ep.outro_start_sec ?? null,
      outro_source:
        r.outro_start_sec !== null && r.outro_start_sec !== undefined
          ? r.outro_source || "visual"
          : ep.outro_source || "none",
    };
  });
  return { nextEps, detectedCount };
}

async function runE2eeIntroDetection(showId, { token, silent = false } = {}) {
  const entry = getVaultItemEntry(showId);
  const metaEps = Array.isArray(entry?.metadata?.episodes) ? entry.metadata.episodes : [];
  if (!entry || metaEps.length < 2) return;

  scanHooks.setScanningState(true);
  scanHooks.refreshIntroUI("Preparing encrypted scan…");

  try {
    const inputs = await prepareE2eeScanInputs(showId, metaEps, token);
    if (!inputs || isScanCancelled(token, showId)) return;

    const resultMap = await runBrowserIntroDetection(inputs, {
      enableAudio: false,
      enableVisualFallback: true,
      onProgress: ({ stage, current, total }) => {
        if (isScanCancelled(token, showId)) return;
        scanHooks.refreshIntroUI(`Scanning ${stage} (${current}/${total})…`);
      },
    });
    if (isScanCancelled(token, showId)) return;

    const { nextEps, detectedCount } = mergeE2eeIntroResults(metaEps, resultMap);
    await saveVaultItemMetadata(showId, {
      ...entry.metadata,
      intro_scanned_at: new Date().toISOString(),
      episodes: nextEps,
    });
    const data = await buildVaultShowData(showId);
    if (isScanCancelled(token, showId)) return;
    applyShowIntroResponse(data);
    notifyScanResult({ detected_count: detectedCount }, { silent });
  } catch (err) {
    if (!isScanCancelled(token, showId)) {
      scanHooks.refreshIntroUI();
      if (!silent) showToast(`Intro detection failed: ${err.message}`);
    }
  } finally {
    if (token === state.introScanToken) {
      scanHooks.setScanningState(false);
      scanHooks.refreshIntroUI();
    }
  }
}

export async function runIntroDetection(showId, { force = false, silent = false } = {}) {
  const token = ++state.introScanToken;
  if (state.e2eeEnabled) {
    await runE2eeIntroDetection(showId, { token, silent });
    return;
  }

  scanHooks.setScanningState(true);
  scanHooks.refreshIntroUI("Scanning…");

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
      scanHooks.refreshIntroUI();
      if (!silent) showToast(`Intro detection failed: ${err.message}`);
    }
  } finally {
    if (token === state.introScanToken) {
      scanHooks.setScanningState(false);
      scanHooks.refreshIntroUI();
    }
  }
}
