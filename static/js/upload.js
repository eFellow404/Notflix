import {
  api,
  byId,
  clearInputs,
  el,
  encodePath,
  formatBytes,
  pluralize,
  setError,
  setHidden,
  setTogglePair,
  showToast,
} from "./utils.js";
import { state } from "./state.js";
import { registerModal } from "./library-modals.js";
import { applyServerModeUI, checkAuthStatus, isAdmin } from "./auth.js";
import { getVaultItemKey } from "./crypto.js";
import { extractDroppedEntries, normalizeSelectedFiles } from "./upload-files.js";
import {
  DEFAULT_CHUNK_SIZE,
  cleanupVaultUploads,
  createSpeedTracker,
  ensureNotAborted,
  formatEta,
  uploadBlobChunks,
} from "./upload-transport.js";
import { executeE2eeUploadPipeline } from "./upload-e2ee.js";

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

let uploadCallbacks = {
  onLibraryChanged: async () => {},
  onOpenServerFolder: () => {},
};

let uploadModalHandle = null;
let mediaType = "tv"; // "tv" | "movie"
let tvDestMode = "new"; // "new" | "existing"
let visibility = "shared"; // "shared" | "private"
let selectedItems = []; // [{ file, relativePath, kind }]
let skippedUnsupportedCount = 0;

let isUploading = false;
let activeAbortController = null;
let activeUploadId = null;
let uploadCancelled = false;

function getManageableTvShows() {
  return state.shows.filter((s) => s.can_manage !== false && s.media_type !== "movie");
}

function populateExistingShowsDropdown(preselectId = null) {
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

function syncUploadFormUI() {
  const isTv = mediaType === "tv";
  const hasManageableTv = getManageableTvShows().length > 0;
  if ((!isTv || !hasManageableTv) && tvDestMode === "existing") {
    tvDestMode = "new";
  }
  const isExisting = isTv && tvDestMode === "existing";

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
  if (startBtn) startBtn.disabled = isUploading || selectedItems.length === 0;
}

function renderSelectedFilesUI() {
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

function addFilesFromRawEntries(rawEntries, { replace = false } = {}) {
  setError("uploadModalError", "");
  const { items, skipped, suggestedTitle } = normalizeSelectedFiles(rawEntries);
  if (replace) {
    selectedItems = items;
    skippedUnsupportedCount = skipped;
  } else {
    const map = new Map(selectedItems.map((it) => [it.relativePath, it]));
    for (const it of items) map.set(it.relativePath, it);
    selectedItems = Array.from(map.values());
    skippedUnsupportedCount += skipped;
  }

  if (items.length === 0 && skipped > 0) {
    setError(
      "uploadModalError",
      "No supported video, subtitle, or image files were found in your selection.",
    );
  }

  const titleInput = byId("uploadTitleInput");
  if (titleInput && !titleInput.value.trim() && suggestedTitle && tvDestMode !== "existing") {
    titleInput.value = suggestedTitle;
  }

  renderSelectedFilesUI();
  syncUploadFormUI();
}

function setUploadingUIState(active) {
  isUploading = active;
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

  renderSelectedFilesUI();
  if (!active) syncUploadFormUI();
}

function updateUploadProgressUI({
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

function buildTargetPayload({ batchId, targetShowId, title }) {
  const body = batchId ? { batch_id: batchId } : {};
  if (targetShowId) {
    body.target_show_id = targetShowId;
  } else {
    Object.assign(body, { show_name: title, media_type: mediaType, visibility });
  }
  return body;
}

async function uploadSinglePlaintextFile(item, ctx) {
  const { signal, isMultiFile, onBytes } = ctx;
  const isCancelled = () => uploadCancelled;
  ensureNotAborted(signal, isCancelled);

  const initRes = await api("/api/uploads/init", {
    method: "POST",
    body: JSON.stringify({
      ...buildTargetPayload(ctx),
      relative_path: item.relativePath,
      total_bytes: item.file.size,
    }),
    signal,
  });

  const uploadId = initRes.upload_id;
  activeUploadId = uploadId;
  if (initRes.batch_id) ctx.batchId = initRes.batch_id;
  if (initRes.target_show_id) ctx.targetShowId = initRes.target_show_id;

  const rawChunk = Number(initRes.chunk_size);
  const chunkSize = Number.isFinite(rawChunk) && rawChunk > 0 ? rawChunk : DEFAULT_CHUNK_SIZE;

  await uploadBlobChunks({
    uploadId,
    blob: item.file,
    chunkSize,
    initialOffset: Number(initRes.offset || 0),
    basePath: "/api/uploads",
    signal,
    isCancelled,
    onBytes,
  });

  const completeRes = await api(`/api/uploads/${encodePath(uploadId)}/complete`, {
    method: "POST",
    body: JSON.stringify({ defer_scan: isMultiFile }),
    signal,
  });
  activeUploadId = null;

  if (completeRes.batch_id) ctx.batchId = completeRes.batch_id;
  if (completeRes.target_show_id) ctx.targetShowId = completeRes.target_show_id;
  if (completeRes.show) ctx.finalShow = completeRes.show;
}

async function cancelActiveUpload() {
  if (!isUploading) return;
  uploadCancelled = true;
  const uploadIdToCancel = activeUploadId;
  activeUploadId = null;

  if (activeAbortController) {
    activeAbortController.abort();
    activeAbortController = null;
  }

  if (uploadIdToCancel) {
    const deleteBase = state.e2eeEnabled ? "/api/vault/uploads" : "/api/uploads";
    try {
      await api(`${deleteBase}/${encodePath(uploadIdToCancel)}`, {
        method: "DELETE",
        skipAuthRedirect: true,
      });
    } catch {
      // Best-effort cleanup on server
    }
  }
}

async function finishUploadSuccess(toastMessage) {
  setUploadingUIState(false);
  resetUploadState();
  uploadModalHandle?.close({ force: true });
  showToast(toastMessage, "success");
  await uploadCallbacks.onLibraryChanged();
  checkAuthStatus()
    .then(() => applyServerModeUI())
    .catch(() => {});
}

async function runE2eeUpload({ isTv, isExisting, title, initialTargetShowId }) {
  const videoItems = selectedItems.filter((it) => it.kind === "video");
  const subtitleItems = selectedItems.filter((it) => it.kind === "subtitle");
  const posterItems = selectedItems.filter((it) => it.kind === "poster");

  if (videoItems.length === 0) {
    setError("uploadModalError", "Please select at least one video file.");
    return;
  }

  const existingVaultItem = isExisting ? state.vaultItemsById?.get(initialTargetShowId) || null : null;
  const existingShowSummary = isExisting
    ? state.shows.find((s) => s.id === initialTargetShowId) || null
    : null;
  const existingKey = isExisting ? getVaultItemKey(initialTargetShowId) : null;
  if (isExisting && !existingKey) {
    setError(
      "uploadModalError",
      "Vault key for this show is unavailable. Please unlock your vault again.",
    );
    return;
  }

  const options = {
    detectIntrosEnabled: Boolean(byId("e2eeDetectIntrosToggle")?.checked),
    storyboardsEnabled: Boolean(byId("e2eeStoryboardsToggle")?.checked),
    fetchPosterEnabled: Boolean(byId("e2eeFetchPosterToggle")?.checked),
    remuxEnabled: Boolean(byId("e2eeRemuxToggle")?.checked),
  };

  uploadCancelled = false;
  activeAbortController = new AbortController();
  const { signal } = activeAbortController;
  const uploadedIds = [];
  setUploadingUIState(true);
  byId("uploadBytesLabel").textContent = "Preparing…";

  try {
    const { uploadedCount, effectiveTitle } = await executeE2eeUploadPipeline({
      videoItems,
      subtitleItems,
      posterItems,
      isTv,
      isExisting,
      title,
      mediaType,
      visibility,
      initialTargetShowId,
      existingVaultItem,
      existingShowSummary,
      existingKey,
      options,
      signal,
      isCancelled: () => uploadCancelled,
      uploadedIds,
      onUploadId: (id) => {
        activeUploadId = id;
      },
      onProgress: (p) => updateUploadProgressUI(p),
      onStage: (label, detail, pct) => updateUploadProgressUI({ label, detail, pct }),
    });

    await finishUploadSuccess(
      isExisting
        ? `Encrypted & added ${pluralize(uploadedCount, "episode")} to "${effectiveTitle}"`
        : `Encrypted & uploaded "${effectiveTitle}" (${pluralize(uploadedCount, "video")})`,
    );
  } catch (err) {
    const wasAborted = uploadCancelled || err.name === "AbortError";
    if (uploadedIds.length > 0) {
      await cleanupVaultUploads(uploadedIds);
    }
    setUploadingUIState(false);
    activeAbortController = null;
    activeUploadId = null;

    if (wasAborted) {
      showToast("Upload cancelled");
    } else if (err.status !== 401) {
      setError("uploadModalError", err.message || "Encrypted upload failed.");
    }
  }
}

async function runPlaintextUpload({ isExisting, title, initialTargetShowId }) {
  const totalBytes = selectedItems.reduce((acc, it) => acc + it.file.size, 0);
  const isMultiFile = selectedItems.length > 1;
  let completedBytes = 0;

  uploadCancelled = false;
  activeAbortController = new AbortController();
  const { signal } = activeAbortController;
  setUploadingUIState(true);

  const computeSpeed = createSpeedTracker();
  const reportProgress = (fileIndex, fileName, uploadedBytes) => {
    const label =
      selectedItems.length > 1
        ? `Uploading ${fileIndex + 1} of ${selectedItems.length}: ${fileName}`
        : `Uploading: ${fileName}`;
    updateUploadProgressUI({
      label,
      uploadedBytes,
      totalBytes,
      speedBps: computeSpeed(uploadedBytes),
      idleStatus: "Starting…",
    });
  };

  const ctx = {
    batchId: null,
    targetShowId: initialTargetShowId,
    title,
    isMultiFile,
    signal,
    finalShow: null,
    onBytes: () => {},
  };

  try {
    for (let idx = 0; idx < selectedItems.length; idx++) {
      const item = selectedItems[idx];
      reportProgress(idx, item.relativePath, completedBytes);
      ctx.onBytes = (fileBytes) => reportProgress(idx, item.relativePath, completedBytes + fileBytes);
      await uploadSinglePlaintextFile(item, ctx);
      completedBytes += item.file.size;
      reportProgress(idx, item.relativePath, completedBytes);
    }

    if (isMultiFile || !ctx.finalShow) {
      updateUploadProgressUI({ label: "Finalizing & scanning library…" });
      const finRes = await api("/api/uploads/finalize", {
        method: "POST",
        body: JSON.stringify(buildTargetPayload(ctx)),
        signal,
      });
      if (finRes.show) ctx.finalShow = finRes.show;
    }

    const uploadedCount = selectedItems.length;
    const label = ctx.finalShow?.name || title || "media";
    await finishUploadSuccess(
      isExisting
        ? `Added ${pluralize(uploadedCount, "file")} to "${label}"`
        : `Uploaded "${label}" (${pluralize(uploadedCount, "file")})`,
    );
  } catch (err) {
    const wasAborted = uploadCancelled || err.name === "AbortError";
    setUploadingUIState(false);
    activeAbortController = null;
    activeUploadId = null;

    if (wasAborted) {
      showToast("Upload cancelled");
    } else if (err.status !== 401) {
      setError("uploadModalError", err.message || "Upload failed.");
    }
  }
}

async function startUpload() {
  if (isUploading || selectedItems.length === 0) return;
  setError("uploadModalError", "");

  const isTv = mediaType === "tv";
  const isExisting = isTv && tvDestMode === "existing";
  const title = byId("uploadTitleInput").value.trim();
  const initialTargetShowId = isExisting ? byId("uploadExistingShowSelect").value : null;

  if (!isExisting && !title) {
    setError(
      "uploadModalError",
      isTv ? "Please enter a show title." : "Please enter a movie title.",
    );
    byId("uploadTitleInput")?.focus();
    return;
  }
  if (isExisting && !initialTargetShowId) {
    setError("uploadModalError", "Please choose an existing TV show.");
    return;
  }

  if (state.e2eeEnabled) {
    await runE2eeUpload({ isTv, isExisting, title, initialTargetShowId });
    return;
  }
  await runPlaintextUpload({ isExisting, title, initialTargetShowId });
}

function resetUploadState() {
  selectedItems = [];
  skippedUnsupportedCount = 0;
  mediaType = "tv";
  tvDestMode = "new";
  visibility = "shared";
  setError("uploadModalError", "");
  clearInputs(["uploadTitleInput", "uploadFilesInput", "uploadFolderInput"]);
  byId("uploadProgressFill").style.width = "0%";
}

export function openUploadModal({ targetShowId = null } = {}) {
  if (isUploading) {
    uploadModalHandle?.open();
    return;
  }

  resetUploadState();
  populateExistingShowsDropdown(targetShowId);

  if (targetShowId && getManageableTvShows().some((s) => s.id === targetShowId)) {
    mediaType = "tv";
    tvDestMode = "existing";
  }

  const e2eeOn = Boolean(state.e2eeEnabled);
  byId("uploadSourceTabs")?.classList.toggle("hidden", e2eeOn || !isAdmin());
  byId("uploadTabServerFolder")?.classList.toggle("hidden", e2eeOn || !isAdmin());
  byId("e2eeUploadOptions")?.classList.toggle("hidden", !e2eeOn);
  if (e2eeOn) {
    const isCoarse = Boolean(window.matchMedia?.("(pointer: coarse)")?.matches);
    const introToggle = byId("e2eeDetectIntrosToggle");
    if (introToggle) introToggle.checked = !isCoarse;
    const sbToggle = byId("e2eeStoryboardsToggle");
    if (sbToggle) sbToggle.checked = true;
    const posterToggle = byId("e2eeFetchPosterToggle");
    if (posterToggle) posterToggle.checked = true;
    const remuxToggle = byId("e2eeRemuxToggle");
    if (remuxToggle) remuxToggle.checked = true;
  }
  syncUploadFormUI();
  renderSelectedFilesUI();
  uploadModalHandle?.open();
}

function bindFilePicker(btnId, inputId, opts) {
  const input = byId(inputId);
  byId(btnId)?.addEventListener("click", () => {
    if (isUploading || !input) return;
    input.value = "";
    input.click();
  });
  input?.addEventListener("change", () => {
    const files = Array.from(input.files || []);
    if (files.length) addFilesFromRawEntries(files, opts);
  });
}

function bindDropzone(dropzone) {
  if (!dropzone) return;
  let dragDepth = 0;
  dropzone.addEventListener("dragenter", (ev) => {
    ev.preventDefault();
    if (isUploading) return;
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
    if (isUploading) return;
    const entries = await extractDroppedEntries(ev.dataTransfer);
    if (entries.length) addFilesFromRawEntries(entries);
  });
}

export function initUpload(hooks = {}) {
  uploadCallbacks = { ...uploadCallbacks, ...hooks };

  uploadModalHandle = registerModal({
    backdropId: "uploadModalBackdrop",
    closeIds: ["closeUploadModalBtn", "cancelUploadModalBtn"],
    canClose: () => !isUploading,
    onClose: () => {
      if (!isUploading) setError("uploadModalError", "");
    },
  });

  byId("uploadTabServerFolder")?.addEventListener("click", () => {
    if (isUploading || !isAdmin()) return;
    uploadModalHandle?.close({ force: true });
    uploadCallbacks.onOpenServerFolder();
  });

  const toggles = [
    ["uploadTypeTvBtn", () => { mediaType = "tv"; }],
    ["uploadTypeMovieBtn", () => { mediaType = "movie"; }],
    ["uploadDestNewBtn", () => { tvDestMode = "new"; }],
    [
      "uploadDestExistingBtn",
      () => {
        if (!getManageableTvShows().length) return false;
        tvDestMode = "existing";
      },
    ],
    ["uploadVisSharedBtn", () => { visibility = "shared"; }],
    ["uploadVisPrivateBtn", () => { visibility = "private"; }],
  ];
  for (const [id, apply] of toggles) {
    byId(id)?.addEventListener("click", () => {
      if (isUploading || apply() === false) return;
      syncUploadFormUI();
    });
  }

  bindFilePicker("uploadChooseFilesBtn", "uploadFilesInput");
  bindFilePicker("uploadChooseFolderBtn", "uploadFolderInput", { replace: true });
  bindDropzone(byId("uploadDropzone"));

  byId("uploadFileList")?.addEventListener("click", (ev) => {
    if (isUploading) return;
    const btn = ev.target.closest("[data-remove-upload-idx]");
    if (!btn) return;
    const idx = Number(btn.dataset.removeUploadIdx);
    if (Number.isInteger(idx) && idx >= 0 && idx < selectedItems.length) {
      selectedItems.splice(idx, 1);
      renderSelectedFilesUI();
      syncUploadFormUI();
    }
  });

  byId("uploadClearFilesBtn")?.addEventListener("click", () => {
    if (isUploading) return;
    selectedItems = [];
    skippedUnsupportedCount = 0;
    setError("uploadModalError", "");
    renderSelectedFilesUI();
    syncUploadFormUI();
  });

  byId("startUploadBtn")?.addEventListener("click", startUpload);
  byId("cancelUploadActiveBtn")?.addEventListener("click", cancelActiveUpload);
}
