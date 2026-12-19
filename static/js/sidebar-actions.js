// Episode sidebar action handlers: offline toggling, manual reordering, episode selection,
// folder rescanning, and smart-sort restoration (plaintext & zero-knowledge E2EE).

import { api, encodePath, onById, showToast, withButtonBusy } from "./utils.js";
import { findGroupKeyForEpisode } from "./seasons.js";
import { getEpisodeById, setLinkedList, state } from "./state.js";
import { saveSeasonOffline, toggleEpisodeOfflineAction } from "./offline.js";
import { orderSelectedFiles } from "./client-media.js";
import {
  buildVaultShowData,
  getVaultItemEntry,
  saveVaultItemMetadata,
  setVaultCurrentEpisode,
} from "./vault-api.js";

let actionHooks = {
  renderSeasonSidebar: () => {},
  renderFilteredEpisodeList: () => {},
  syncLinkedListState: () => {},
  onBeforeEpisodeSwitch: async () => {},
  onEpisodeSelected: () => {},
  scheduleSearchRender: () => {},
};

function applyRescanResult(res) {
  state.activeShow = res.show;
  actionHooks.syncLinkedListState(res.linked_list, {
    currentId: res.linked_list?.current_id,
    notifyLinks: true,
  });
  actionHooks.renderSeasonSidebar();
}

async function handleReorderEpisode(epId, targetIdx) {
  try {
    if (state.e2eeEnabled) {
      const itemId = state.activeShow.id;
      const entry = getVaultItemEntry(itemId);
      if (!entry || !Array.isArray(entry.metadata?.episodes)) return;
      const nextEps = [...entry.metadata.episodes];
      const fromIdx = nextEps.findIndex((e) => e.id === epId);
      if (fromIdx < 0) return;
      const [moved] = nextEps.splice(fromIdx, 1);
      const clampedTarget = Math.max(0, Math.min(nextEps.length, targetIdx));
      nextEps.splice(clampedTarget, 0, moved);
      const nextMeta = { ...entry.metadata, manual_order: true, episodes: nextEps };
      await saveVaultItemMetadata(itemId, nextMeta);
      const data = await buildVaultShowData(itemId);
      state.activeShow = data.show;
      actionHooks.syncLinkedListState(data.linked_list, { notifyLinks: true });
      actionHooks.renderSeasonSidebar();
    } else {
      const res = await api(`/api/shows/${encodePath(state.activeShow.id)}/reorder`, {
        method: "POST",
        body: JSON.stringify({ episode_id: epId, target_index: targetIdx }),
      });
      state.activeShow.manual_order = true;
      actionHooks.syncLinkedListState(res.linked_list, { notifyLinks: true });
      actionHooks.renderSeasonSidebar();
    }
  } catch (err) {
    showToast(`Reorder failed: ${err.message}`);
  }
}

async function handleSelectEpisode(epId) {
  if (state.currentEpisode && state.currentEpisode.id === epId) return;
  await actionHooks.onBeforeEpisodeSwitch();
  if (state.offlineMode || state.e2eeEnabled) {
    if (state.linkedList) state.linkedList.current_id = epId;
    if (state.e2eeEnabled && !state.offlineMode && state.activeShow?.id) {
      void setVaultCurrentEpisode(state.activeShow.id, epId).catch(() => {});
    }
    const ep = getEpisodeById(epId);
    if (ep) actionHooks.onEpisodeSelected(ep);
    return;
  }
  try {
    const res = await api(`/api/shows/${encodePath(state.activeShow.id)}/select`, {
      method: "POST",
      body: JSON.stringify({ episode_id: epId }),
    });
    setLinkedList(res.linked_list);
    actionHooks.onEpisodeSelected(res.episode);
  } catch (err) {
    showToast(`Failed to switch episode: ${err.message}`);
  }
}

async function handleEpisodeListClick(ev) {
  const offlineBtn = ev.target.closest("[data-offline-ep]");
  if (offlineBtn) {
    ev.stopPropagation();
    const ep = getEpisodeById(offlineBtn.dataset.offlineEp);
    if (ep) toggleEpisodeOfflineAction(ep, state.activeShow);
    return;
  }

  const moveBtn = ev.target.closest("[data-move-ep]");
  if (moveBtn) {
    ev.stopPropagation();
    if (moveBtn.disabled) return;
    await handleReorderEpisode(moveBtn.dataset.moveEp, Number(moveBtn.dataset.targetIdx));
    return;
  }

  const card = ev.target.closest("[data-select-ep]");
  if (card) {
    await handleSelectEpisode(card.dataset.selectEp);
  }
}

async function handleResetSmartSort() {
  if (state.e2eeEnabled) {
    const itemId = state.activeShow.id;
    const entry = getVaultItemEntry(itemId);
    const metaEps = Array.isArray(entry?.metadata?.episodes) ? entry.metadata.episodes : [];
    if (!entry || metaEps.length === 0) return;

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

    await saveVaultItemMetadata(itemId, {
      ...entry.metadata,
      manual_order: false,
      episodes: nextEps,
    });
    const data = await buildVaultShowData(itemId);
    applyRescanResult(data);
  } else {
    const res = await api(`/api/shows/${encodePath(state.activeShow.id)}/rescan`, {
      method: "POST",
      body: JSON.stringify({ reset_order: true }),
    });
    applyRescanResult(res);
  }
  showToast("Restored automatic episode order", "success");
}

export function bindSidebarActions(hooks = {}) {
  actionHooks = { ...actionHooks, ...hooks };

  onById("seasonTabs", "click", (ev) => {
    const btn = ev.target.closest("[data-season-key]");
    if (!btn) return;
    state.activeGroupKey = btn.dataset.seasonKey;
    actionHooks.renderSeasonSidebar();
  });

  onById("episodeList", "click", handleEpisodeListClick);

  const seasonSelect = onById("seasonSelect", "change", () => {
    state.activeGroupKey = seasonSelect.value;
    actionHooks.renderSeasonSidebar();
  });

  onById("prevSeasonBtn", "click", () => {
    const idx = state.episodeGroups.findIndex((g) => g.key === state.activeGroupKey);
    if (idx > 0) {
      state.activeGroupKey = state.episodeGroups[idx - 1].key;
      actionHooks.renderSeasonSidebar();
    }
  });

  onById("nextSeasonBtn", "click", () => {
    const idx = state.episodeGroups.findIndex((g) => g.key === state.activeGroupKey);
    if (idx >= 0 && idx < state.episodeGroups.length - 1) {
      state.activeGroupKey = state.episodeGroups[idx + 1].key;
      actionHooks.renderSeasonSidebar();
    }
  });

  onById("jumpToCurrentBtn", "click", () => {
    if (!state.currentEpisode) return;
    state.activeGroupKey = findGroupKeyForEpisode(state.episodeGroups, state.currentEpisode.id);
    actionHooks.renderSeasonSidebar({ scrollToActive: true });
  });

  const episodeSearchInput = onById("episodeSearchInput", "input", () => {
    state.episodeQuery = episodeSearchInput.value;
    actionHooks.scheduleSearchRender();
  });

  onById("downloadSeasonBtn", "click", () => {
    if (!state.activeShow || !state.linkedList) return;
    const groups = state.episodeGroups || [];
    const activeGroup = groups.find((g) => g.key === state.activeGroupKey) || groups[0] || null;
    const eps = activeGroup ? activeGroup.episodes : state.linkedList.episodes || [];
    saveSeasonOffline(eps, state.activeShow);
  });

  onById("toggleReorderBtn", "click", () => {
    state.reorderMode = !state.reorderMode;
    actionHooks.renderSeasonSidebar();
  });

  onById("doneReorderBtn", "click", () => {
    state.reorderMode = false;
    actionHooks.renderSeasonSidebar();
  });

  const rescanShowBtn = onById("rescanShowBtn", "click", async () => {
    if (!state.activeShow) return;
    await withButtonBusy(rescanShowBtn, "Scanning…", async () => {
      try {
        const res = await api(`/api/shows/${encodePath(state.activeShow.id)}/rescan`, {
          method: "POST",
          body: JSON.stringify({ reset_order: false }),
        });
        applyRescanResult(res);
        showToast(`Rescanned: +${res.diff.added} added, -${res.diff.removed} removed`, "success");
      } catch (err) {
        showToast(`Rescan failed: ${err.message}`);
      }
    });
  });

  const resetSmartSortBtn = onById("resetSmartSortBtn", "click", async () => {
    if (!state.activeShow) return;
    await withButtonBusy(resetSmartSortBtn, "Resetting…", async () => {
      try {
        await handleResetSmartSort();
      } catch (err) {
        showToast(`Reset failed: ${err.message}`);
      }
    });
  });
}
