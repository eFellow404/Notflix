// Local/plaintext media provider adapter backed by the Notflix REST API.

import { api, encodePath, parseErrorResponse } from "./utils.js";
import { state } from "./state.js";

export const localProvider = {
  mode: "local",

  capabilities: {
    get canUpload() {
      return Boolean(state.authEnabled);
    },
    canRescanFolder: true,
    canManageShows: true,
    canReorder: true,
    canDetectIntros: true,
    canEditIntro: true,
    canSaveOffline: true,
    get canServerRemux() {
      return Boolean(state.ffmpegAvailable);
    },
    canExportHistory: true,
    canUseServerPreview: true,
    usesVaultAuth: false,
  },

  async loadLibrary() {
    const data = await api("/api/shows");
    return data.shows || [];
  },

  async openShow(showId, { advanceNextImmediately = false, isMovie = false } = {}) {
    const encodedId = encodePath(showId);
    const data = await api(`/api/shows/${encodedId}?autosync=1`);
    const effectiveIsMovie = isMovie || data.show?.media_type === "movie";
    if (advanceNextImmediately && !effectiveIsMovie) {
      const nextData = await api(`/api/shows/${encodedId}/next`, {
        method: "POST",
        body: "{}",
      });
      if (nextData?.linked_list) {
        data.linked_list = nextData.linked_list;
      }
    }
    return data;
  },

  async updateShow(showId, { name, visibility } = {}) {
    const payload = state.authEnabled ? { name, visibility } : { name };
    await api(`/api/shows/${encodePath(showId)}`, {
      method: "PATCH",
      body: JSON.stringify(payload),
    });
  },

  async deleteShow(showId) {
    await api(`/api/shows/${encodePath(showId)}`, { method: "DELETE" });
  },

  async rescanShow(showId, { resetOrder = false } = {}) {
    return api(`/api/shows/${encodePath(showId)}/rescan`, {
      method: "POST",
      body: JSON.stringify({ reset_order: Boolean(resetOrder) }),
    });
  },

  async reorderEpisode(showId, epId, targetIdx) {
    return api(`/api/shows/${encodePath(showId)}/reorder`, {
      method: "POST",
      body: JSON.stringify({ episode_id: epId, target_index: targetIdx }),
    });
  },

  async resetSmartOrder(showId) {
    return localProvider.rescanShow(showId, { resetOrder: true });
  },

  async selectEpisode(showId, epId) {
    return api(`/api/shows/${encodePath(showId)}/select`, {
      method: "POST",
      body: JSON.stringify({ episode_id: epId }),
    });
  },

  async stepEpisode(showId, direction, _currentEp = null) {
    const dir = direction === "prev" ? "prev" : "next";
    return api(`/api/shows/${encodePath(showId)}/${dir}`, {
      method: "POST",
      body: "{}",
    });
  },

  async saveManualIntro(_showId, ep, spanOrNull, _opts = {}) {
    const body = spanOrNull
      ? {
          intro_start_sec: spanOrNull.startSec ?? spanOrNull.intro_start_sec,
          intro_end_sec: spanOrNull.endSec ?? spanOrNull.intro_end_sec,
        }
      : { clear: true };
    const res = await api(`/api/episodes/${encodePath(ep.id)}/intro`, {
      method: "PATCH",
      body: JSON.stringify(body),
    });
    return res?.episode ?? null;
  },

  async exportWatchHistory() {
    const res = await fetch("/api/library/export", { credentials: "same-origin" });
    if (!res.ok) {
      throw new Error(await parseErrorResponse(res, `Export failed (${res.status})`));
    }
    return res.blob();
  },

  async importWatchHistory(parsed) {
    return api("/api/library/import", {
      method: "POST",
      body: JSON.stringify(parsed),
    });
  },

  getPosterSource(show) {
    if (show?.offline_poster_url) {
      return { url: show.offline_poster_url, lazy: false, loadAsync: null };
    }
    if (show?.has_poster) {
      return {
        url: `/api/shows/${encodePath(show.id)}/poster`,
        lazy: true,
        loadAsync: null,
      };
    }
    return { url: null, lazy: false, loadAsync: null };
  },

  getEpisodeThumbSource(_showId, ep) {
    if (!ep?.id) {
      return { url: null, lazy: false, loadAsync: null };
    }
    return {
      url: `/api/episodes/${encodePath(ep.id)}/thumbnail`,
      lazy: true,
      loadAsync: null,
    };
  },

  getPreviewVideoUrl(ep) {
    return ep?.id ? `/api/episodes/${encodePath(ep.id)}/stream` : null;
  },
};
