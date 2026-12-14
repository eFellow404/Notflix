import {
  api,
  byId,
  el,
  encodePath,
  formatTime,
  onById,
  showToast,
  withButtonBusy,
} from "./utils.js";
import { compactEpisodeBadge, findGroupKeyForEpisode } from "./seasons.js";
import { getEpisodeById, setLinkedList, state } from "./state.js";
import {
  cancelOfflineDownload,
  getDownloadStatus,
  openOfflineModal,
  saveEpisodeOffline,
  saveSeasonOffline,
} from "./offline.js";

let callbacks = {
  onBeforeEpisodeSwitch: async () => {},
  onEpisodeSelected: () => {},
  onLinksChanged: () => {},
};

let searchDebounceTimer = null;
let lastSelectorSig = "";

export function resetSidebarFilters() {
  if (searchDebounceTimer) {
    clearTimeout(searchDebounceTimer);
    searchDebounceTimer = null;
  }
  lastSelectorSig = "";
  state.episodeQuery = "";
  state.reorderMode = false;
  const searchInput = byId("episodeSearchInput");
  if (searchInput) searchInput.value = "";
  byId("toggleReorderBtn")?.classList.remove("active-toggle");
}

function syncLinkedListState(
  linkedList,
  { currentId = state.currentEpisode?.id, notifyLinks = false } = {}
) {
  setLinkedList(linkedList);
  const current = getEpisodeById(currentId);
  if (current) {
    state.currentEpisode = current;
    if (notifyLinks) callbacks.onLinksChanged();
  }
}

function buildSelectorSignature(groups, currentGroupKey) {
  const showId = state.activeShow?.id || "";
  const groupSummary = groups.map((g) => `${g.key}:${g.label}`).join("|");
  return `${showId}#${state.activeGroupKey}#${currentGroupKey}#${groupSummary}`;
}

function updateJumpToCurrentBtn(currentGroupKey, isSearching) {
  const jumpBtn = byId("jumpToCurrentBtn");
  if (!jumpBtn) return;
  if (
    !isSearching &&
    state.currentEpisode &&
    currentGroupKey &&
    currentGroupKey !== state.activeGroupKey
  ) {
    jumpBtn.textContent = `Jump to ${state.currentEpisode.display_code}`;
    jumpBtn.classList.remove("hidden");
  } else {
    jumpBtn.classList.add("hidden");
  }
}

function renderSeasonSelector(groups, currentGroupKey, isSearching) {
  const wrap = byId("seasonSelectorWrap");
  const tabsEl = byId("seasonTabs");
  const selectRow = byId("seasonSelectRow");
  if (!wrap || !tabsEl || !selectRow) return;

  if (groups.length <= 1) {
    lastSelectorSig = "";
    wrap.classList.add("hidden");
    updateJumpToCurrentBtn(currentGroupKey, true);
    return;
  }

  updateJumpToCurrentBtn(currentGroupKey, isSearching);

  const sig = buildSelectorSignature(groups, currentGroupKey);
  if (sig === lastSelectorSig) {
    wrap.classList.remove("hidden");
    return;
  }
  lastSelectorSig = sig;

  wrap.classList.remove("hidden");
  if (groups.length <= 5) {
    tabsEl.classList.remove("hidden");
    selectRow.classList.add("hidden");
    const frag = document.createDocumentFragment();
    for (const g of groups) {
      const isActive = g.key === state.activeGroupKey;
      const hasPlaying = g.key === currentGroupKey;
      const classes = ["season-tab"];
      if (isActive) classes.push("active");
      if (hasPlaying) classes.push("has-playing");

      frag.appendChild(
        el(
          "button",
          {
            className: classes.join(" "),
            role: "tab",
            "aria-selected": isActive ? "true" : "false",
            dataset: { seasonKey: g.key },
            type: "button",
          },
          g.label
        )
      );
    }
    tabsEl.replaceChildren(frag);
  } else {
    tabsEl.classList.add("hidden");
    selectRow.classList.remove("hidden");
    const selectEl = byId("seasonSelect");
    const frag = document.createDocumentFragment();
    for (const g of groups) {
      const mark = g.key === currentGroupKey ? "● " : "";
      frag.appendChild(
        el(
          "option",
          {
            value: g.key,
            selected: g.key === state.activeGroupKey,
          },
          `${mark}${g.label}`
        )
      );
    }
    selectEl?.replaceChildren(frag);
    const curIdx = groups.findIndex((g) => g.key === state.activeGroupKey);
    const prevBtn = byId("prevSeasonBtn");
    const nextBtn = byId("nextSeasonBtn");
    if (prevBtn) prevBtn.disabled = curIdx <= 0;
    if (nextBtn) nextBtn.disabled = curIdx < 0 || curIdx >= groups.length - 1;
  }
}

function formatEpisodeMetaTime(ep) {
  if (!ep.watched && ep.position_sec > 2) {
    return `${formatTime(ep.position_sec)}${ep.duration_sec > 0 ? ` / ${formatTime(ep.duration_sec)}` : ""}`;
  }
  return ep.duration_sec > 0 ? formatTime(ep.duration_sec) : "";
}

function createEpisodeThumbnail(ep) {
  if (state.offlineMode) return null;
  const img = el("img", {
    className: "ep-thumb",
    loading: "lazy",
    alt: "",
  });
  img.addEventListener("load", () => img.classList.add("loaded"), { once: true });
  img.addEventListener("error", () => img.remove(), { once: true });
  img.src = `/api/episodes/${encodePath(ep.id)}/thumbnail`;
  if (img.complete && img.naturalWidth > 0) {
    img.classList.add("loaded");
  }
  return img;
}

function applyOfflineBtnState(btn, epId) {
  if (!btn) return;
  const status = getDownloadStatus(epId);
  btn.classList.remove("is-saved", "is-downloading");
  if (status?.state === "downloading") {
    btn.classList.add("is-downloading");
    btn.textContent = status.percent !== null ? `${status.percent}%` : "…";
    btn.title = "Downloading for offline playback (click to cancel)";
    btn.setAttribute("aria-label", "Cancel offline download");
  } else if (status?.state === "queued") {
    btn.classList.add("is-downloading");
    btn.textContent = "…";
    btn.title = "Queued for offline download (click to cancel)";
    btn.setAttribute("aria-label", "Cancel queued download");
  } else if (status?.state === "saved") {
    btn.classList.add("is-saved");
    btn.textContent = "✓";
    btn.title = "Saved offline (click to manage)";
    btn.setAttribute("aria-label", "Saved offline");
  } else {
    btn.textContent = "↓";
    btn.title = "Save episode for offline viewing";
    btn.setAttribute("aria-label", "Save episode offline");
  }
}

export function refreshSidebarOfflineButtons() {
  const listEl = byId("episodeList");
  if (!listEl) return;
  for (const btn of listEl.querySelectorAll("[data-offline-ep]")) {
    applyOfflineBtnState(btn, btn.dataset.offlineEp);
  }
}

function renderEpisodeList(activeGroup, activeId, isSearching, { scrollToActive = false } = {}) {
  const allEps = state.linkedList?.episodes || [];
  const query = state.episodeQuery.trim().toLowerCase();

  const visibleEps = isSearching
    ? allEps.filter((ep) =>
        `${ep.display_code} ${ep.title} ${ep.filename}`.toLowerCase().includes(query)
      )
    : activeGroup
    ? activeGroup.episodes
    : allEps;

  const episodeList = byId("episodeList");
  if (!episodeList) return;

  if (visibleEps.length === 0) {
    const emptyText = isSearching ? "No episodes match your search." : "No episodes in this group.";
    episodeList.replaceChildren(el("div", { className: "ep-empty-msg" }, emptyText));
    return;
  }

  const allowReorder = state.reorderMode && !isSearching && visibleEps.length > 1;
  const showDiscDividers = Boolean(activeGroup?.showDiscDividers && !isSearching);
  let lastDisc = null;

  const frag = document.createDocumentFragment();
  for (let localIdx = 0; localIdx < visibleEps.length; localIdx++) {
    const ep = visibleEps[localIdx];
    const isActive = ep.id === activeId;
    const code = compactEpisodeBadge(ep, activeGroup?.kind || "flat", isSearching);

    if (showDiscDividers && ep.disc !== null && ep.disc !== undefined && ep.disc !== lastDisc) {
      lastDisc = ep.disc;
      frag.appendChild(el("div", { className: "disc-divider" }, `Disc ${ep.disc}`));
    }

    const metaTime = formatEpisodeMetaTime(ep);
    const extraContext =
      ep.is_extra && ep.season !== null && ep.season !== undefined
        ? el("span", null, `S${String(ep.season).padStart(2, "0")}`)
        : null;

    const metaRow =
      metaTime || extraContext
        ? el("div", { className: "ep-row-meta" }, metaTime ? el("span", null, metaTime) : null, extraContext)
        : null;

    const showProgress = isActive || (ep.progress_percent > 0 && ep.progress_percent < 100);

    let offlineBtn = null;
    if (!allowReorder && !state.offlineMode) {
      offlineBtn = el("button", {
        className: "ep-offline-btn",
        type: "button",
        dataset: { offlineEp: ep.id },
      });
      applyOfflineBtnState(offlineBtn, ep.id);
    }

    const rightControls = allowReorder
      ? el(
          "div",
          { className: "ep-row-actions" },
          el(
            "button",
            {
              className: "reorder-btn",
              type: "button",
              title: "Move earlier",
              disabled: localIdx === 0,
              dataset: {
                moveEp: ep.id,
                targetIdx: localIdx > 0 ? visibleEps[localIdx - 1].index : ep.index,
              },
            },
            "↑"
          ),
          el(
            "button",
            {
              className: "reorder-btn",
              type: "button",
              title: "Move later",
              disabled: localIdx === visibleEps.length - 1,
              dataset: {
                moveEp: ep.id,
                targetIdx:
                  localIdx < visibleEps.length - 1 ? visibleEps[localIdx + 1].index : ep.index,
              },
            },
            "↓"
          )
        )
      : offlineBtn
      ? el("div", { className: "ep-row-actions" }, offlineBtn)
      : null;

    const cardClasses = ["ep-row-card"];
    if (isActive) cardClasses.push("active");
    if (ep.watched) cardClasses.push("watched");

    const card = el(
      "div",
      {
        className: cardClasses.join(" "),
        dataset: { selectEp: ep.id },
      },
      el(
        "div",
        { className: "ep-row-main" },
        createEpisodeThumbnail(ep),
        el(
          "span",
          { className: ep.is_extra ? "ep-code-pill extra" : "ep-code-pill" },
          `${isActive ? "▶ " : ""}${code}`
        ),
        el(
          "div",
          { className: "ep-row-body" },
          el("div", { className: "ep-row-title" }, ep.title),
          metaRow
        ),
        rightControls
      ),
      showProgress
        ? el(
            "div",
            { className: "progress-track" },
            el("div", {
              className: ep.watched ? "progress-fill complete" : "progress-fill",
              dataset: { epProgress: ep.id },
              style: { width: `${ep.progress_percent}%` },
            })
          )
        : null
    );

    frag.appendChild(card);
  }

  episodeList.replaceChildren(frag);

  if (scrollToActive) {
    const activeEl = episodeList.querySelector(".ep-row-card.active");
    if (activeEl) {
      activeEl.scrollIntoView({ block: "nearest", behavior: "smooth" });
    }
  }
}

function renderFilteredEpisodeList() {
  if (!state.linkedList || !state.activeShow) return;
  const groups = state.episodeGroups;
  const activeId = state.currentEpisode ? state.currentEpisode.id : state.linkedList.current_id;
  const currentGroupKey = findGroupKeyForEpisode(groups, activeId);
  const isSearching = state.episodeQuery.trim().length > 0;
  const activeGroup = groups.find((g) => g.key === state.activeGroupKey) || groups[0] || null;

  updateJumpToCurrentBtn(currentGroupKey, isSearching);
  renderEpisodeList(activeGroup, activeId, isSearching);
}

export function renderSeasonSidebar({ scrollToActive = false } = {}) {
  if (!state.linkedList || !state.activeShow) return;
  const groups = state.episodeGroups;

  if (!groups.some((g) => g.key === state.activeGroupKey)) {
    state.activeGroupKey = findGroupKeyForEpisode(groups, state.currentEpisode?.id);
  }

  const canManage = state.activeShow.can_manage !== false && !state.offlineMode;
  byId("downloadSeasonBtn")?.classList.toggle("hidden", state.offlineMode);
  byId("rescanShowBtn")?.classList.toggle("hidden", !canManage);
  const toggleReorderBtn = byId("toggleReorderBtn");
  toggleReorderBtn?.classList.toggle("hidden", !canManage);
  if (!canManage) state.reorderMode = false;

  const reorderBanner = byId("reorderBanner");
  if (state.reorderMode) {
    reorderBanner?.classList.remove("hidden");
    toggleReorderBtn?.classList.add("active-toggle");
    byId("resetSmartSortBtn")?.classList.toggle("hidden", !state.activeShow.manual_order);
  } else {
    reorderBanner?.classList.add("hidden");
    toggleReorderBtn?.classList.remove("active-toggle");
  }

  const activeId = state.currentEpisode ? state.currentEpisode.id : state.linkedList.current_id;
  const currentGroupKey = findGroupKeyForEpisode(groups, activeId);
  const isSearching = state.episodeQuery.trim().length > 0;

  renderSeasonSelector(groups, currentGroupKey, isSearching);

  const activeGroup = groups.find((g) => g.key === state.activeGroupKey) || groups[0] || null;
  renderEpisodeList(activeGroup, activeId, isSearching, { scrollToActive });
}

function applyRescanResult(res) {
  state.activeShow = res.show;
  syncLinkedListState(res.linked_list, {
    currentId: res.linked_list?.current_id,
    notifyLinks: true,
  });
  renderSeasonSidebar();
}

export function initSidebar(hooks = {}) {
  callbacks = { ...callbacks, ...hooks };

  onById("seasonTabs", "click", (ev) => {
    const btn = ev.target.closest("[data-season-key]");
    if (!btn) return;
    state.activeGroupKey = btn.dataset.seasonKey;
    renderSeasonSidebar();
  });

  onById("episodeList", "click", async (ev) => {
    const offlineBtn = ev.target.closest("[data-offline-ep]");
    if (offlineBtn) {
      ev.stopPropagation();
      const epId = offlineBtn.dataset.offlineEp;
      const status = getDownloadStatus(epId);
      if (status?.state === "downloading" || status?.state === "queued") {
        cancelOfflineDownload(epId);
        showToast("Offline download canceled.");
      } else if (status?.state === "saved") {
        openOfflineModal();
      } else {
        const ep = getEpisodeById(epId);
        if (ep) saveEpisodeOffline(ep, state.activeShow);
      }
      return;
    }

    const moveBtn = ev.target.closest("[data-move-ep]");
    if (moveBtn) {
      ev.stopPropagation();
      if (moveBtn.disabled) return;
      const epId = moveBtn.dataset.moveEp;
      const targetIdx = Number(moveBtn.dataset.targetIdx);
      try {
        const res = await api(`/api/shows/${encodePath(state.activeShow.id)}/reorder`, {
          method: "POST",
          body: JSON.stringify({ episode_id: epId, target_index: targetIdx }),
        });
        state.activeShow.manual_order = true;
        syncLinkedListState(res.linked_list, { notifyLinks: true });
        renderSeasonSidebar();
      } catch (err) {
        showToast(`Reorder failed: ${err.message}`);
      }
      return;
    }

    const card = ev.target.closest("[data-select-ep]");
    if (!card) return;
    const epId = card.dataset.selectEp;
    if (state.currentEpisode && state.currentEpisode.id === epId) return;
    await callbacks.onBeforeEpisodeSwitch();
    if (state.offlineMode) {
      if (state.linkedList) state.linkedList.current_id = epId;
      const ep = getEpisodeById(epId);
      if (ep) callbacks.onEpisodeSelected(ep);
      return;
    }
    try {
      const res = await api(`/api/shows/${encodePath(state.activeShow.id)}/select`, {
        method: "POST",
        body: JSON.stringify({ episode_id: epId }),
      });
      setLinkedList(res.linked_list);
      callbacks.onEpisodeSelected(res.episode);
    } catch (err) {
      showToast(`Failed to switch episode: ${err.message}`);
    }
  });

  const seasonSelect = onById("seasonSelect", "change", () => {
    state.activeGroupKey = seasonSelect.value;
    renderSeasonSidebar();
  });

  onById("prevSeasonBtn", "click", () => {
    const idx = state.episodeGroups.findIndex((g) => g.key === state.activeGroupKey);
    if (idx > 0) {
      state.activeGroupKey = state.episodeGroups[idx - 1].key;
      renderSeasonSidebar();
    }
  });

  onById("nextSeasonBtn", "click", () => {
    const idx = state.episodeGroups.findIndex((g) => g.key === state.activeGroupKey);
    if (idx >= 0 && idx < state.episodeGroups.length - 1) {
      state.activeGroupKey = state.episodeGroups[idx + 1].key;
      renderSeasonSidebar();
    }
  });

  onById("jumpToCurrentBtn", "click", () => {
    if (!state.currentEpisode) return;
    state.activeGroupKey = findGroupKeyForEpisode(state.episodeGroups, state.currentEpisode.id);
    renderSeasonSidebar({ scrollToActive: true });
  });

  const episodeSearchInput = onById("episodeSearchInput", "input", () => {
    state.episodeQuery = episodeSearchInput.value;
    clearTimeout(searchDebounceTimer);
    searchDebounceTimer = setTimeout(() => {
      searchDebounceTimer = null;
      renderFilteredEpisodeList();
    }, 80);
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
    renderSeasonSidebar();
  });

  onById("doneReorderBtn", "click", () => {
    state.reorderMode = false;
    renderSeasonSidebar();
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
        const res = await api(`/api/shows/${encodePath(state.activeShow.id)}/rescan`, {
          method: "POST",
          body: JSON.stringify({ reset_order: true }),
        });
        applyRescanResult(res);
        showToast("Restored automatic episode order", "success");
      } catch (err) {
        showToast(`Reset failed: ${err.message}`);
      }
    });
  });
}
