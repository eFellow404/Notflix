// Episode sidebar action handlers: offline toggling, manual reordering, episode selection,
// folder rescanning, and smart-sort restoration (delegated to active media provider).

import { onById, showToast, withButtonBusy } from "./utils.js";
import { findGroupKeyForEpisode } from "./seasons.js";
import { getEpisodeById, setLinkedList, state } from "./state.js";
import { getMediaProvider } from "./provider.js";
import { saveSeasonOffline, toggleEpisodeOfflineAction } from "./offline.js";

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
    const res = await getMediaProvider().reorderEpisode(state.activeShow.id, epId, targetIdx);
    if (!res) return;
    if (res.show) {
      state.activeShow = res.show;
    } else if (state.activeShow) {
      state.activeShow.manual_order = true;
    }
    actionHooks.syncLinkedListState(res.linked_list, { notifyLinks: true });
    actionHooks.renderSeasonSidebar();
  } catch (err) {
    showToast(`Reorder failed: ${err.message}`);
  }
}

async function handleSelectEpisode(epId) {
  if (state.currentEpisode && state.currentEpisode.id === epId) return;
  await actionHooks.onBeforeEpisodeSwitch();
  try {
    const res = await getMediaProvider().selectEpisode(state.activeShow.id, epId);
    if (res?.linked_list) {
      setLinkedList(res.linked_list);
    }
    if (res?.episode) {
      actionHooks.onEpisodeSelected(res.episode);
    }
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
  const res = await getMediaProvider().resetSmartOrder(state.activeShow.id);
  if (!res) return;
  applyRescanResult(res);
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
        const res = await getMediaProvider().rescanShow(state.activeShow.id, { resetOrder: false });
        if (!res) return;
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
