import {
  api,
  byId,
  el,
  encodePath,
  onById,
  parseErrorResponse,
  pluralize,
  setHidden,
  showMonogram,
  showPosterStyle,
  showToast,
  withButtonBusy,
} from "./utils.js";
import { state } from "./state.js";
import {
  closeOpenModal,
  initLibraryModals,
  isAnyModalOpen,
  openAddModal,
  openDeleteModal,
  openRenameModal,
} from "./library-modals.js";
import { buildOfflineLibraryShows, getOfflineCount, getOfflineShowIds } from "./offline.js";

export { closeOpenModal, isAnyModalOpen, openAddModal };

let callbacks = {
  onOpenShow: async () => {},
};

export async function loadLibrary() {
  if (state.offlineMode) {
    state.shows = await buildOfflineLibraryShows();
    renderLibrary();
    return;
  }
  try {
    const data = await api("/api/shows");
    state.shows = data.shows || [];
    renderLibrary();
  } catch (err) {
    if (err.status === 401 && state.authEnabled) return;
    if (!err.status && getOfflineCount() > 0) {
      state.offlineMode = true;
      state.shows = await buildOfflineLibraryShows();
      renderLibrary();
      showToast("Connection lost — switched to Offline Mode.");
      return;
    }
    showToast(`Failed to load library: ${err.message}`);
  }
}

export function clearLibraryView({ showEmpty = false } = {}) {
  setHidden(["continueSection", "libraryHeader", "libraryNoResults"], true);
  byId("emptyLibrary")?.classList.toggle("hidden", !showEmpty);
  byId("showsGrid")?.replaceChildren();
}

export function resetLibraryFilters() {
  state.libraryQuery = "";
  state.libraryMediaFilter = "all";
  const input = byId("librarySearchInput");
  if (input) input.value = "";
  syncMediaFilterBarUI();
  if (state.shows.length > 0) renderShowsGrid();
}

function getFilteredSortedShows() {
  const q = state.libraryQuery.trim().toLowerCase();
  const filter = state.libraryMediaFilter;
  let list = state.shows.filter((s) => {
    if (filter === "movie" && s.media_type !== "movie") return false;
    if (filter === "tv" && s.media_type === "movie") return false;
    return !q || s.name.toLowerCase().includes(q);
  });
  if (state.librarySort === "alpha") {
    list = [...list].sort((a, b) => a.name.localeCompare(b.name, undefined, { sensitivity: "base" }));
  }
  return list;
}

function progressTrack(pct, complete = false) {
  return el(
    "div",
    { className: "progress-track" },
    el("div", {
      className: complete ? "progress-fill complete" : "progress-fill",
      style: { width: `${pct}%` },
    })
  );
}

function createPosterArt(show, containerClass, attrs = {}, ...extraChildren) {
  let posterImg = null;
  if (show.offline_poster_url) {
    posterImg = el("img", {
      className: "show-poster-img",
      src: show.offline_poster_url,
      alt: "",
    });
  } else if (show.has_poster && !state.offlineMode) {
    posterImg = el("img", {
      className: "show-poster-img",
      src: `/api/shows/${encodePath(show.id)}/poster`,
      alt: "",
      loading: "lazy",
    });
    posterImg.addEventListener("error", () => posterImg.remove(), { once: true });
  }
  return el(
    "div",
    {
      ...attrs,
      className: containerClass,
      style: { background: showPosterStyle(show.name), ...(attrs.style || {}) },
    },
    el("span", { className: "show-poster-monogram", "aria-hidden": "true" }, showMonogram(show.name)),
    posterImg,
    ...extraChildren
  );
}

function renderContinueStrip(allShows) {
  const section = byId("continueSection");
  const strip = byId("continueStrip");
  if (!section || !strip) return;

  const inProgress = allShows
    .filter((s) => s.last_watched_at && s.watched_count < s.episode_count && s.current_episode)
    .sort((a, b) => String(b.last_watched_at).localeCompare(String(a.last_watched_at)));

  if (inProgress.length < 1) {
    section.classList.add("hidden");
    strip.replaceChildren();
    return;
  }

  const frag = document.createDocumentFragment();
  for (const show of inProgress) {
    const isMovie = show.media_type === "movie";
    const ep = show.current_episode;
    const subLabel = isMovie ? "Resume" : ep.display_code;
    const art = createPosterArt(
      show,
      "continue-card-art",
      {},
      el("span", { className: "poster-play-overlay", "aria-hidden": "true" }, "▶"),
      el("div", { className: "continue-card-progress" }, progressTrack(ep.progress_percent))
    );

    frag.appendChild(
      el(
        "button",
        {
          className: "continue-card",
          type: "button",
          dataset: { continueShow: show.id },
          title: isMovie ? `Resume ${show.name}` : `Resume ${show.name} · ${ep.display_code}`,
        },
        art,
        el(
          "div",
          { className: "continue-card-body" },
          el("div", { className: "continue-card-title" }, show.name),
          el("div", { className: "continue-card-sub" }, subLabel)
        )
      )
    );
  }

  section.classList.remove("hidden");
  strip.replaceChildren(frag);
}

function buildShowCard(show, offlineShowIds) {
  const canManage = show.can_manage !== false && !state.offlineMode;
  const isPlayable = show.episode_count > 0;

  const privateBadge =
    show.visibility === "private"
      ? el("span", { className: "poster-badge-private", title: "Private", "aria-label": "Private" }, "🔒")
      : null;

  const missingBadge = !show.folder_exists
    ? el("span", { className: "poster-badge-warn", title: "Folder missing on disk" }, "Missing")
    : null;

  const offlineBadge = offlineShowIds.has(show.id)
    ? el("span", { className: "poster-badge-offline", title: "Saved for offline playback", "aria-label": "Available offline" }, "↓")
    : null;

  const moreBtn = canManage
    ? el(
        "button",
        {
          className: "poster-more-btn",
          type: "button",
          dataset: { showMore: show.id },
          title: "Show options",
          "aria-label": `Options for ${show.name}`,
        },
        "⋯"
      )
    : null;

  const hoverActions = canManage
    ? el(
        "div",
        { className: "poster-hover-actions" },
        el(
          "button",
          {
            className: "poster-action-btn",
            type: "button",
            dataset: { renameShow: show.id },
            title: state.authEnabled ? "Edit title & visibility" : "Rename",
            "aria-label": state.authEnabled ? `Edit ${show.name}` : `Rename ${show.name}`,
          },
          "✎"
        ),
        el(
          "button",
          {
            className: "poster-action-btn",
            type: "button",
            dataset: { rescanShow: show.id },
            title: "Rescan folder",
            "aria-label": `Rescan ${show.name}`,
          },
          "↻"
        ),
        el(
          "button",
          {
            className: "poster-action-btn poster-action-danger",
            type: "button",
            dataset: { deleteShow: show.id },
            title: show.is_managed_upload
              ? "Remove uploaded media from server"
              : "Remove from Notflix (keeps files on disk)",
            "aria-label": `Remove ${show.name}`,
          },
          "✕"
        )
      )
    : null;

  const playOverlay = isPlayable
    ? el("span", { className: "poster-play-overlay", "aria-hidden": "true" }, "▶")
    : null;

  return el(
    "article",
    {
      className: isPlayable ? "show-card" : "show-card is-empty",
      dataset: { openShow: show.id },
      tabIndex: isPlayable ? 0 : -1,
      role: isPlayable ? "button" : null,
      "aria-label": show.name,
    },
    createPosterArt(
      show,
      "show-poster",
      {},
      privateBadge,
      missingBadge,
      offlineBadge,
      moreBtn,
      hoverActions,
      playOverlay
    ),
    el("h3", { className: "show-card-title" }, show.name)
  );
}

function renderShowsGrid() {
  const showsGrid = byId("showsGrid");
  const libraryNoResults = byId("libraryNoResults");
  if (!showsGrid || !libraryNoResults) return;
  const shows = getFilteredSortedShows();
  const offlineShowIds = getOfflineShowIds();

  if (shows.length === 0) {
    showsGrid.replaceChildren();
    libraryNoResults.classList.remove("hidden");
    return;
  }
  libraryNoResults.classList.add("hidden");

  const frag = document.createDocumentFragment();
  for (const show of shows) frag.appendChild(buildShowCard(show, offlineShowIds));
  showsGrid.replaceChildren(frag);
}

function hasBothMediaTypes(shows = state.shows) {
  let hasTv = false;
  let hasMovie = false;
  for (const s of shows) {
    if (s.media_type === "movie") hasMovie = true;
    else hasTv = true;
    if (hasTv && hasMovie) return true;
  }
  return false;
}

function syncMediaFilterBarUI(showBar = hasBothMediaTypes()) {
  const bar = byId("libraryMediaFilterBar");
  if (!bar) return;
  if (!showBar) state.libraryMediaFilter = "all";
  bar.classList.toggle("hidden", !showBar);
  for (const btn of bar.querySelectorAll("[data-media-filter]")) {
    const active = btn.dataset.mediaFilter === state.libraryMediaFilter;
    btn.classList.toggle("active", active);
    btn.setAttribute("aria-pressed", String(active));
  }
}

export function renderLibrary() {
  byId("offlineModeBanner")?.classList.toggle("hidden", !state.offlineMode);
  byId("openAddModalBtn")?.classList.toggle("hidden", state.offlineMode);
  document.querySelector(".library-io-actions")?.classList.toggle("hidden", state.offlineMode);

  const allShows = state.shows;
  if (allShows.length === 0) {
    clearLibraryView({ showEmpty: !state.offlineMode });
    if (state.offlineMode) {
      byId("offlineModeBanner")?.classList.remove("hidden");
    }
    return;
  }

  const bothTypes = hasBothMediaTypes(allShows);

  byId("emptyLibrary")?.classList.add("hidden");
  byId("libraryHeader")?.classList.remove("hidden");
  syncMediaFilterBarUI(bothTypes);
  byId("libraryToolbar")?.classList.toggle("hidden", allShows.length < 2 && !bothTypes);

  renderContinueStrip(allShows);
  renderShowsGrid();
}

async function exportWatchHistory() {
  try {
    const res = await fetch("/api/library/export");
    if (!res.ok) {
      throw new Error(await parseErrorResponse(res, `Export failed (${res.status})`));
    }
    const url = URL.createObjectURL(await res.blob());
    const link = el("a", { href: url, download: "notflix-watch-history.json" });
    document.body.appendChild(link);
    link.click();
    link.remove();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
    showToast("Exported watch history (notflix-watch-history.json)", "success");
  } catch (err) {
    showToast(`Export failed: ${err.message}`);
  }
}

async function importWatchHistory(file) {
  try {
    let parsed;
    try {
      parsed = JSON.parse(await file.text());
    } catch {
      throw new Error("Selected file is not valid JSON.");
    }
    const res = await api("/api/library/import", {
      method: "POST",
      body: JSON.stringify(parsed),
    });
    const s = res.summary || {};
    const matchedShows = s.matched_shows ?? s.shows_matched ?? 0;
    const updatedEps = s.updated_episodes ?? s.episodes_updated ?? 0;
    showToast(
      `Imported watch history: ${pluralize(matchedShows, "show")} matched, ${pluralize(updatedEps, "episode")} updated`,
      "success"
    );
    await loadLibrary();
  } catch (err) {
    showToast(`Import failed: ${err.message}`);
  }
}

async function handleShowsGridClick(ev) {
  const moreBtn = ev.target.closest("[data-show-more]");
  if (moreBtn) {
    ev.stopPropagation();
    const card = moreBtn.closest(".show-card");
    const wasOpen = card?.classList.contains("actions-open");
    for (const openCard of document.querySelectorAll("#showsGrid .show-card.actions-open")) {
      openCard.classList.remove("actions-open");
    }
    if (card && !wasOpen) card.classList.add("actions-open");
    return;
  }

  const renameBtn = ev.target.closest("[data-rename-show]");
  if (renameBtn) {
    ev.stopPropagation();
    openRenameModal(renameBtn.dataset.renameShow);
    return;
  }

  const rescanBtn = ev.target.closest("[data-rescan-show]");
  if (rescanBtn) {
    ev.stopPropagation();
    const showId = rescanBtn.dataset.rescanShow;
    await withButtonBusy(rescanBtn, "…", async () => {
      try {
        const res = await api(`/api/shows/${encodePath(showId)}/rescan`, {
          method: "POST",
          body: JSON.stringify({ reset_order: false }),
        });
        showToast(
          `Rescanned: +${res.diff.added} added, -${res.diff.removed} removed`,
          "success"
        );
        await loadLibrary();
      } catch (err) {
        showToast(`Rescan failed: ${err.message}`);
      }
    });
    return;
  }

  const deleteBtn = ev.target.closest("[data-delete-show]");
  if (deleteBtn) {
    ev.stopPropagation();
    openDeleteModal(deleteBtn.dataset.deleteShow);
    return;
  }

  const openEl = ev.target.closest("[data-open-show]");
  if (openEl) {
    const show = state.shows.find((s) => s.id === openEl.dataset.openShow);
    if (show && show.episode_count === 0) return;
    callbacks.onOpenShow(openEl.dataset.openShow, { autoPlay: true });
  }
}

export function initLibrary(hooks = {}) {
  callbacks = { ...callbacks, ...hooks };

  initLibraryModals({
    onLibraryChanged: loadLibrary,
    onOpenShow: (showId, opts) => callbacks.onOpenShow(showId, opts),
  });

  onById("continueStrip", "click", (ev) => {
    const card = ev.target.closest("[data-continue-show]");
    if (card) callbacks.onOpenShow(card.dataset.continueShow, { autoPlay: true });
  });

  onById("btnExportLibrary", "click", exportWatchHistory);

  const importInput = byId("importFileInput");
  onById("btnImportLibrary", "click", () => {
    if (!importInput) return;
    importInput.value = "";
    importInput.click();
  });
  importInput?.addEventListener("change", async () => {
    const file = importInput.files?.[0];
    if (!file) return;
    await importWatchHistory(file);
    importInput.value = "";
  });

  onById("showsGrid", "click", handleShowsGridClick);
  document.addEventListener("click", (ev) => {
    if (ev.target.closest("[data-show-more]") || ev.target.closest(".poster-hover-actions")) return;
    for (const openCard of document.querySelectorAll("#showsGrid .show-card.actions-open")) {
      openCard.classList.remove("actions-open");
    }
  });
  onById("showsGrid", "keydown", (ev) => {
    if (ev.key !== "Enter" && ev.key !== " ") return;
    const card = ev.target.closest(".show-card[data-open-show]");
    if (!card || ev.target !== card) return;
    ev.preventDefault();
    const show = state.shows.find((s) => s.id === card.dataset.openShow);
    if (show && show.episode_count === 0) return;
    callbacks.onOpenShow(card.dataset.openShow, { autoPlay: true });
  });

  onById("libraryMediaFilterBar", "click", (ev) => {
    const btn = ev.target.closest("[data-media-filter]");
    if (!btn) return;
    state.libraryMediaFilter = btn.dataset.mediaFilter || "all";
    syncMediaFilterBarUI();
    renderShowsGrid();
  });

  const librarySearchInput = onById("librarySearchInput", "input", () => {
    state.libraryQuery = librarySearchInput.value;
    renderShowsGrid();
  });

  const librarySortSelect = onById("librarySortSelect", "change", () => {
    state.librarySort = librarySortSelect.value;
    renderShowsGrid();
  });

  onById("clearLibrarySearchBtn", "click", resetLibraryFilters);
}
