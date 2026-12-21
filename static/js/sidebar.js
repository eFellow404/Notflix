// Watch-view episode & season sidebar rendering facade.

import { byId, createProgressTrack, el, formatTime } from "./utils.js";
import { compactEpisodeBadge, findGroupKeyForEpisode } from "./seasons.js";
import { getEpisodeById, setLinkedList, state } from "./state.js";
import { getMediaProvider, getProviderCapabilities } from "./provider.js";
import { getDownloadStatus } from "./offline.js";
import { bindSidebarActions } from "./sidebar-actions.js";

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
  const thumb = getMediaProvider().getEpisodeThumbSource(state.activeShow?.id, ep);
  if (!thumb.url && typeof thumb.loadAsync !== "function") return null;

  const imgAttrs = { className: "ep-thumb", alt: "" };
  if (thumb.lazy) imgAttrs.loading = "lazy";
  const img = el("img", imgAttrs);

  if (thumb.url) {
    if (!thumb.lazy) {
      img.src = thumb.url;
      img.classList.add("loaded");
      return img;
    }
    img.addEventListener("load", () => img.classList.add("loaded"), { once: true });
    img.addEventListener("error", () => img.remove(), { once: true });
    img.src = thumb.url;
    if (img.complete && img.naturalWidth > 0) {
      img.classList.add("loaded");
    }
    return img;
  }

  void thumb.loadAsync().then((url) => {
    if (!url || !img.isConnected) {
      if (!url) img.remove();
      return;
    }
    img.addEventListener("load", () => img.classList.add("loaded"), { once: true });
    img.addEventListener("error", () => img.remove(), { once: true });
    img.src = url;
  });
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

function buildEpisodeRow(ep, { activeId, groupKind, isSearching, allowReorder, localIdx, visibleEps }) {
  const isActive = ep.id === activeId;
  const code = compactEpisodeBadge(ep, groupKind, isSearching);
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
  if (!allowReorder && getProviderCapabilities().canSaveOffline) {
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

  return el(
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
      ? createProgressTrack(ep.progress_percent, {
          complete: Boolean(ep.watched),
          dataset: { epProgress: ep.id },
        })
      : null
  );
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
  const groupKind = activeGroup?.kind || "flat";
  let lastDisc = null;

  const frag = document.createDocumentFragment();
  for (let localIdx = 0; localIdx < visibleEps.length; localIdx++) {
    const ep = visibleEps[localIdx];
    if (showDiscDividers && ep.disc !== null && ep.disc !== undefined && ep.disc !== lastDisc) {
      lastDisc = ep.disc;
      frag.appendChild(el("div", { className: "disc-divider" }, `Disc ${ep.disc}`));
    }
    frag.appendChild(
      buildEpisodeRow(ep, { activeId, groupKind, isSearching, allowReorder, localIdx, visibleEps })
    );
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

  const caps = getProviderCapabilities();
  const canManage = state.activeShow.can_manage !== false && caps.canManageShows;
  const canReorder = canManage && caps.canReorder;
  byId("downloadSeasonBtn")?.classList.toggle("hidden", !caps.canSaveOffline);
  byId("rescanShowBtn")?.classList.toggle("hidden", !canManage || !caps.canRescanFolder);
  const toggleReorderBtn = byId("toggleReorderBtn");
  toggleReorderBtn?.classList.toggle("hidden", !canReorder);
  if (!canReorder) state.reorderMode = false;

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

export function initSidebar(hooks = {}) {
  callbacks = { ...callbacks, ...hooks };
  bindSidebarActions({
    renderSeasonSidebar,
    renderFilteredEpisodeList,
    syncLinkedListState,
    onBeforeEpisodeSwitch: () => callbacks.onBeforeEpisodeSwitch(),
    onEpisodeSelected: (ep) => callbacks.onEpisodeSelected(ep),
    scheduleSearchRender: () => {
      clearTimeout(searchDebounceTimer);
      searchDebounceTimer = setTimeout(() => {
        searchDebounceTimer = null;
        renderFilteredEpisodeList();
      }, 80);
    },
  });
}
