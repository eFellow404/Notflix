import {
  api,
  byId,
  clearInputs,
  el,
  encodePath,
  formatBytes,
  notifyUnauthorized,
  parseErrorResponse,
  pluralize,
  setError,
  setHidden,
  setTogglePair,
  showToast,
} from "./utils.js";
import { state } from "./state.js";
import { registerModal } from "./library-modals.js";
import { applyServerModeUI, checkAuthStatus, isAdmin } from "./auth.js";

const VIDEO_EXTS = new Set(
  ".mkv .mp4 .m4v .avi .mov .wmv .flv .webm .ts .m2ts .mts .mpg .mpeg .vob .ogv .3gp".split(" ")
);
const SUBTITLE_EXTS = new Set([".srt", ".vtt"]);
const POSTER_EXTS = new Set([".jpg", ".jpeg", ".png", ".webp"]);

const DEFAULT_CHUNK_SIZE = 4 * 1024 * 1024;
const RETRY_BACKOFF_MS = [500, 1500, 3000];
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

const abortError = () => new DOMException("Aborted", "AbortError");

function classifyFile(name) {
  const idx = name.lastIndexOf(".");
  const ext = idx >= 0 ? name.slice(idx).toLowerCase() : "";
  if (VIDEO_EXTS.has(ext)) return "video";
  if (SUBTITLE_EXTS.has(ext)) return "subtitle";
  if (POSTER_EXTS.has(ext)) return "poster";
  return null;
}

function isHiddenOrIgnoredPath(relPath) {
  const parts = String(relPath || "")
    .replace(/\\/g, "/")
    .split("/")
    .filter(Boolean);
  return parts.some((part) => part.startsWith(".") || part === "__MACOSX");
}

function stripExtension(filename) {
  const idx = filename.lastIndexOf(".");
  return idx > 0 ? filename.slice(0, idx) : filename;
}

function normalizeSelectedFiles(rawEntries) {
  // Accepts raw File objects or { file, rawPath } entries
  const valid = [];
  let skipped = 0;

  for (const entry of rawEntries) {
    const file = entry.file ?? entry;
    const rawPath = String(entry.rawPath || file.webkitRelativePath || file.name)
      .replace(/\\/g, "/")
      .replace(/^\/+/, "");
    const kind = !rawPath || isHiddenOrIgnoredPath(rawPath) ? null : classifyFile(file.name);
    if (!kind) {
      skipped += 1;
      continue;
    }
    valid.push({ file, rawPath, kind });
  }

  // Detect common top-level folder prefix across all files
  let detectedRootFolder = "";
  if (valid.length > 0 && valid.every((v) => v.rawPath.includes("/"))) {
    const firstRoot = valid[0].rawPath.split("/")[0];
    if (firstRoot && valid.every((v) => v.rawPath.startsWith(`${firstRoot}/`))) {
      detectedRootFolder = firstRoot;
    }
  }

  const byPath = new Map();
  for (const v of valid) {
    const relativePath = detectedRootFolder
      ? v.rawPath.slice(detectedRootFolder.length + 1)
      : v.rawPath;
    byPath.set(relativePath, { file: v.file, kind: v.kind, relativePath });
  }

  const items = Array.from(byPath.values());
  let suggestedTitle = detectedRootFolder;
  if (!suggestedTitle && items.length > 0) {
    const firstVideo = items.find((n) => n.kind === "video") || items[0];
    suggestedTitle = stripExtension(firstVideo.file.name).replace(/[._]+/g, " ").trim();
  }

  return { items, skipped, suggestedTitle };
}

function readAllDirectoryEntries(dirReader) {
  return new Promise((resolve, reject) => {
    const all = [];
    const readBatch = () => {
      dirReader.readEntries((entries) => {
        if (!entries.length) {
          resolve(all);
        } else {
          all.push(...entries);
          readBatch();
        }
      }, reject);
    };
    readBatch();
  });
}

async function traverseEntry(entry, prefix = "") {
  if (!entry) return [];
  if (entry.isFile) {
    return new Promise((resolve) => {
      entry.file(
        (file) => resolve([{ file, rawPath: prefix ? `${prefix}/${file.name}` : file.name }]),
        () => resolve([])
      );
    });
  }
  if (entry.isDirectory) {
    const nextPrefix = prefix ? `${prefix}/${entry.name}` : entry.name;
    try {
      const children = await readAllDirectoryEntries(entry.createReader());
      const nested = [];
      for (const child of children) {
        nested.push(...(await traverseEntry(child, nextPrefix)));
      }
      return nested;
    } catch {
      return [];
    }
  }
  return [];
}

async function extractDroppedEntries(dataTransfer) {
  const items = dataTransfer?.items;
  if (items?.length && typeof items[0].webkitGetAsEntry === "function") {
    const entries = Array.from(items)
      .filter((it) => it.kind === "file")
      .map((it) => it.webkitGetAsEntry())
      .filter(Boolean);
    if (entries.length) {
      const results = [];
      for (const entry of entries) {
        results.push(...(await traverseEntry(entry)));
      }
      return results;
    }
  }
  return Array.from(dataTransfer?.files || []);
}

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
        `${s.name} (${pluralize(s.episode_count || 0, "episode")})`
      )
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
              "✕"
            )
          : null
      )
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
      "No supported video, subtitle, or image files were found in your selection."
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
    active
  );

  for (const id of UPLOAD_FORM_CONTROL_IDS) {
    const node = byId(id);
    if (node) node.disabled = active;
  }

  renderSelectedFilesUI();
  if (!active) syncUploadFormUI();
}

function formatEta(seconds) {
  if (!Number.isFinite(seconds) || seconds < 1) return "almost done";
  const s = Math.ceil(seconds);
  if (s < 60) return `~${s}s left`;
  const m = Math.floor(s / 60);
  if (m < 60) return `~${m}m ${s % 60}s left`;
  return `~${Math.floor(m / 60)}h ${m % 60}m left`;
}

function createSpeedTracker() {
  const samples = [{ t: performance.now(), b: 0 }];
  return (currentBytes) => {
    const now = performance.now();
    samples.push({ t: now, b: currentBytes });
    const cutoff = now - 5000;
    while (samples.length > 2 && samples[0].t < cutoff) samples.shift();
    const dtSec = (now - samples[0].t) / 1000;
    const db = currentBytes - samples[0].b;
    return dtSec > 0.15 && db > 0 ? db / dtSec : 0;
  };
}

function updateProgressDisplay({
  fileIndex,
  fileCount,
  fileName,
  uploadedBytes,
  totalBytes,
  speedBps,
}) {
  const pct = totalBytes > 0 ? Math.max(0, Math.min(100, (uploadedBytes / totalBytes) * 100)) : 100;
  byId("uploadCurrentFileLabel").textContent =
    fileCount > 1
      ? `Uploading ${fileIndex + 1} of ${fileCount}: ${fileName}`
      : `Uploading: ${fileName}`;
  byId("uploadPercentLabel").textContent = `${Math.round(pct)}%`;
  byId("uploadProgressFill").style.width = `${pct.toFixed(1)}%`;
  byId("uploadBytesLabel").textContent = `${formatBytes(uploadedBytes)} / ${formatBytes(totalBytes)}`;

  if (speedBps > 0) {
    const mbps = speedBps / (1024 * 1024);
    const eta = Math.max(0, totalBytes - uploadedBytes) / speedBps;
    byId("uploadSpeedEtaLabel").textContent = `${mbps.toFixed(1)} MB/s · ${formatEta(eta)}`;
  } else {
    byId("uploadSpeedEtaLabel").textContent = "Starting…";
  }
}

function sleep(ms, signal) {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) {
      reject(abortError());
      return;
    }
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    const onAbort = () => {
      clearTimeout(timer);
      reject(abortError());
    };
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

async function sendChunkWithRetry(uploadId, offset, blob, signal) {
  let lastErr = null;
  for (let attempt = 0; attempt <= RETRY_BACKOFF_MS.length; attempt++) {
    if (signal.aborted) throw abortError();
    try {
      const res = await fetch(
        `/api/uploads/${encodePath(uploadId)}/chunk?offset=${encodeURIComponent(String(offset))}`,
        {
          method: "PUT",
          credentials: "same-origin",
          headers: { "Content-Type": "application/octet-stream" },
          body: blob,
          signal,
        }
      );

      if (res.status === 401) {
        notifyUnauthorized(`/api/uploads/${uploadId}/chunk`);
        const err = new Error("Session expired. Please sign in again.");
        err.status = 401;
        err.noRetry = true;
        throw err;
      }

      if (!res.ok) {
        const err = new Error(await parseErrorResponse(res, `Chunk upload failed (${res.status})`));
        err.status = res.status;
        if (res.status >= 400 && res.status < 500 && res.status !== 408 && res.status !== 429) {
          err.noRetry = true;
        }
        throw err;
      }

      return await res.json().catch(() => ({ received_bytes: offset + blob.size }));
    } catch (err) {
      if (err.name === "AbortError" || err.noRetry) throw err;
      lastErr = err;
      if (attempt < RETRY_BACKOFF_MS.length) {
        await sleep(RETRY_BACKOFF_MS[attempt], signal);
      }
    }
  }
  throw lastErr || new Error("Chunk upload failed after retries.");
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

async function uploadSingleFile(item, ctx) {
  const { signal, isMultiFile, onBytes } = ctx;
  if (uploadCancelled || signal.aborted) throw abortError();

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
  let offset = Number(initRes.offset || 0);

  while (offset < item.file.size) {
    if (uploadCancelled || signal.aborted) throw abortError();
    const end = Math.min(offset + chunkSize, item.file.size);
    const chunkRes = await sendChunkWithRetry(
      uploadId,
      offset,
      item.file.slice(offset, end),
      signal
    );
    const nextOffset = Number(chunkRes?.received_bytes);
    offset = Number.isFinite(nextOffset) && nextOffset > offset ? nextOffset : end;
    onBytes(Math.min(offset, item.file.size));
  }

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
    try {
      await api(`/api/uploads/${encodePath(uploadIdToCancel)}`, {
        method: "DELETE",
        skipAuthRedirect: true,
      });
    } catch {
      // Best-effort cleanup on server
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
    setError("uploadModalError", isTv ? "Please enter a show title." : "Please enter a movie title.");
    byId("uploadTitleInput")?.focus();
    return;
  }
  if (isExisting && !initialTargetShowId) {
    setError("uploadModalError", "Please choose an existing TV show.");
    return;
  }

  const totalBytes = selectedItems.reduce((acc, it) => acc + it.file.size, 0);
  const isMultiFile = selectedItems.length > 1;
  let completedBytes = 0;

  uploadCancelled = false;
  activeAbortController = new AbortController();
  const { signal } = activeAbortController;
  setUploadingUIState(true);

  const computeSpeed = createSpeedTracker();
  const reportProgress = (fileIndex, fileName, uploadedBytes) =>
    updateProgressDisplay({
      fileIndex,
      fileCount: selectedItems.length,
      fileName,
      uploadedBytes,
      totalBytes,
      speedBps: computeSpeed(uploadedBytes),
    });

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
      await uploadSingleFile(item, ctx);
      completedBytes += item.file.size;
      reportProgress(idx, item.relativePath, completedBytes);
    }

    if (isMultiFile || !ctx.finalShow) {
      byId("uploadCurrentFileLabel").textContent = "Finalizing & scanning library…";
      const finRes = await api("/api/uploads/finalize", {
        method: "POST",
        body: JSON.stringify(buildTargetPayload(ctx)),
        signal,
      });
      if (finRes.show) ctx.finalShow = finRes.show;
    }

    const uploadedCount = selectedItems.length;
    setUploadingUIState(false);
    resetUploadState();
    uploadModalHandle?.close({ force: true });

    const label = ctx.finalShow?.name || title || "media";
    showToast(
      isExisting
        ? `Added ${pluralize(uploadedCount, "file")} to "${label}"`
        : `Uploaded "${label}" (${pluralize(uploadedCount, "file")})`,
      "success"
    );

    await uploadCallbacks.onLibraryChanged();
    checkAuthStatus()
      .then(() => applyServerModeUI())
      .catch(() => {});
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

  byId("uploadSourceTabs")?.classList.toggle("hidden", !isAdmin());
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
