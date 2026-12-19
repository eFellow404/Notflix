// Offline downloads facade: badge/modal UI and re-exports from store/download/playback modules.

import { byId, createProgressTrack, el, formatBytes, onById, showToast } from "./utils.js";
import { state } from "./state.js";
import { registerModal } from "./library-modals.js";
import {
  clearOfflineForCurrentScope,
  clearOfflineForScope,
  clearOfflineProfile,
  getOfflineCount,
  getOfflineOwnerScope,
  getOfflineShowIds,
  getStoredOfflineProfile,
  groupOfflineRecordsByShow,
  isEpisodeOffline,
  refreshOfflineCache,
  saveOfflineProfile,
  savedRecords,
  setOfflineStoreHooks,
} from "./offline-store.js";
import {
  cancelAllDownloads,
  cancelOfflineDownload,
  downloadQueue,
  getActiveDownload,
  getDownloadStatus,
  removeOfflineEpisode,
  saveEpisodeOffline,
  saveSeasonOffline,
  setOfflineDownloadHooks,
  toggleEpisodeOfflineAction,
  triggerFileDownload,
} from "./offline-download.js";
import {
  buildOfflineLibraryShows,
  buildOfflineShowData,
  resolveOfflinePlaybackSource,
  saveOfflineProgressLocal,
  syncPendingOfflineProgress,
} from "./offline-playback.js";

export {
  buildOfflineLibraryShows,
  buildOfflineShowData,
  cancelAllDownloads,
  cancelOfflineDownload,
  clearOfflineForCurrentScope,
  clearOfflineForScope,
  clearOfflineProfile,
  getDownloadStatus,
  getOfflineCount,
  getOfflineOwnerScope,
  getOfflineShowIds,
  getStoredOfflineProfile,
  isEpisodeOffline,
  refreshOfflineCache,
  removeOfflineEpisode,
  resolveOfflinePlaybackSource,
  saveEpisodeOffline,
  saveOfflineProfile,
  saveOfflineProgressLocal,
  saveSeasonOffline,
  syncPendingOfflineProgress,
  toggleEpisodeOfflineAction,
  triggerFileDownload,
};

let offlineModalHandle = null;
let offlineCallbacks = {
  onOfflineChanged: () => {},
  onPlayOfflineEpisode: async () => {},
};

export async function clearAllOfflineForCurrentScope() {
  cancelAllDownloads();
  await clearOfflineForCurrentScope();
}

export function updateOfflineBadgeUI() {
  const badge = byId("offlineCountBadge");
  const btn = byId("offlineBtn");
  if (!badge || !btn) return;
  const count = savedRecords.size;
  const inQueue = (getActiveDownload() ? 1 : 0) + downloadQueue.length;
  if (inQueue > 0) {
    badge.textContent = `${inQueue}↓`;
    badge.classList.remove("hidden");
    badge.classList.add("is-active");
  } else if (count > 0) {
    badge.textContent = String(count);
    badge.classList.remove("hidden", "is-active");
  } else {
    badge.classList.add("hidden");
    badge.classList.remove("is-active");
  }
}

function renderOfflineActiveQueue() {
  const box = byId("offlineQueueSection");
  const list = byId("offlineQueueList");
  if (!box || !list) return;

  const activeDownload = getActiveDownload();
  const items = [];
  if (activeDownload) items.push({ item: activeDownload, active: true });
  for (const q of downloadQueue) items.push({ item: q, active: false });

  if (items.length === 0) {
    box.classList.add("hidden");
    list.replaceChildren();
    return;
  }

  box.classList.remove("hidden");
  const frag = document.createDocumentFragment();
  for (const { item, active } of items) {
    const { episode: ep, show, receivedBytes, totalBytes } = item;
    const pct =
      active && totalBytes > 0 ? Math.min(99, Math.round((receivedBytes / totalBytes) * 100)) : 0;
    const statusLabel = active
      ? totalBytes > 0
        ? `${formatBytes(receivedBytes)} / ${formatBytes(totalBytes)} (${pct}%)`
        : `${formatBytes(receivedBytes)} saved…`
      : "Queued";

    frag.appendChild(
      el(
        "div",
        { className: "offline-item-row" },
        el(
          "div",
          { className: "offline-item-info" },
          el(
            "div",
            { className: "offline-item-title" },
            `${show?.name ? `${show.name} · ` : ""}${ep.display_code || ""} ${ep.title || ""}`.trim(),
          ),
          el("div", { className: "offline-item-meta" }, statusLabel),
          active ? createProgressTrack(pct || 12) : null,
        ),
        el(
          "button",
          {
            className: "btn btn-ghost btn-xs",
            type: "button",
            dataset: { cancelOfflineId: ep.id },
          },
          "Cancel",
        ),
      ),
    );
  }
  list.replaceChildren(frag);
}

async function renderStorageUsage() {
  const textEl = byId("offlineStorageText");
  const fillEl = byId("offlineStorageFill");
  const barEl = byId("offlineStorageBarWrap");
  if (!textEl) return;

  let localBytes = 0;
  for (const rec of savedRecords.values()) {
    localBytes += Number(rec.sizeBytes || 0);
  }

  if (navigator.storage?.estimate) {
    try {
      const est = await navigator.storage.estimate();
      const quota = Number(est.quota || 0);
      const usage = Number(est.usage || 0);
      if (quota > 0) {
        const pct = Math.max(0, Math.min(100, Math.round((usage / quota) * 100)));
        textEl.textContent = `${formatBytes(localBytes)} saved here · ${formatBytes(Math.max(0, quota - usage))} browser space free`;
        if (fillEl && barEl) {
          barEl.classList.remove("hidden");
          fillEl.style.width = `${pct}%`;
        }
        return;
      }
    } catch {
      // Fall through to simple display
    }
  }
  textEl.textContent = `${formatBytes(localBytes)} saved for offline viewing`;
  barEl?.classList.add("hidden");
}

function renderSavedGroup(showId, recs) {
  const firstDecoded = recs[0].isE2ee ? state.vaultItemsById.get(showId)?.metadata : null;
  const showName =
    firstDecoded?.name || recs[0].showName || (recs[0].isE2ee ? "Encrypted Media" : "Offline Media");
  const totalBytes = recs.reduce((acc, r) => acc + (r.sizeBytes || 0), 0);
  const groupBox = el(
    "div",
    { className: "offline-show-group" },
    el(
      "div",
      { className: "offline-show-header" },
      el("strong", null, showName),
      el("span", { className: "muted small" }, formatBytes(totalBytes)),
    ),
  );

  for (const rec of recs) {
    const epDecoded =
      rec.isE2ee && Array.isArray(firstDecoded?.episodes)
        ? firstDecoded.episodes.find((e) => e.id === rec.id)
        : null;
    const mediaType = firstDecoded?.media_type || rec.mediaType || "tv";
    const displayCode = epDecoded?.display_code || rec.displayCode || (rec.isE2ee ? "E2EE" : "EP");
    const title = epDecoded?.title || rec.title || (rec.isE2ee ? "Encrypted Episode" : "Episode");
    const label = mediaType === "movie" ? showName || title : `${displayCode} · ${title}`;
    groupBox.appendChild(
      el(
        "div",
        { className: "offline-item-row" },
        el(
          "div",
          { className: "offline-item-info" },
          el("div", { className: "offline-item-title" }, label),
          el("div", { className: "offline-item-meta" }, formatBytes(rec.sizeBytes || 0)),
        ),
        el(
          "div",
          { className: "offline-item-actions" },
          el(
            "button",
            {
              className: "btn btn-secondary btn-xs",
              type: "button",
              dataset: { playOfflineShow: showId, playOfflineEp: rec.id },
            },
            "▶ Play",
          ),
          el(
            "button",
            {
              className: "btn btn-ghost btn-xs",
              type: "button",
              title: "Save video file to device",
              dataset: { exportOfflineEp: rec.id },
            },
            "⤓",
          ),
          el(
            "button",
            {
              className: "btn btn-danger btn-xs",
              type: "button",
              title: "Delete offline copy",
              dataset: { removeOfflineEp: rec.id },
            },
            "✕",
          ),
        ),
      ),
    );
  }
  return groupBox;
}

export function renderOfflineModal() {
  if (!offlineModalHandle?.isOpen()) return;
  const connBadge = byId("offlineConnBadge");
  if (connBadge) {
    connBadge.textContent = state.offlineMode ? "Offline Mode" : "Online";
    connBadge.classList.toggle("pill-accent", state.offlineMode);
  }

  renderOfflineActiveQueue();
  void renderStorageUsage();

  const listEl = byId("offlineSavedList");
  const emptyEl = byId("offlineEmptyState");
  const clearBtn = byId("clearAllOfflineBtn");
  if (!listEl || !emptyEl) return;

  if (clearBtn) {
    clearBtn.disabled =
      savedRecords.size === 0 && !getActiveDownload() && downloadQueue.length === 0;
  }

  if (savedRecords.size === 0) {
    emptyEl.classList.remove("hidden");
    listEl.replaceChildren();
    return;
  }

  emptyEl.classList.add("hidden");
  const frag = document.createDocumentFragment();
  for (const [showId, recs] of groupOfflineRecordsByShow().entries()) {
    frag.appendChild(renderSavedGroup(showId, recs));
  }
  listEl.replaceChildren(frag);
}

export function openOfflineModal() {
  offlineModalHandle?.open();
  renderOfflineModal();
}

function handleOfflineChanged() {
  updateOfflineBadgeUI();
  renderOfflineModal();
  offlineCallbacks.onOfflineChanged();
}

function handleOfflineProgressTick() {
  updateOfflineBadgeUI();
  renderOfflineActiveQueue();
  offlineCallbacks.onOfflineChanged({ progressOnly: true });
}

setOfflineStoreHooks({ onRefreshed: handleOfflineChanged });
setOfflineDownloadHooks({
  onChanged: handleOfflineChanged,
  onProgressTick: handleOfflineProgressTick,
  onOpenModal: openOfflineModal,
});

export async function initOffline(hooks = {}) {
  offlineCallbacks = { ...offlineCallbacks, ...hooks };
  offlineModalHandle = registerModal({
    backdropId: "offlineModalBackdrop",
    closeIds: ["closeOfflineModalBtn", "closeOfflineFooterBtn"],
  });

  onById("offlineBtn", "click", openOfflineModal);

  onById("offlineQueueList", "click", (ev) => {
    const cancelBtn = ev.target.closest("[data-cancel-offline-id]");
    if (cancelBtn) {
      cancelOfflineDownload(cancelBtn.dataset.cancelOfflineId);
    }
  });

  onById("offlineSavedList", "click", async (ev) => {
    const playBtn = ev.target.closest("[data-play-offline-ep]");
    if (playBtn) {
      const showId = playBtn.dataset.playOfflineShow;
      const epId = playBtn.dataset.playOfflineEp;
      offlineModalHandle?.close();
      await offlineCallbacks.onPlayOfflineEpisode(showId, epId);
      return;
    }

    const exportBtn = ev.target.closest("[data-export-offline-ep]");
    if (exportBtn) {
      const rec = savedRecords.get(exportBtn.dataset.exportOfflineEp);
      if (rec) {
        await triggerFileDownload({ id: rec.id, filename: rec.filename, title: rec.title });
      }
      return;
    }

    const removeBtn = ev.target.closest("[data-remove-offline-ep]");
    if (removeBtn) {
      await removeOfflineEpisode(removeBtn.dataset.removeOfflineEp);
      showToast("Removed offline copy.");
    }
  });

  onById("clearAllOfflineBtn", "click", async () => {
    await clearAllOfflineForCurrentScope();
    showToast("Cleared all offline downloads.");
  });

  await refreshOfflineCache();
}
