// Upload modal DOM rendering, progress display, and file/dropzone pickers.

import {
  byId,
  clearInputs,
  el,
  formatBytes,
  pluralize,
  setError,
  setHidden,
  setTogglePair,
} from "./utils.js";
import { state } from "./state.js";
import { extractDroppedEntries } from "./upload-files.js";
import { formatEta } from "./upload-transport.js";

const UPLOAD_FORM_CONTROL_IDS = [
  "uploadTypeTvBtn",
  "uploadTypeMovieBtn",
  "uploadDestNewBtn",
  "uploadDestExistingBtn",
  "uploadTitleInput",
  "uploadExistingShowSelect",
  "uploadVisSharedBtn",
  "uploadVisPrivateBtn",
  "uploadTabServerFolder",
  "e2eeDetectIntrosToggle",
  "e2eeStoryboardsToggle",
  "e2eeFetchPosterToggle",
  "e2eeRemuxToggle",
];

const E2EE_TOGGLE_IDS = [
  "e2eeDetectIntrosToggle",
  "e2eeStoryboardsToggle",
  "e2eeFetchPosterToggle",
  "e2eeRemuxToggle",
];

export function getManageableTvShows() {
  return state.shows.filter((s) => s.can_manage !== false && s.media_type !== "movie");
}

export function populateExistingShowsDropdown(preselectId = null) {
  const select = byId("uploadExistingShowSelect");
  if (!select) return;
  const frag = document.createDocumentFragment();
  for (const s of getManageableTvShows()) {
    frag.appendChild(
      el(
        "option",
        { value: s.id, selected: Boolean(preselectId && s.id === preselectId) },
        s.name,
      ),
    );
  }
  select.replaceChildren(frag);
}

export function syncUploadFormUI({
  mediaType,
  tvDestMode,
  visibility,
  isUploading,
  selectedCount,
}) {
  const isTv = mediaType === "tv";
  const hasManageableTv = getManageableTvShows().length > 0;
  const resolvedDestMode =
    (!isTv || !hasManageableTv) && tvDestMode === "existing" ? "new" : tvDestMode;
  const isExisting = isTv && resolvedDestMode === "existing";

  setTogglePair("uploadTypeTvBtn", "uploadTypeMovieBtn", isTv);
  setTogglePair("uploadDestNewBtn", "uploadDestExistingBtn", !isExisting);
  setTogglePair("uploadVisSharedBtn", "uploadVisPrivateBtn", visibility === "shared");

  byId("uploadTvDestRow")?.classList.toggle("hidden", !isTv);
  const existingBtn = byId("uploadDestExistingBtn");
  if (existingBtn) {
    existingBtn.disabled = !hasManageableTv;
    existingBtn.title = hasManageableTv
      ? "Add episodes to an existing TV show"
      : "No manageable TV shows available yet";
  }

  setHidden(["uploadTitleField", "uploadVisibilityField"], isExisting);
  byId("uploadExistingShowField")?.classList.toggle("hidden", !isExisting);

  const titleLabel = byId("uploadTitleLabel");
  if (titleLabel) titleLabel.textContent = isTv ? "Show Title" : "Movie Title";
  const titleInput = byId("uploadTitleInput");
  if (titleInput) {
    titleInput.placeholder = isTv
      ? "Auto-filled from folder or enter show name"
      : "Auto-filled from filename or enter movie title";
  }

  const startBtn = byId("startUploadBtn");
  if (startBtn) startBtn.disabled = isUploading || selectedCount === 0;

  return resolvedDestMode;
}

export function renderSelectedFilesUI({
  selectedItems,
  skippedUnsupportedCount,
  isUploading,
}) {
  const listEl = byId("uploadFileList");
  const quotaWarn = byId("uploadQuotaWarning");

  if (!selectedItems.length) {
    setHidden(["uploadSelectionBox", "uploadQuotaWarning"], true);
    listEl?.replaceChildren();
    return;
  }

  byId("uploadSelectionBox")?.classList.remove("hidden");
  let totalBytes = 0;
  const counts = { video: 0, subtitle: 0, poster: 0 };
  for (const it of selectedItems) {
    totalBytes += it.file.size;
    counts[it.kind] += 1;
  }

  const parts = [];
  if (counts.video > 0) parts.push(pluralize(counts.video, "video"));
  if (counts.subtitle > 0) parts.push(pluralize(counts.subtitle, "subtitle"));
  if (counts.poster > 0) parts.push(pluralize(counts.poster, "image"));
  let summary = `${parts.join(", ")} · ${formatBytes(totalBytes)}`;
  if (skippedUnsupportedCount > 0) {
    summary += ` (${skippedUnsupportedCount} unsupported skipped)`;
  }
  byId("uploadSelectionSummary").textContent = summary;

  const user = state.currentUser;
  const quota = Number(user?.quota_bytes || 0);
  const used = Number(user?.storage_used_bytes || 0);
  if (quota > 0 && used + totalBytes > quota) {
    const remaining = Math.max(0, quota - used);
    quotaWarn.textContent = `Selection (${formatBytes(totalBytes)}) exceeds your remaining storage quota (${formatBytes(remaining)} free).`;
    quotaWarn.classList.remove("hidden");
  } else {
    quotaWarn.classList.add("hidden");
  }

  const iconFor = { video: "🎬", subtitle: "💬", poster: "🖼" };
  const frag = document.createDocumentFragment();
  for (let i = 0; i < selectedItems.length; i++) {
    const item = selectedItems[i];
    frag.appendChild(
      el(
        "div",
        { className: "upload-file-row" },
        el("span", { className: "upload-file-icon", "aria-hidden": "true" }, iconFor[item.kind]),
        el("span", { className: "upload-file-name", title: item.relativePath }, item.relativePath),
        el("span", { className: "upload-file-size muted" }, formatBytes(item.file.size)),
        !isUploading
          ? el(
              "button",
              {
                className: "icon-btn upload-file-remove",
                type: "button",
                dataset: { removeUploadIdx: String(i) },
                title: "Remove file",
                "aria-label": `Remove ${item.relativePath}`,
              },
              "✕",
            )
          : null,
      ),
    );
  }
  listEl.replaceChildren(frag);
}

export function setUploadingUIState(active) {
  byId("uploadFormControls")?.classList.toggle("is-uploading", active);
  setHidden(["uploadProgressBox", "cancelUploadActiveBtn"], !active);
  setHidden(
    ["cancelUploadModalBtn", "startUploadBtn", "uploadDropzone", "uploadClearFilesBtn"],
    active,
  );

  for (const id of UPLOAD_FORM_CONTROL_IDS) {
    const node = byId(id);
    if (node) node.disabled = active;
  }
}

export function updateUploadProgressUI({
  label,
  detail = null,
  pct = null,
  uploadedBytes = null,
  totalBytes = null,
  speedBps = 0,
  idleStatus = "Starting…",
}) {
  const fileLabel = byId("uploadCurrentFileLabel");
  if (fileLabel && label !== undefined) fileLabel.textContent = label;

  let resolvedPct = pct;
  if (resolvedPct === null && totalBytes !== null) {
    resolvedPct =
      totalBytes > 0 ? Math.max(0, Math.min(100, (uploadedBytes / totalBytes) * 100)) : 100;
  }
  if (resolvedPct !== null && Number.isFinite(resolvedPct)) {
    const clamped = Math.max(0, Math.min(100, resolvedPct));
    byId("uploadPercentLabel").textContent = `${Math.round(clamped)}%`;
    byId("uploadProgressFill").style.width = `${clamped.toFixed(1)}%`;
  }

  if (uploadedBytes !== null && totalBytes !== null) {
    byId("uploadBytesLabel").textContent = `${formatBytes(uploadedBytes)} / ${formatBytes(totalBytes)}`;
  }

  const etaLabel = byId("uploadSpeedEtaLabel");
  if (!etaLabel) return;
  if (detail !== null) {
    etaLabel.textContent = detail;
  } else if (speedBps > 0 && totalBytes !== null && uploadedBytes !== null) {
    const mbps = speedBps / (1024 * 1024);
    const eta = Math.max(0, totalBytes - uploadedBytes) / speedBps;
    etaLabel.textContent = `${mbps.toFixed(1)} MB/s · ${formatEta(eta)}`;
  } else {
    etaLabel.textContent = idleStatus;
  }
}

export function configureE2eeUploadOptionsUI({ e2eeEnabled, admin }) {
  byId("uploadSourceTabs")?.classList.toggle("hidden", e2eeEnabled || !admin);
  byId("uploadTabServerFolder")?.classList.toggle("hidden", e2eeEnabled || !admin);
  byId("e2eeUploadOptions")?.classList.toggle("hidden", !e2eeEnabled);
  if (e2eeEnabled) {
    for (const id of E2EE_TOGGLE_IDS) {
      const toggle = byId(id);
      if (toggle) toggle.checked = true;
    }
  }
}

export function readE2eeUploadOptions() {
  return {
    detectIntrosEnabled: Boolean(byId("e2eeDetectIntrosToggle")?.checked),
    storyboardsEnabled: Boolean(byId("e2eeStoryboardsToggle")?.checked),
    fetchPosterEnabled: Boolean(byId("e2eeFetchPosterToggle")?.checked),
    remuxEnabled: Boolean(byId("e2eeRemuxToggle")?.checked),
  };
}

export function resetUploadFormDOM() {
  setError("uploadModalError", "");
  clearInputs(["uploadTitleInput", "uploadFilesInput", "uploadFolderInput"]);
  byId("uploadProgressFill").style.width = "0%";
}

export function applySuggestedUploadTitle(suggestedTitle, tvDestMode) {
  const titleInput = byId("uploadTitleInput");
  if (titleInput && !titleInput.value.trim() && suggestedTitle && tvDestMode !== "existing") {
    titleInput.value = suggestedTitle;
  }
}

export function readUploadTargetInputs(isExisting) {
  return {
    title: byId("uploadTitleInput").value.trim(),
    initialTargetShowId: isExisting ? byId("uploadExistingShowSelect").value : null,
  };
}

export function focusUploadTitleInput() {
  byId("uploadTitleInput")?.focus();
}

export function setUploadBytesLabel(text) {
  const elNode = byId("uploadBytesLabel");
  if (elNode) elNode.textContent = text;
}

export function bindFilePicker(btnId, inputId, { isUploading, onFiles, opts = {} }) {
  const input = byId(inputId);
  byId(btnId)?.addEventListener("click", () => {
    if (isUploading() || !input) return;
    input.value = "";
    input.click();
  });
  input?.addEventListener("change", () => {
    const files = Array.from(input.files || []);
    if (files.length) onFiles(files, opts);
  });
}

export function bindDropzone(dropzone, { isUploading, onFiles }) {
  if (!dropzone) return;
  let dragDepth = 0;
  dropzone.addEventListener("dragenter", (ev) => {
    ev.preventDefault();
    if (isUploading()) return;
    dragDepth += 1;
    dropzone.classList.add("is-dragover");
  });
  dropzone.addEventListener("dragover", (ev) => ev.preventDefault());
  dropzone.addEventListener("dragleave", (ev) => {
    ev.preventDefault();
    dragDepth = Math.max(0, dragDepth - 1);
    if (dragDepth === 0) dropzone.classList.remove("is-dragover");
  });
  dropzone.addEventListener("drop", async (ev) => {
    ev.preventDefault();
    dragDepth = 0;
    dropzone.classList.remove("is-dragover");
    if (isUploading()) return;
    const entries = await extractDroppedEntries(ev.dataTransfer);
    if (entries.length) onFiles(entries);
  });
}
