// Zero-knowledge E2EE vault media provider adapter.

import { getEpisodeById, state } from "./state.js";
import { orderSelectedFiles } from "./client-media.js";
import {
  buildVaultShowData,
  deleteVaultItem,
  ensureVaultPosterUrl,
  ensureVaultThumbUrl,
  exportVaultWatchHistoryJson,
  getVaultItemEntry,
  getVaultUserState,
  importVaultWatchHistoryJson,
  loadVaultLibrary,
  saveVaultItemMetadata,
  saveVaultUserState,
  setVaultCurrentEpisode,
  updateVaultItemMeta,
} from "./vault-api.js";

export const e2eeProvider = {
  mode: "e2ee",

  capabilities: {
    canUpload: true,
    canRescanFolder: false,
    canManageShows: true,
    canReorder: true,
    canDetectIntros: true,
    canEditIntro: true,
    canSaveOffline: true,
    canServerRemux: false,
    canExportHistory: true,
    canUseServerPreview: false,
    usesVaultAuth: true,
  },

  async loadLibrary() {
    return loadVaultLibrary();
  },

  async openShow(showId, { advanceNextImmediately = false, isMovie = false } = {}) {
    const data = await buildVaultShowData(showId);
    const effectiveIsMovie = isMovie || data.show?.media_type === "movie";
    if (advanceNextImmediately && !effectiveIsMovie && data.linked_list) {
      const episodes = data.linked_list.episodes || [];
      const curEp = episodes.find((e) => e.id === data.linked_list.current_id);
      if (curEp?.next_id) {
        data.linked_list.current_id = curEp.next_id;
      }
    }
    return data;
  },

  async updateShow(showId, { name, visibility } = {}) {
    await updateVaultItemMeta(showId, { name, visibility });
  },

  async deleteShow(showId) {
    await deleteVaultItem(showId);
  },

  async rescanShow(_showId, _opts = {}) {
    return null;
  },

  async reorderEpisode(showId, epId, targetIdx) {
    const entry = getVaultItemEntry(showId);
    if (!entry || !Array.isArray(entry.metadata?.episodes)) {
      throw new Error("Vault item is not loaded.");
    }
    const nextEps = [...entry.metadata.episodes];
    const fromIdx = nextEps.findIndex((e) => e.id === epId);
    if (fromIdx < 0) {
      throw new Error("Episode not found in vault item.");
    }
    const [moved] = nextEps.splice(fromIdx, 1);
    const clampedTarget = Math.max(0, Math.min(nextEps.length, targetIdx));
    nextEps.splice(clampedTarget, 0, moved);
    const nextMeta = { ...entry.metadata, manual_order: true, episodes: nextEps };
    await saveVaultItemMetadata(showId, nextMeta);
    return buildVaultShowData(showId);
  },

  async resetSmartOrder(showId) {
    const entry = getVaultItemEntry(showId);
    const metaEps = Array.isArray(entry?.metadata?.episodes) ? entry.metadata.episodes : [];
    if (!entry || metaEps.length === 0) {
      throw new Error("Vault item has no episodes to reorder.");
    }

    const ordered = await orderSelectedFiles(
      metaEps.map((ep) => ({
        relative_path: ep.relative_path || ep.filename || ep.id,
        file_size: Number(ep.file_size) || 0,
      }))
    );
    const byRel = new Map(
      metaEps.map((ep) => [String(ep.relative_path || ep.filename || ep.id), ep])
    );
    const usedIds = new Set();
    const nextEps = [];
    for (const item of Array.isArray(ordered) ? ordered : []) {
      const existing = byRel.get(String(item.relative_path || ""));
      if (!existing || usedIds.has(existing.id)) continue;
      usedIds.add(existing.id);
      nextEps.push({
        ...existing,
        title: item.title ?? existing.title,
        season: item.season ?? existing.season,
        episode_number: item.episode_number ?? existing.episode_number,
        disc: item.disc ?? existing.disc,
        is_extra: item.is_extra !== undefined ? Boolean(item.is_extra) : existing.is_extra,
        display_code: item.display_code ?? existing.display_code,
      });
    }
    for (const ep of metaEps) {
      if (!usedIds.has(ep.id)) nextEps.push(ep);
    }

    await saveVaultItemMetadata(showId, {
      ...entry.metadata,
      manual_order: false,
      episodes: nextEps,
    });
    return buildVaultShowData(showId);
  },

  async selectEpisode(showId, epId) {
    if (state.linkedList) {
      state.linkedList.current_id = epId;
    }
    if (showId && epId) {
      void setVaultCurrentEpisode(showId, epId).catch(() => {});
    }
    return { episode: getEpisodeById(epId) };
  },

  async stepEpisode(showId, direction, currentEp = state.currentEpisode) {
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
    if (showId) {
      void setVaultCurrentEpisode(showId, target.id).catch(() => {});
    }
    return { episode: target };
  },

  async saveManualIntro(showId, ep, spanOrNull, { canManage = true } = {}) {
    const itemId = showId || ep?.show_id;
    if (!itemId) {
      throw new Error("Missing vault item ID.");
    }

    const curState = getVaultUserState(itemId);
    const nextEpState = { ...(curState.episodes?.[ep.id] || {}) };
    let metaPatch;
    let uiPatch;

    if (spanOrNull) {
      const startSec = spanOrNull.startSec ?? spanOrNull.intro_start_sec;
      const endSec = spanOrNull.endSec ?? spanOrNull.intro_end_sec;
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

    if (canManage) {
      const entry = getVaultItemEntry(itemId);
      if (entry && Array.isArray(entry.metadata?.episodes)) {
        const nextEps = entry.metadata.episodes.map((e) =>
          e.id === ep.id ? { ...e, ...metaPatch } : e
        );
        await saveVaultItemMetadata(itemId, { ...entry.metadata, episodes: nextEps });
      }
    }

    return uiPatch;
  },

  async exportWatchHistory() {
    const data = exportVaultWatchHistoryJson();
    return new Blob([JSON.stringify(data, null, 2)], { type: "application/json" });
  },

  async importWatchHistory(parsed) {
    return importVaultWatchHistoryJson(parsed);
  },

  getPosterSource(show) {
    if (show?.offline_poster_url) {
      return { url: show.offline_poster_url, lazy: false, loadAsync: null };
    }
    const cachedUrl = show?.id ? state.vaultPosterUrls.get(show.id) : null;
    if (cachedUrl) {
      return { url: cachedUrl, lazy: false, loadAsync: null };
    }
    if (show?.has_poster && show?.id) {
      return {
        url: null,
        lazy: false,
        loadAsync: () => ensureVaultPosterUrl(show.id),
      };
    }
    return { url: null, lazy: false, loadAsync: null };
  },

  getEpisodeThumbSource(showId, ep) {
    if (!ep?.thumb_blob_id) {
      return { url: null, lazy: false, loadAsync: null };
    }
    const cachedUrl = state.vaultThumbUrls.get(ep.thumb_blob_id);
    if (cachedUrl) {
      return { url: cachedUrl, lazy: false, loadAsync: null };
    }
    const itemId = showId || ep.show_id;
    if (!itemId) {
      return { url: null, lazy: false, loadAsync: null };
    }
    return {
      url: null,
      lazy: false,
      loadAsync: () => ensureVaultThumbUrl(itemId, ep.thumb_blob_id),
    };
  },

  getPreviewVideoUrl(ep) {
    return ep?.blob_id ? `/e2ee-media/${encodeURIComponent(ep.blob_id)}` : null;
  },
};
