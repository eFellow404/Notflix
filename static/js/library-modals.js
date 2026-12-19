import {
  api,
  byId,
  clearInputs,
  el,
  encodePath,
  folderBasename,
  pluralize,
  runBusyWithError,
  setError,
  setTogglePair,
  showToast,
  withButtonBusy,
} from "./utils.js";
import { state } from "./state.js";
import { deleteVaultItem, updateVaultItemMeta } from "./vault-api.js";

const registeredModals = [];

let modalCallbacks = {
  onLibraryChanged: async () => {},
  onOpenShow: async () => {},
};

let addModalHandle = null;
let renameModalHandle = null;
let deleteModalHandle = null;
let pendingRenameVisibility = "shared";

export function registerModal({ backdropId, closeIds = [], onClose = null, canClose = null }) {
  const backdrop = byId(backdropId);
  const open = () => backdrop?.classList.remove("hidden");
  const close = ({ force = false } = {}) => {
    if (!force && typeof canClose === "function" && !canClose()) return false;
    backdrop?.classList.add("hidden");
    onClose?.();
    return true;
  };
  const isOpen = () => Boolean(backdrop && !backdrop.classList.contains("hidden"));

  for (const id of closeIds) {
    byId(id)?.addEventListener("click", () => close());
  }
  backdrop?.addEventListener("click", (ev) => {
    if (ev.target === backdrop) close();
  });

  const handle = { backdropId, open, close, isOpen };
  registeredModals.push(handle);
  return handle;
}

export function isAnyModalOpen() {
  for (const gateId of ["authGate", "vaultUnlockGate"]) {
    const gate = byId(gateId);
    if (gate && !gate.classList.contains("hidden")) return true;
  }
  return registeredModals.some((m) => m.isOpen());
}

export function closeOpenModal() {
  const active = registeredModals.find((m) => m.isOpen());
  return active ? active.close() : false;
}

export function closeAllModals({ force = false } = {}) {
  for (const modal of registeredModals) {
    if (modal.isOpen()) modal.close({ force });
  }
}

const browserHint = (text) => el("div", { className: "muted small browser-empty-hint" }, text);

function updateAddModalFolderLabels(pathStr) {
  const base = folderBasename(pathStr);
  byId("showNameInput").placeholder = base ? `Default: ${base}` : "Defaults to selected folder name";
  byId("confirmAddShowBtn").textContent = base ? `Add "${base}"` : "Add Folder";
}

function renderBrowserDirs() {
  const q = byId("browserFilterInput").value.trim().toLowerCase();
  const dirs = state.browseDirs.filter((d) => !q || d.name.toLowerCase().includes(q));
  const browserList = byId("browserList");

  if (!state.browseDirs.length) {
    browserList.replaceChildren(
      browserHint("No subfolders here. Click the button below to add this folder.")
    );
    return;
  }
  if (!dirs.length) {
    browserList.replaceChildren(browserHint(`No subfolders match "${q}".`));
    return;
  }

  const frag = document.createDocumentFragment();
  for (const dir of dirs) {
    frag.appendChild(
      el(
        "button",
        { className: "browser-item", type: "button", dataset: { dirPath: dir.path } },
        el("span", null, "📁"),
        el("span", null, dir.name)
      )
    );
  }
  browserList.replaceChildren(frag);
}

async function browseDirectory(path = "") {
  const browserList = byId("browserList");
  setError("addModalError", "");
  browserList.replaceChildren(browserHint("Loading folders…"));

  try {
    const query = path ? `?path=${encodeURIComponent(path)}` : "";
    const data = await api(`/api/fs/browse${query}`);
    state.browseParent = data.parent;
    state.browseDirs = data.directories || [];
    byId("folderPathInput").value = data.path;

    const currentPath = byId("browserCurrentPath");
    currentPath.textContent = data.path;
    currentPath.title = data.path;
    byId("browseUpBtn").disabled = !data.parent;
    byId("browserFilterInput").value = "";
    updateAddModalFolderLabels(data.path);

    const badge = byId("browserVideoBadge");
    if (data.direct_video_count > 0) {
      badge.textContent = `${pluralize(data.direct_video_count, "video")} here`;
      badge.classList.remove("is-hint");
    } else if (state.browseDirs.length > 0) {
      badge.textContent = "Subfolders scanned too";
      badge.classList.add("is-hint");
    } else {
      badge.textContent = "";
    }

    byId("browserFilterRow").classList.toggle("hidden", state.browseDirs.length <= 8);
    renderBrowserDirs();
  } catch (err) {
    browserList.replaceChildren();
    setError("addModalError", err.message);
  }
}

export async function openAddModal() {
  setError("addModalError", "");
  clearInputs(["showNameInput", "browserFilterInput"]);
  addModalHandle?.open();
  const folderPathInput = byId("folderPathInput");
  await browseDirectory(state.lastAddedParent || folderPathInput.value.trim());
  folderPathInput.focus();
}

async function confirmAddShow() {
  const folderPath = byId("folderPathInput").value.trim();
  const customName = byId("showNameInput").value.trim();
  if (!folderPath) {
    setError("addModalError", "Please choose or enter a folder path.");
    return;
  }

  await runBusyWithError(byId("confirmAddShowBtn"), "Scanning…", "addModalError", async () => {
    const res = await api("/api/shows", {
      method: "POST",
      body: JSON.stringify({ folder_path: folderPath, name: customName || null }),
    });
    state.lastAddedParent = state.browseParent || "";
    addModalHandle?.close();
    showToast(`Added "${res.show.name}"`, "success");
    await modalCallbacks.onLibraryChanged();
    if (res.linked_list.length > 0) {
      await modalCallbacks.onOpenShow(res.show.id, { autoPlay: false });
    }
  });
}

function setRenameVisibility(vis) {
  pendingRenameVisibility = vis === "private" ? "private" : "shared";
  setTogglePair("renameVisSharedBtn", "renameVisPrivateBtn", pendingRenameVisibility === "shared");
}

export function openRenameModal(showId) {
  const show = state.shows.find((s) => s.id === showId);
  if (!show) return;
  state.pendingRenameShowId = showId;

  const input = byId("renameShowInput");
  input.value = show.name;

  const titleEl = byId("renameModalTitle");
  const saveBtn = byId("confirmRenameShowBtn");
  const visField = byId("renameVisibilityField");
  if (state.authEnabled) {
    if (titleEl) titleEl.textContent = show.media_type === "movie" ? "Edit Movie" : "Edit Show";
    if (saveBtn) saveBtn.textContent = "Save Changes";
    visField?.classList.remove("hidden");
    setRenameVisibility(show.visibility || "shared");
  } else {
    if (titleEl) titleEl.textContent = "Rename Show";
    if (saveBtn) saveBtn.textContent = "Save Name";
    visField?.classList.add("hidden");
  }

  setError("renameModalError", "");
  renameModalHandle?.open();
  input.focus();
  input.select();
}

async function confirmRenameShow() {
  const showId = state.pendingRenameShowId;
  const newName = byId("renameShowInput").value.trim();
  if (!showId || !newName) {
    setError("renameModalError", "Please enter a name.");
    return;
  }

  await runBusyWithError(byId("confirmRenameShowBtn"), null, "renameModalError", async () => {
    if (state.e2eeEnabled) {
      await updateVaultItemMeta(showId, {
        name: newName,
        visibility: pendingRenameVisibility,
      });
    } else {
      const payload = state.authEnabled
        ? { name: newName, visibility: pendingRenameVisibility }
        : { name: newName };
      await api(`/api/shows/${encodePath(showId)}`, {
        method: "PATCH",
        body: JSON.stringify(payload),
      });
    }
    renameModalHandle?.close();
    showToast(
      state.authEnabled ? `Updated "${newName}"` : `Renamed show to "${newName}"`,
      "success"
    );
    await modalCallbacks.onLibraryChanged();
  });
}

export function openDeleteModal(showId) {
  const show = state.shows.find((s) => s.id === showId);
  if (!show) return;
  state.pendingDeleteShowId = showId;

  const titleEl = byId("confirmModalTitle");
  if (titleEl) titleEl.textContent = show.media_type === "movie" ? "Remove Movie" : "Remove Show";
  byId("confirmModalMessage").textContent = `Remove "${show.name}" from your Notflix library?`;

  const subtext = byId("confirmModalSubtext");
  if (subtext) {
    subtext.textContent = show.is_managed_upload
      ? "Uploaded files for this item will be permanently removed from the server."
      : "Your video files on disk will not be modified or deleted.";
  }

  deleteModalHandle?.open();
  byId("cancelConfirmModalBtn").focus();
}

async function confirmDeleteShow() {
  const showId = state.pendingDeleteShowId;
  if (!showId) return;
  await withButtonBusy(byId("confirmDeleteShowBtn"), null, async () => {
    try {
      if (state.e2eeEnabled) {
        await deleteVaultItem(showId);
      } else {
        await api(`/api/shows/${encodePath(showId)}`, { method: "DELETE" });
      }
      deleteModalHandle?.close();
      showToast("Removed show from library");
      await modalCallbacks.onLibraryChanged();
    } catch (err) {
      showToast(`Remove failed: ${err.message}`);
    }
  });
}

export function initLibraryModals(hooks = {}) {
  modalCallbacks = { ...modalCallbacks, ...hooks };

  addModalHandle = registerModal({
    backdropId: "addModalBackdrop",
    closeIds: ["closeAddModalBtn", "cancelAddModalBtn"],
  });
  renameModalHandle = registerModal({
    backdropId: "renameModalBackdrop",
    closeIds: ["closeRenameModalBtn", "cancelRenameModalBtn"],
    onClose: () => {
      state.pendingRenameShowId = null;
    },
  });
  deleteModalHandle = registerModal({
    backdropId: "confirmModalBackdrop",
    closeIds: ["closeConfirmModalBtn", "cancelConfirmModalBtn"],
    onClose: () => {
      state.pendingDeleteShowId = null;
    },
  });

  byId("browserList").addEventListener("click", (ev) => {
    const btn = ev.target.closest("[data-dir-path]");
    if (btn) browseDirectory(btn.dataset.dirPath);
  });

  const folderPathInput = byId("folderPathInput");
  const openCurrentPath = () => browseDirectory(folderPathInput.value.trim());
  byId("browseGoBtn").addEventListener("click", openCurrentPath);
  byId("browseHomeBtn").addEventListener("click", () => browseDirectory(""));
  byId("browseUpBtn").addEventListener("click", () => {
    if (state.browseParent) browseDirectory(state.browseParent);
  });
  folderPathInput.addEventListener("keydown", (ev) => {
    if (ev.key === "Enter") openCurrentPath();
  });
  byId("showNameInput").addEventListener("keydown", (ev) => {
    if (ev.key === "Enter") confirmAddShow();
  });
  byId("browserFilterInput").addEventListener("input", renderBrowserDirs);
  byId("confirmAddShowBtn").addEventListener("click", confirmAddShow);

  byId("renameVisSharedBtn")?.addEventListener("click", () => setRenameVisibility("shared"));
  byId("renameVisPrivateBtn")?.addEventListener("click", () => setRenameVisibility("private"));
  byId("renameShowInput").addEventListener("keydown", (ev) => {
    if (ev.key === "Enter") confirmRenameShow();
  });
  byId("confirmRenameShowBtn").addEventListener("click", confirmRenameShow);
  byId("confirmDeleteShowBtn").addEventListener("click", confirmDeleteShow);
}
