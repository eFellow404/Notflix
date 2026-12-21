// Playback progress snapshotting, DOM progress bar updates, and persistence
// (plaintext REST / sendBeacon, offline IndexedDB, and zero-knowledge E2EE vault state).

import { api, byId, computeProgressPercent, encodePath } from "./utils.js";
import {
  getEffectiveDuration,
  getEffectiveTime,
  getEpisodeById,
  state,
  updateEpisodeInState,
} from "./state.js";
import { isEpisodeOffline, saveOfflineProgressLocal } from "./offline.js";
import { getVaultUserState, saveVaultUserState } from "./vault-api.js";

export function snapshotProgressPayload(watched = null) {
  const ep = state.currentEpisode;
  if (!ep) return null;
  const video = byId("videoPlayer");
  const pos = getEffectiveTime(video);
  const dur = getEffectiveDuration(video);
  const payload = {
    position_sec: Math.max(0, Number.isFinite(pos) ? pos : ep.position_sec),
    duration_sec: dur > 0 ? dur : null,
  };
  if (watched !== null) payload.watched = watched;
  return {
    epId: ep.id,
    vaultItemId: state.activeShow?.id || ep.show_id || null,
    endpoint: `/api/episodes/${encodePath(ep.id)}/progress`,
    payload,
  };
}

function applyVaultProgressLocal(itemId, epId, payload) {
  const curState = getVaultUserState(itemId);
  const prevEp = curState.episodes?.[epId] || {};
  const ep = getEpisodeById(epId) || state.currentEpisode;
  const dur =
    payload.duration_sec && payload.duration_sec > 0
      ? payload.duration_sec
      : prevEp.duration_sec || ep?.duration_sec || 0;
  const pos = Number.isFinite(payload.position_sec)
    ? Math.max(0, payload.position_sec)
    : prevEp.position_sec || 0;
  const watched =
    payload.watched !== undefined
      ? Boolean(payload.watched)
      : dur > 0 && pos >= dur * 0.9
        ? true
        : Boolean(prevEp.watched);
  const now = new Date().toISOString();
  const pct = computeProgressPercent(pos, dur, watched);

  const nextState = {
    ...curState,
    version: 1,
    current_episode_id: epId,
    last_watched_at: now,
    episodes: {
      ...(curState.episodes || {}),
      [epId]: {
        ...prevEp,
        position_sec: pos,
        duration_sec: dur,
        watched,
        updated_at: now,
      },
    },
  };
  state.vaultStateByItem.set(String(itemId), nextState);

  const updatedEp = updateEpisodeInState({
    id: epId,
    position_sec: pos,
    duration_sec: dur,
    watched,
    progress_percent: pct,
  });
  return { nextState, updatedEp };
}

function updateEpisodeProgressBarDOM(ep) {
  if (!ep) return;
  const bar = byId("episodeList")?.querySelector(
    `[data-ep-progress="${CSS.escape(String(ep.id))}"]`
  );
  if (bar) {
    bar.style.width = `${ep.progress_percent}%`;
    bar.classList.toggle("complete", Boolean(ep.watched));
  }
}

export function fireBackgroundProgressSave(snapshot) {
  if (!snapshot) return null;
  state.lastSavedAt = Date.now();
  if (state.e2eeEnabled) {
    if (snapshot.vaultItemId) {
      const { nextState } = applyVaultProgressLocal(
        snapshot.vaultItemId,
        snapshot.epId,
        snapshot.payload
      );
      if (state.offlineMode) {
        return saveOfflineProgressLocal(snapshot.epId, snapshot.payload, nextState, {
          queuePending: true,
        }).catch(() => null);
      }
      const epIsOffline = isEpisodeOffline(snapshot.epId);
      return saveVaultUserState(snapshot.vaultItemId, nextState, { useBeacon: true })
        .then(() => {
          if (epIsOffline) {
            return saveOfflineProgressLocal(snapshot.epId, snapshot.payload, nextState, {
              queuePending: false,
            }).catch(() => null);
          }
          return null;
        })
        .catch(() => {
          if (epIsOffline) {
            return saveOfflineProgressLocal(snapshot.epId, snapshot.payload, nextState, {
              queuePending: true,
            }).catch(() => null);
          }
          return null;
        });
    }
    return null;
  }
  if (state.offlineMode) {
    return saveOfflineProgressLocal(snapshot.epId, snapshot.payload).catch(() => null);
  }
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

  if (state.e2eeEnabled) {
    if (!snapshot.vaultItemId) return;
    const { nextState, updatedEp } = applyVaultProgressLocal(
      snapshot.vaultItemId,
      snapshot.epId,
      snapshot.payload
    );
    updateEpisodeProgressBarDOM(updatedEp);
    if (state.offlineMode) {
      await saveOfflineProgressLocal(snapshot.epId, snapshot.payload, nextState, {
        queuePending: true,
      }).catch(() => null);
      return;
    }
    const epIsOffline = isEpisodeOffline(snapshot.epId);
    try {
      await saveVaultUserState(snapshot.vaultItemId, nextState, { useBeacon });
      if (epIsOffline) {
        await saveOfflineProgressLocal(snapshot.epId, snapshot.payload, nextState, {
          queuePending: false,
        }).catch(() => null);
      }
    } catch {
      if (epIsOffline) {
        await saveOfflineProgressLocal(snapshot.epId, snapshot.payload, nextState, {
          queuePending: true,
        }).catch(() => null);
      }
      // Non-fatal during periodic saves
    }
    return;
  }

  if (state.offlineMode || isEpisodeOffline(snapshot.epId)) {
    const updatedLocal = await saveOfflineProgressLocal(snapshot.epId, snapshot.payload).catch(
      () => null
    );
    if (state.offlineMode) {
      if (updatedLocal) {
        updateEpisodeInState(updatedLocal);
        updateEpisodeProgressBarDOM(updatedLocal);
      }
      return;
    }
  }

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
    updateEpisodeProgressBarDOM(updated);
  } catch {
    // Non-fatal during periodic saves
  }
}
