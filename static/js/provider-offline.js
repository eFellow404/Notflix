// Offline media provider adapter backed by browser Cache Storage & IndexedDB.

import { getEpisodeById, state } from "./state.js";
import { buildOfflineLibraryShows, buildOfflineShowData } from "./offline-playback.js";

function unavailableOffline() {
  return Promise.reject(new Error("Unavailable in Offline Mode."));
}

export const offlineProvider = {
  mode: "offline",

  capabilities: {
    canUpload: false,
    canRescanFolder: false,
    canManageShows: false,
    canReorder: false,
    canDetectIntros: false,
    canEditIntro: false,
    canSaveOffline: false,
    canServerRemux: false,
    canExportHistory: false,
    canUseServerPreview: false,
    usesVaultAuth: false,
  },

  async loadLibrary() {
    return buildOfflineLibraryShows();
  },

  async openShow(showId, _opts = {}) {
    return buildOfflineShowData(showId);
  },

  updateShow(_showId, _patch) {
    return unavailableOffline();
  },

  deleteShow(_showId) {
    return unavailableOffline();
  },

  rescanShow(_showId, _opts) {
    return unavailableOffline();
  },

  reorderEpisode(_showId, _epId, _targetIdx) {
    return unavailableOffline();
  },

  resetSmartOrder(_showId) {
    return unavailableOffline();
  },

  async selectEpisode(_showId, epId) {
    if (state.linkedList) {
      state.linkedList.current_id = epId;
    }
    return { episode: getEpisodeById(epId) };
  },

  async stepEpisode(_showId, direction, currentEp = state.currentEpisode) {
    const isNext = direction !== "prev";
    const ep = currentEp || state.currentEpisode;
    const targetId = isNext ? ep?.next_id : ep?.prev_id;
    const target = getEpisodeById(targetId);
    if (!target) {
      return { episode: null };
    }
    if (state.linkedList) {
      state.linkedList.current_id = target.id;
    }
    return { episode: target };
  },

  saveManualIntro(_showId, _ep, _spanOrNull, _opts) {
    return unavailableOffline();
  },

  exportWatchHistory() {
    return unavailableOffline();
  },

  importWatchHistory(_parsed) {
    return unavailableOffline();
  },

  getPosterSource(show) {
    return { url: show?.offline_poster_url || null, lazy: false, loadAsync: null };
  },

  getEpisodeThumbSource(_showId, _ep) {
    return { url: null, lazy: false, loadAsync: null };
  },

  getPreviewVideoUrl(ep) {
    if (state.e2eeEnabled && ep?.blob_id) {
      return `/e2ee-media/${encodeURIComponent(ep.blob_id)}`;
    }
    return null;
  },
};
