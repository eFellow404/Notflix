// Library view facade: data loading, filtering, watch-history I/O, and event wiring.

import {
  api,
  byId,
  encodePath,
  onById,
  parseErrorResponse,
  pluralize,
  setHidden,
  showToast,
  triggerBrowserDownload,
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
import { buildOfflineLibraryShows, getOfflineCount } from "./offline.js";
import {
  exportVaultWatchHistoryJson,
  importVaultWatchHistoryJson,
  loadVaultLibrary,
} from "./vault-api.js";
import {
  hasBothMediaTypes,
  renderContinueStrip,
  renderShowsGrid,
  syncMediaFilterBarUI,
} from "./library-render.js";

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
    if (state.e2eeEnabled) {
      state.shows = await loadVaultLibrary();
      renderLibrary();
      return;
    }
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
    let blob;
    if (state.e2eeEnabled) {
      const data = exportVaultWatchHistoryJson();
      blob = new Blob([JSON.stringify(data, null, 2)], { type: "application/json" });
    } else {
      const res = await fetch("/api/library/export");
      if (!res.ok) {
        throw new Error(await parseErrorResponse(res, `Export failed (${res.status})`));
      }
      blob = await res.blob();
    }
    const url = URL.createObjectURL(blob);
    triggerBrowserDownload(url, "notflix-watch-history.json");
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
    const res = state.e2eeEnabled
      ? await importVaultWatchHistoryJson(parsed)
      : await api("/api/library/import", {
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
