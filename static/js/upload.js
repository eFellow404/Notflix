// Browser upload session orchestration (plaintext chunked uploads & E2EE vault uploads).

import { api, byId, encodePath, pluralize, setError, showToast } from "./utils.js";
import { state } from "./state.js";
import { registerModal } from "./library-modals.js";
import { applyServerModeUI, checkAuthStatus, isAdmin } from "./auth.js";
import { getVaultItemKey } from "./crypto.js";
import { normalizeSelectedFiles } from "./upload-files.js";
import {
  DEFAULT_CHUNK_SIZE,
  cleanupVaultUploads,
  createSpeedTracker,
  ensureNotAborted,
  uploadBlobChunks,
} from "./upload-transport.js";
import { executeE2eeUploadPipeline } from "./upload-e2ee.js";
import {
  applySuggestedUploadTitle,
  bindDropzone,
  bindFilePicker,
  configureE2eeUploadOptionsUI,
  focusUploadTitleInput,
  getManageableTvShows,
  populateExistingShowsDropdown,
  readE2eeUploadOptions,
  readUploadTargetInputs,
  renderSelectedFilesUI,
  resetUploadFormDOM,
  setUploadBytesLabel,
  setUploadingUIState,
  syncUploadFormUI,
  updateUploadProgressUI,
} from "./upload-ui.js";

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

function syncForm() {
  tvDestMode = syncUploadFormUI({
    mediaType,
    tvDestMode,
    visibility,
    isUploading,
    selectedCount: selectedItems.length,
  });
}

function renderFiles() {
  renderSelectedFilesUI({ selectedItems, skippedUnsupportedCount, isUploading });
}

function setUploadingState(active) {
  isUploading = active;
  setUploadingUIState(active);
  renderFiles();
  if (!active) syncForm();
}

function beginUploadSession() {
  uploadCancelled = false;
  activeAbortController = new AbortController();
  setUploadingState(true);
  return activeAbortController.signal;
}

function resetUploadState() {
  selectedItems = [];
  skippedUnsupportedCount = 0;
  mediaType = "tv";
  tvDestMode = "new";
  visibility = "shared";
  resetUploadFormDOM();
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
  applySuggestedUploadTitle(suggestedTitle, tvDestMode);
  renderFiles();
  syncForm();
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
  setUploadingState(false);
  resetUploadState();
  uploadModalHandle?.close({ force: true });
  showToast(toastMessage, "success");
  await uploadCallbacks.onLibraryChanged();
  checkAuthStatus()
    .then(() => applyServerModeUI())
    .catch(() => {});
}

async function handleUploadError(err, fallbackMsg, uploadedIds = null) {
  const wasAborted = uploadCancelled || err.name === "AbortError";
  if (uploadedIds && uploadedIds.length > 0) {
    await cleanupVaultUploads(uploadedIds);
  }
  setUploadingState(false);
  activeAbortController = null;
  activeUploadId = null;

  if (wasAborted) {
    showToast("Upload cancelled");
  } else if (err.status !== 401) {
    setError("uploadModalError", err.message || fallbackMsg);
  }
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
  const existingShowSummary = isExisting ? state.shows.find((s) => s.id === initialTargetShowId) || null : null;
  const existingKey = isExisting ? getVaultItemKey(initialTargetShowId) : null;
  if (isExisting && !existingKey) {
    setError("uploadModalError", "Vault key for this show is unavailable. Please unlock your vault again.");
    return;
  }

  const options = readE2eeUploadOptions();
  const signal = beginUploadSession();
  const uploadedIds = [];
  setUploadBytesLabel("Preparing…");

  try {
    const { uploadedCount, effectiveTitle } = await executeE2eeUploadPipeline({
      videoItems, subtitleItems, posterItems, isTv, isExisting, title, mediaType, visibility,
      initialTargetShowId, existingVaultItem, existingShowSummary, existingKey, options,
      signal, isCancelled: () => uploadCancelled, uploadedIds,
      onUploadId: (id) => { activeUploadId = id; },
      onProgress: (p) => updateUploadProgressUI(p),
      onStage: (label, detail, pct) => updateUploadProgressUI({ label, detail, pct }),
    });

    await finishUploadSuccess(
      isExisting
        ? `Encrypted & added ${pluralize(uploadedCount, "episode")} to "${effectiveTitle}"`
        : `Encrypted & uploaded "${effectiveTitle}" (${pluralize(uploadedCount, "video")})`,
    );
  } catch (err) {
    await handleUploadError(err, "Encrypted upload failed.", uploadedIds);
  }
}

async function runPlaintextUpload({ isExisting, title, initialTargetShowId }) {
  const totalBytes = selectedItems.reduce((acc, it) => acc + it.file.size, 0);
  const isMultiFile = selectedItems.length > 1;
  let completedBytes = 0;

  const signal = beginUploadSession();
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
    await handleUploadError(err, "Upload failed.");
  }
}

async function startUpload() {
  if (isUploading || selectedItems.length === 0) return;
  setError("uploadModalError", "");

  const isTv = mediaType === "tv";
  const isExisting = isTv && tvDestMode === "existing";
  const { title, initialTargetShowId } = readUploadTargetInputs(isExisting);

  if (!isExisting && !title) {
    setError("uploadModalError", isTv ? "Please enter a show title." : "Please enter a movie title.");
    focusUploadTitleInput();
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

  configureE2eeUploadOptionsUI({ e2eeEnabled: Boolean(state.e2eeEnabled), admin: isAdmin() });
  syncForm();
  renderFiles();
  uploadModalHandle?.open();
}

export function initUpload(hooks = {}) {
  uploadCallbacks = { ...uploadCallbacks, ...hooks };
  uploadModalHandle = registerModal({
    backdropId: "uploadModalBackdrop",
    closeIds: ["closeUploadModalBtn", "cancelUploadModalBtn"],
    canClose: () => !isUploading,
    onClose: () => { if (!isUploading) setError("uploadModalError", ""); },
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
    ["uploadDestExistingBtn", () => { if (!getManageableTvShows().length) return false; tvDestMode = "existing"; }],
    ["uploadVisSharedBtn", () => { visibility = "shared"; }],
    ["uploadVisPrivateBtn", () => { visibility = "private"; }],
  ];
  for (const [id, apply] of toggles) {
    byId(id)?.addEventListener("click", () => {
      if (isUploading || apply() === false) return;
      syncForm();
    });
  }

  const pickerHooks = { isUploading: () => isUploading, onFiles: addFilesFromRawEntries };
  bindFilePicker("uploadChooseFilesBtn", "uploadFilesInput", pickerHooks);
  bindFilePicker("uploadChooseFolderBtn", "uploadFolderInput", { ...pickerHooks, opts: { replace: true } });
  bindDropzone(byId("uploadDropzone"), pickerHooks);

  byId("uploadFileList")?.addEventListener("click", (ev) => {
    if (isUploading) return;
    const btn = ev.target.closest("[data-remove-upload-idx]");
    if (!btn) return;
    const idx = Number(btn.dataset.removeUploadIdx);
    if (Number.isInteger(idx) && idx >= 0 && idx < selectedItems.length) {
      selectedItems.splice(idx, 1);
      renderFiles();
      syncForm();
    }
  });

  byId("uploadClearFilesBtn")?.addEventListener("click", () => {
    if (isUploading) return;
    selectedItems = [];
    skippedUnsupportedCount = 0;
    setError("uploadModalError", "");
    renderFiles();
    syncForm();
  });

  byId("startUploadBtn")?.addEventListener("click", startUpload);
  byId("cancelUploadActiveBtn")?.addEventListener("click", cancelActiveUpload);
}
