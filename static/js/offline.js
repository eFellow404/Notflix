import {
  api,
  byId,
  el,
  encodePath,
  formatBytes,
  onById,
  showToast,
  storageGet,
  storageSet,
} from "./utils.js";
import { state } from "./state.js";
import { registerModal } from "./library-modals.js";

const OFFLINE_DB_NAME = "notflix-offline-v1";
const OFFLINE_DB_VERSION = 1;
const MEDIA_CACHE_NAME = "notflix-offline-media-v1";
const PROFILE_STORAGE_KEY = "notflix_offline_profile";

let dbPromise = null;
let offlineModalHandle = null;
let offlineCallbacks = {
  onOfflineChanged: () => {},
  onPlayOfflineEpisode: async () => {},
};

const savedRecords = new Map();
const downloadQueue = [];
let activeDownload = null;

/* ==================== OWNER SCOPE & PROFILE ==================== */

export function saveOfflineProfile(authEnabled, user) {
  const payload = {
    authEnabled: Boolean(authEnabled),
    user: user ? { id: user.id, username: user.username, role: user.role } : null,
  };
  storageSet(PROFILE_STORAGE_KEY, JSON.stringify(payload));
}

export function clearOfflineProfile() {
  try {
    localStorage.removeItem(PROFILE_STORAGE_KEY);
  } catch {
    // Ignore storage errors
  }
}

export function getOfflineOwnerScope() {
  if (state.authEnabled) {
    if (state.currentUser?.id) return `user:${state.currentUser.id}`;
  } else if (state.currentUser === null && !state.offlineMode) {
    return "local";
  }
  try {
    const raw = storageGet(PROFILE_STORAGE_KEY);
    if (raw) {
      const parsed = JSON.parse(raw);
      if (parsed?.authEnabled && parsed?.user?.id) {
        return `user:${parsed.user.id}`;
      }
      if (parsed && parsed.authEnabled === false) {
        return "local";
      }
    }
  } catch {
    // Ignore malformed stored profile
  }
  return state.authEnabled ? "user:anon" : "local";
}

export function getStoredOfflineProfile() {
  try {
    const raw = storageGet(PROFILE_STORAGE_KEY);
    return raw ? JSON.parse(raw) : null;
  } catch {
    return null;
  }
}

/* ==================== INDEXEDDB HELPERS ==================== */

function openOfflineDb() {
  if (dbPromise) return dbPromise;
  if (typeof indexedDB === "undefined") {
    return Promise.resolve(null);
  }
  dbPromise = new Promise((resolve) => {
    try {
      const req = indexedDB.open(OFFLINE_DB_NAME, OFFLINE_DB_VERSION);
      req.onupgradeneeded = () => {
        const db = req.result;
        if (!db.objectStoreNames.contains("episodes")) {
          const epStore = db.createObjectStore("episodes", { keyPath: "id" });
          epStore.createIndex("ownerScope", "ownerScope", { unique: false });
        }
        if (!db.objectStoreNames.contains("media")) {
          db.createObjectStore("media", { keyPath: "id" });
        }
        if (!db.objectStoreNames.contains("pendingProgress")) {
          const progStore = db.createObjectStore("pendingProgress", { keyPath: "episodeId" });
          progStore.createIndex("ownerScope", "ownerScope", { unique: false });
        }
      };
      req.onsuccess = () => resolve(req.result);
      req.onerror = () => resolve(null);
    } catch {
      resolve(null);
    }
  });
  return dbPromise;
}

async function idbRun(storeName, mode, op) {
  const db = await openOfflineDb();
  if (!db) return null;
  return new Promise((resolve, reject) => {
    try {
      const tx = db.transaction(storeName, mode);
      const store = tx.objectStore(storeName);
      const req = op(store);
      let resultVal;
      if (req && typeof req === "object" && "onsuccess" in req) {
        req.onsuccess = () => {
          resultVal = req.result;
        };
      }
      tx.oncomplete = () => resolve(resultVal);
      tx.onerror = () => reject(tx.error || new Error("IndexedDB error"));
      tx.onabort = () => reject(tx.error || new Error("IndexedDB aborted"));
    } catch (err) {
      reject(err);
    }
  });
}

const idbGetAll = (storeName) =>
  idbRun(storeName, "readonly", (s) => s.getAll()).then((rows) => (Array.isArray(rows) ? rows : []));

const idbGet = (storeName, key) => idbRun(storeName, "readonly", (s) => s.get(key));
const idbPut = (storeName, val) => idbRun(storeName, "readwrite", (s) => s.put(val));
const idbDelete = (storeName, key) => idbRun(storeName, "readwrite", (s) => s.delete(key));

function cacheKeyForEpisode(episodeId) {
  return `/offline-media/${encodePath(episodeId)}`;
}

async function deleteStoredMedia(record) {
  if (!record) return;
  if (typeof caches !== "undefined") {
    try {
      const cache = await caches.open(MEDIA_CACHE_NAME);
      await cache.delete(cacheKeyForEpisode(record.id));
    } catch {
      // Ignore cache cleanup errors
    }
  }
  await idbDelete("media", record.id).catch(() => {});
}

export async function refreshOfflineCache() {
  const scope = getOfflineOwnerScope();
  savedRecords.clear();
  const rows = await idbGetAll("episodes").catch(() => []);
  for (const row of rows) {
    if (row && row.ownerScope === scope) {
      savedRecords.set(row.id, row);
    }
  }
  updateOfflineBadgeUI();
  renderOfflineModal();
  offlineCallbacks.onOfflineChanged();
}

export async function clearOfflineForScope(scope) {
  const rows = await idbGetAll("episodes").catch(() => []);
  for (const row of rows) {
    if (row && row.ownerScope === scope) {
      await deleteStoredMedia(row);
      await idbDelete("episodes", row.id).catch(() => {});
    }
  }
  const pending = await idbGetAll("pendingProgress").catch(() => []);
  for (const p of pending) {
    if (p && p.ownerScope === scope) {
      await idbDelete("pendingProgress", p.episodeId).catch(() => {});
    }
  }
  await refreshOfflineCache();
}

export function clearOfflineForCurrentScope() {
  return clearOfflineForScope(getOfflineOwnerScope());
}

/* ==================== STATUS QUERIES ==================== */

export function isEpisodeOffline(episodeId) {
  return Boolean(episodeId && savedRecords.has(episodeId));
}

export function getOfflineCount() {
  return savedRecords.size;
}

export function getOfflineShowIds() {
  const ids = new Set();
  for (const rec of savedRecords.values()) {
    if (rec.showId) ids.add(rec.showId);
  }
  return ids;
}

export function getDownloadStatus(episodeId) {
  if (!episodeId) return null;
  if (activeDownload && activeDownload.episode.id === episodeId) {
    return {
      state: "downloading",
      receivedBytes: activeDownload.receivedBytes,
      totalBytes: activeDownload.totalBytes,
      percent:
        activeDownload.totalBytes > 0
          ? Math.min(99, Math.round((activeDownload.receivedBytes / activeDownload.totalBytes) * 100))
          : null,
    };
  }
  const queued = downloadQueue.find((item) => item.episode.id === episodeId);
  if (queued) {
    return { state: "queued", percent: 0 };
  }
  if (savedRecords.has(episodeId)) {
    return { state: "saved", percent: 100 };
  }
  return null;
}

/* ==================== DIRECT FILE DOWNLOAD ==================== */

function clickDownloadLink(href, filename = "") {
  const link = el("a", { href, download: filename || true });
  document.body.appendChild(link);
  link.click();
  link.remove();
}

export async function triggerFileDownload(episode, { remux = false } = {}) {
  if (!episode?.id) return;
  const saved = savedRecords.get(episode.id);
  if (state.offlineMode && saved) {
    const blob = await loadOfflineMediaBlob(saved);
    if (!blob) {
      showToast("Saved offline copy could not be read from device storage.");
      return;
    }
    const url = URL.createObjectURL(blob);
    clickDownloadLink(url, saved.filename || episode.filename || "video.mp4");
    setTimeout(() => URL.revokeObjectURL(url), 5000);
    return;
  }

  const suffix = remux ? "?remux=1" : "";
  const url = `/api/episodes/${encodePath(episode.id)}/download${suffix}`;
  clickDownloadLink(url, episode.filename || "");
  showToast(`Downloading ${episode.filename || episode.title || "video"}…`);
}

/* ==================== STREAMING OFFLINE DOWNLOAD QUEUE ==================== */

function blobToDataUrl(blob) {
  return new Promise((resolve) => {
    const reader = new FileReader();
    reader.onload = () => resolve(typeof reader.result === "string" ? reader.result : null);
    reader.onerror = () => resolve(null);
    reader.readAsDataURL(blob);
  });
}

async function fetchShowPosterDataUrl(show) {
  if (!show?.id || !show.has_poster) return null;
  for (const rec of savedRecords.values()) {
    if (rec.showId === show.id && rec.posterDataUrl) return rec.posterDataUrl;
  }
  try {
    const res = await fetch(`/api/shows/${encodePath(show.id)}/poster`, {
      credentials: "same-origin",
    });
    if (!res.ok) return null;
    const blob = await res.blob();
    if (blob.size > 2 * 1024 * 1024) return null;
    return await blobToDataUrl(blob);
  } catch {
    return null;
  }
}

async function fetchEpisodeSubtitlesAndCodec(episodeId) {
  try {
    const data = await api(`/api/episodes/${encodePath(episodeId)}/tracks`);
    const tracks = Array.isArray(data.subtitles) ? data.subtitles : [];
    const subtitles = [];
    for (const t of tracks) {
      try {
        const res = await fetch(
          `/api/episodes/${encodePath(episodeId)}/subtitles/${encodePath(t.index)}`,
          { credentials: "same-origin" }
        );
        if (res.ok) {
          subtitles.push({
            index: t.index,
            label: t.label || t.lang || `Track ${t.index + 1}`,
            lang: t.lang || "und",
            vttText: await res.text(),
          });
        }
      } catch {
        // Ignore single subtitle fetch failure
      }
    }
    return {
      subtitles,
      needsRemuxHint: Boolean(data.needs_remux_hint),
    };
  } catch {
    return { subtitles: [], needsRemuxHint: false };
  }
}

async function storeStreamToCacheStorage(episodeId, response, contentType, item) {
  const cache = await caches.open(MEDIA_CACHE_NAME);
  const key = cacheKeyForEpisode(episodeId);
  const body = response.body;
  if (!body || typeof body.getReader !== "function") {
    const blob = await response.blob();
    item.receivedBytes = blob.size;
    await cache.put(
      key,
      new Response(blob, {
        status: 200,
        headers: {
          "Content-Type": contentType,
          "Content-Length": String(blob.size),
        },
      })
    );
    return { storageKind: "cache", sizeBytes: blob.size };
  }

  const reader = body.getReader();
  let bytesReceived = 0;
  let lastReportAt = 0;
  const stream = new ReadableStream({
    async pull(controller) {
      const { done, value } = await reader.read();
      if (done) {
        controller.close();
        return;
      }
      bytesReceived += value.byteLength;
      item.receivedBytes = bytesReceived;
      const now = Date.now();
      if (now - lastReportAt >= 200) {
        lastReportAt = now;
        notifyProgressTick();
      }
      controller.enqueue(value);
    },
    cancel(reason) {
      reader.cancel(reason).catch(() => {});
    },
  });

  const headers = new Headers({ "Content-Type": contentType });
  if (item.totalBytes > 0) {
    headers.set("Content-Length", String(item.totalBytes));
  }
  try {
    await cache.put(key, new Response(stream, { status: 200, headers }));
  } catch (err) {
    await cache.delete(key).catch(() => {});
    throw err;
  }
  return { storageKind: "cache", sizeBytes: bytesReceived };
}

async function storeStreamToIndexedDb(episodeId, response, contentType, item) {
  const body = response.body;
  let blob;
  if (!body || typeof body.getReader !== "function") {
    blob = await response.blob();
    item.receivedBytes = blob.size;
  } else {
    const reader = body.getReader();
    const chunks = [];
    let bytesReceived = 0;
    let lastReportAt = 0;
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      chunks.push(value);
      bytesReceived += value.byteLength;
      item.receivedBytes = bytesReceived;
      const now = Date.now();
      if (now - lastReportAt >= 200) {
        lastReportAt = now;
        notifyProgressTick();
      }
    }
    blob = new Blob(chunks, { type: contentType });
  }
  await idbPut("media", { id: episodeId, blob });
  return { storageKind: "idb", sizeBytes: blob.size };
}

function notifyProgressTick() {
  updateOfflineBadgeUI();
  renderOfflineActiveQueue();
  offlineCallbacks.onOfflineChanged({ progressOnly: true });
}

async function processDownloadItem(item) {
  const { episode: ep, show, ownerScope, controller } = item;

  if (typeof navigator !== "undefined" && navigator.storage?.persist) {
    navigator.storage.persist().catch(() => {});
  }

  const [{ subtitles, needsRemuxHint }, posterDataUrl] = await Promise.all([
    fetchEpisodeSubtitlesAndCodec(ep.id),
    fetchShowPosterDataUrl(show),
  ]);

  if (controller.signal.aborted) {
    throw new DOMException("Aborted", "AbortError");
  }

  const useRemux =
    item.remux === true || (item.remux === null && needsRemuxHint && state.ffmpegAvailable);
  const url = `/api/episodes/${encodePath(ep.id)}/download${useRemux ? "?remux=1" : ""}`;
  const response = await fetch(url, {
    credentials: "same-origin",
    signal: controller.signal,
  });

  if (!response.ok) {
    throw new Error(`Download failed (${response.status})`);
  }

  const lenHdr = Number(response.headers.get("Content-Length") || 0);
  item.totalBytes = lenHdr > 0 ? lenHdr : ep.file_size || 0;
  const contentType = response.headers.get("Content-Type") || "video/mp4";
  notifyProgressTick();

  const stored =
    typeof caches !== "undefined"
      ? await storeStreamToCacheStorage(ep.id, response, contentType, item)
      : await storeStreamToIndexedDb(ep.id, response, contentType, item);

  const record = {
    id: ep.id,
    ownerScope,
    showId: show?.id || ep.show_id,
    showName: show?.name || "Offline Show",
    mediaType: show?.media_type || "tv",
    displayCode: ep.display_code || "EP",
    title: ep.title || ep.filename || "Episode",
    season: ep.season ?? null,
    episodeNumber: ep.episode_number ?? null,
    disc: ep.disc ?? null,
    isExtra: Boolean(ep.is_extra),
    filename: ep.filename || `${ep.id}.mp4`,
    mimeType: contentType,
    sizeBytes: stored.sizeBytes,
    durationSec: ep.duration_sec || 0,
    introStartSec: ep.intro_start_sec ?? null,
    introEndSec: ep.intro_end_sec ?? null,
    outroStartSec: ep.outro_start_sec ?? null,
    positionSec: ep.position_sec || 0,
    watched: Boolean(ep.watched),
    progressPercent: ep.progress_percent || 0,
    savedAt: new Date().toISOString(),
    updatedAt: ep.position_sec > 0 ? new Date().toISOString() : null,
    storageKind: stored.storageKind,
    subtitles,
    posterDataUrl,
  };

  await idbPut("episodes", record);
  savedRecords.set(record.id, record);
}

async function pumpDownloadQueue() {
  if (activeDownload || downloadQueue.length === 0) return;

  while (downloadQueue.length > 0) {
    const item = downloadQueue.shift();
    activeDownload = item;
    notifyProgressTick();

    try {
      await processDownloadItem(item);
      showToast(`Saved offline: ${item.show?.name || ""} ${item.episode.display_code || ""}`.trim(), "success");
    } catch (err) {
      if (err?.name !== "AbortError") {
        showToast(`Offline save failed: ${err.message || "Network error"}`);
      }
    } finally {
      activeDownload = null;
      updateOfflineBadgeUI();
      renderOfflineModal();
      offlineCallbacks.onOfflineChanged();
    }
  }
}

export function saveEpisodeOffline(episode, show = state.activeShow, { remux = null } = {}) {
  if (!episode?.id) return false;
  if (state.offlineMode) {
    showToast("Offline saves are available when connected to your server.");
    return false;
  }
  if (savedRecords.has(episode.id)) {
    showToast("Already saved for offline viewing.");
    return false;
  }
  if (
    (activeDownload && activeDownload.episode.id === episode.id) ||
    downloadQueue.some((q) => q.episode.id === episode.id)
  ) {
    showToast("Already queued for offline download.");
    return false;
  }

  downloadQueue.push({
    episode: { ...episode },
    show: show ? { ...show } : null,
    ownerScope: getOfflineOwnerScope(),
    remux,
    receivedBytes: 0,
    totalBytes: episode.file_size || 0,
    controller: new AbortController(),
  });
  updateOfflineBadgeUI();
  renderOfflineModal();
  offlineCallbacks.onOfflineChanged();
  void pumpDownloadQueue();
  return true;
}

export function saveSeasonOffline(episodes, show = state.activeShow) {
  if (!Array.isArray(episodes) || episodes.length === 0) return 0;
  let added = 0;
  for (const ep of episodes) {
    if (
      !savedRecords.has(ep.id) &&
      activeDownload?.episode.id !== ep.id &&
      !downloadQueue.some((q) => q.episode.id === ep.id)
    ) {
      downloadQueue.push({
        episode: { ...ep },
        show: show ? { ...show } : null,
        ownerScope: getOfflineOwnerScope(),
        remux: null,
        receivedBytes: 0,
        totalBytes: ep.file_size || 0,
        controller: new AbortController(),
      });
      added += 1;
    }
  }
  if (added === 0) {
    showToast("All episodes in this group are already saved or queued.");
    return 0;
  }
  showToast(`Queued ${added} episode${added === 1 ? "" : "s"} for offline viewing.`, "success");
  updateOfflineBadgeUI();
  renderOfflineModal();
  offlineCallbacks.onOfflineChanged();
  void pumpDownloadQueue();
  return added;
}

export function cancelOfflineDownload(episodeId) {
  if (activeDownload && activeDownload.episode.id === episodeId) {
    activeDownload.controller.abort();
    return true;
  }
  const idx = downloadQueue.findIndex((q) => q.episode.id === episodeId);
  if (idx >= 0) {
    downloadQueue.splice(idx, 1);
    updateOfflineBadgeUI();
    renderOfflineModal();
    offlineCallbacks.onOfflineChanged();
    return true;
  }
  return false;
}

export function cancelAllDownloads() {
  downloadQueue.length = 0;
  if (activeDownload) {
    activeDownload.controller.abort();
  }
  updateOfflineBadgeUI();
  renderOfflineModal();
  offlineCallbacks.onOfflineChanged();
}

export async function removeOfflineEpisode(episodeId) {
  const rec = savedRecords.get(episodeId);
  if (!rec) return;
  await deleteStoredMedia(rec);
  await idbDelete("episodes", episodeId).catch(() => {});
  await idbDelete("pendingProgress", episodeId).catch(() => {});
  savedRecords.delete(episodeId);
  updateOfflineBadgeUI();
  renderOfflineModal();
  offlineCallbacks.onOfflineChanged();
}

export async function clearAllOfflineForCurrentScope() {
  cancelAllDownloads();
  await clearOfflineForCurrentScope();
}

/* ==================== OFFLINE MEDIA PLAYBACK ==================== */

async function loadOfflineMediaBlob(record) {
  if (!record) return null;
  if (typeof caches !== "undefined") {
    try {
      const cache = await caches.open(MEDIA_CACHE_NAME);
      const match = await cache.match(cacheKeyForEpisode(record.id));
      if (match) return await match.blob();
    } catch {
      // Fall through to IDB check
    }
  }
  const idbEntry = await idbGet("media", record.id).catch(() => null);
  return idbEntry?.blob || null;
}

export async function resolveOfflinePlaybackSource(episodeId) {
  const rec = savedRecords.get(episodeId);
  if (!rec) return null;

  if (
    rec.storageKind === "cache" &&
    typeof caches !== "undefined" &&
    navigator.serviceWorker?.controller
  ) {
    try {
      const cache = await caches.open(MEDIA_CACHE_NAME);
      const hit = await cache.match(cacheKeyForEpisode(episodeId));
      if (hit) {
        return {
          url: cacheKeyForEpisode(episodeId),
          isObjectUrl: false,
          subtitles: rec.subtitles || [],
          record: rec,
        };
      }
    } catch {
      // Fall through to Blob object URL
    }
  }

  const blob = await loadOfflineMediaBlob(rec);
  if (!blob) return null;
  return {
    url: URL.createObjectURL(blob),
    isObjectUrl: true,
    subtitles: rec.subtitles || [],
    record: rec,
  };
}

/* ==================== OFFLINE LIBRARY & PROGRESS ==================== */

function toEpisodeApiObject(rec, prevId = null, nextId = null, index = 0) {
  const dur = rec.durationSec || 0;
  const pct = rec.watched
    ? 100
    : dur > 0
    ? Math.round(Math.max(0, Math.min(100, (rec.positionSec / dur) * 100)) * 10) / 10
    : 0;
  return {
    id: rec.id,
    show_id: rec.showId,
    file_path: rec.filename,
    relative_path: rec.filename,
    filename: rec.filename,
    title: rec.title,
    season: rec.season,
    episode_number: rec.episodeNumber,
    disc: rec.disc,
    is_extra: Boolean(rec.isExtra),
    display_code: rec.displayCode || "EP",
    position_sec: rec.positionSec || 0,
    duration_sec: dur,
    watched: Boolean(rec.watched),
    progress_percent: pct,
    file_size: rec.sizeBytes || 0,
    intro_start_sec: rec.introStartSec ?? null,
    intro_end_sec: rec.introEndSec ?? null,
    outro_start_sec: rec.outroStartSec ?? null,
    intro_source: rec.introStartSec !== null ? "offline" : "none",
    outro_source: rec.outroStartSec !== null ? "offline" : "none",
    prev_id: prevId,
    next_id: nextId,
    index,
  };
}

function compareOfflineRecords(a, b) {
  if (Boolean(a.isExtra) !== Boolean(b.isExtra)) return a.isExtra ? 1 : -1;
  const sa = a.season ?? 0;
  const sb = b.season ?? 0;
  if (sa !== sb) return sa - sb;
  const da = a.disc ?? 0;
  const db = b.disc ?? 0;
  if (da !== db) return da - db;
  const ea = a.episodeNumber ?? 0;
  const eb = b.episodeNumber ?? 0;
  if (ea !== eb) return ea - eb;
  return String(a.title || a.filename).localeCompare(String(b.title || b.filename), undefined, {
    numeric: true,
    sensitivity: "base",
  });
}

function groupOfflineRecordsByShow() {
  const byShow = new Map();
  for (const rec of savedRecords.values()) {
    if (!byShow.has(rec.showId)) byShow.set(rec.showId, []);
    byShow.get(rec.showId).push(rec);
  }
  for (const list of byShow.values()) {
    list.sort(compareOfflineRecords);
  }
  return byShow;
}

export async function buildOfflineLibraryShows() {
  const byShow = groupOfflineRecordsByShow();
  const shows = [];
  for (const [showId, recs] of byShow.entries()) {
    const first = recs[0];
    const watchedCount = recs.filter((r) => r.watched).length;
    const latestRec =
      recs
        .filter((r) => !r.watched && r.positionSec > 1)
        .sort((a, b) => String(b.updatedAt || "").localeCompare(String(a.updatedAt || "")))[0] ||
      recs.find((r) => !r.watched) ||
      recs[0];
    const lastWatchedAt = recs
      .map((r) => r.updatedAt)
      .filter(Boolean)
      .sort()
      .pop() || null;
    const posterUrl = recs.find((r) => r.posterDataUrl)?.posterDataUrl || null;
    shows.push({
      id: showId,
      name: first.showName || "Offline Media",
      media_type: first.mediaType || "tv",
      visibility: "shared",
      episode_count: recs.length,
      watched_count: watchedCount,
      has_poster: Boolean(posterUrl),
      offline_poster_url: posterUrl,
      folder_exists: true,
      can_manage: false,
      manual_order: false,
      last_watched_at: lastWatchedAt,
      current_episode: toEpisodeApiObject(latestRec),
    });
  }
  shows.sort((a, b) =>
    String(b.last_watched_at || "").localeCompare(String(a.last_watched_at || "")) ||
    a.name.localeCompare(b.name)
  );
  return shows;
}

export async function buildOfflineShowData(showId) {
  const byShow = groupOfflineRecordsByShow();
  const recs = byShow.get(showId) || [];
  if (recs.length === 0) {
    throw new Error("No offline episodes saved for this title.");
  }
  const first = recs[0];
  const posterUrl = recs.find((r) => r.posterDataUrl)?.posterDataUrl || null;
  const episodes = recs.map((r, i) =>
    toEpisodeApiObject(
      r,
      i > 0 ? recs[i - 1].id : null,
      i + 1 < recs.length ? recs[i + 1].id : null,
      i
    )
  );
  const currentRec =
    recs
      .filter((r) => !r.watched && r.positionSec > 1)
      .sort((a, b) => String(b.updatedAt || "").localeCompare(String(a.updatedAt || "")))[0] ||
    recs.find((r) => !r.watched) ||
    recs[0];

  return {
    show: {
      id: showId,
      name: first.showName || "Offline Media",
      media_type: first.mediaType || "tv",
      visibility: "shared",
      episode_count: episodes.length,
      has_poster: Boolean(posterUrl),
      offline_poster_url: posterUrl,
      folder_exists: true,
      can_manage: false,
      manual_order: false,
    },
    linked_list: {
      head_id: episodes[0]?.id || null,
      tail_id: episodes[episodes.length - 1]?.id || null,
      current_id: currentRec?.id || episodes[0]?.id || null,
      episodes,
    },
  };
}

export async function saveOfflineProgressLocal(episodeId, payload) {
  const rec = savedRecords.get(episodeId);
  const dur =
    payload.duration_sec && payload.duration_sec > 0 ? payload.duration_sec : rec?.durationSec || 0;
  const pos = Number.isFinite(payload.position_sec) ? payload.position_sec : rec?.positionSec || 0;
  const watched =
    payload.watched !== undefined
      ? Boolean(payload.watched)
      : dur > 0 && pos >= dur * 0.9
      ? true
      : Boolean(rec?.watched);
  const now = new Date().toISOString();

  if (rec) {
    rec.positionSec = pos;
    rec.durationSec = dur;
    rec.watched = watched;
    rec.updatedAt = now;
    await idbPut("episodes", rec).catch(() => {});
  }

  await idbPut("pendingProgress", {
    episodeId,
    ownerScope: getOfflineOwnerScope(),
    positionSec: pos,
    durationSec: dur > 0 ? dur : null,
    watched,
    updatedAt: now,
  }).catch(() => {});

  return rec ? toEpisodeApiObject(rec) : null;
}

export async function syncPendingOfflineProgress() {
  if (state.offlineMode) return 0;
  const scope = getOfflineOwnerScope();
  const rows = await idbGetAll("pendingProgress").catch(() => []);
  const ours = rows.filter((r) => r && r.ownerScope === scope);
  if (ours.length === 0) return 0;

  let synced = 0;
  for (const item of ours) {
    try {
      await api(`/api/episodes/${encodePath(item.episodeId)}/progress`, {
        method: "PATCH",
        body: JSON.stringify({
          position_sec: item.positionSec,
          duration_sec: item.durationSec,
          watched: item.watched,
        }),
      });
      await idbDelete("pendingProgress", item.episodeId).catch(() => {});
      synced += 1;
    } catch (err) {
      if (err?.status === 404) {
        await idbDelete("pendingProgress", item.episodeId).catch(() => {});
      } else if (!err?.status) {
        break;
      }
    }
  }
  return synced;
}

/* ==================== UI: BADGE & DOWNLOADS MODAL ==================== */

export function updateOfflineBadgeUI() {
  const badge = byId("offlineCountBadge");
  const btn = byId("offlineBtn");
  if (!badge || !btn) return;
  const count = savedRecords.size;
  const inQueue = (activeDownload ? 1 : 0) + downloadQueue.length;
  if (inQueue > 0) {
    badge.textContent = `${inQueue}↓`;
    badge.classList.remove("hidden");
    badge.classList.add("is-active");
  } else if (count > 0) {
    badge.textContent = String(count);
    badge.classList.remove("hidden", "is-active");
  } else {
    badge.classList.add("hidden");
    badge.classList.remove("is-active");
  }
}

function renderOfflineActiveQueue() {
  const box = byId("offlineQueueSection");
  const list = byId("offlineQueueList");
  if (!box || !list) return;

  const items = [];
  if (activeDownload) items.push({ item: activeDownload, active: true });
  for (const q of downloadQueue) items.push({ item: q, active: false });

  if (items.length === 0) {
    box.classList.add("hidden");
    list.replaceChildren();
    return;
  }

  box.classList.remove("hidden");
  const frag = document.createDocumentFragment();
  for (const { item, active } of items) {
    const { episode: ep, show, receivedBytes, totalBytes } = item;
    const pct =
      active && totalBytes > 0 ? Math.min(99, Math.round((receivedBytes / totalBytes) * 100)) : 0;
    const statusLabel = active
      ? totalBytes > 0
        ? `${formatBytes(receivedBytes)} / ${formatBytes(totalBytes)} (${pct}%)`
        : `${formatBytes(receivedBytes)} saved…`
      : "Queued";

    frag.appendChild(
      el(
        "div",
        { className: "offline-item-row" },
        el(
          "div",
          { className: "offline-item-info" },
          el(
            "div",
            { className: "offline-item-title" },
            `${show?.name ? `${show.name} · ` : ""}${ep.display_code || ""} ${ep.title || ""}`.trim()
          ),
          el("div", { className: "offline-item-meta" }, statusLabel),
          active
            ? el(
                "div",
                { className: "progress-track" },
                el("div", { className: "progress-fill", style: { width: `${pct || 12}%` } })
              )
            : null
        ),
        el(
          "button",
          {
            className: "btn btn-ghost btn-xs",
            type: "button",
            dataset: { cancelOfflineId: ep.id },
          },
          "Cancel"
        )
      )
    );
  }
  list.replaceChildren(frag);
}

async function renderStorageUsage() {
  const textEl = byId("offlineStorageText");
  const fillEl = byId("offlineStorageFill");
  const barEl = byId("offlineStorageBarWrap");
  if (!textEl) return;

  let localBytes = 0;
  for (const rec of savedRecords.values()) {
    localBytes += Number(rec.sizeBytes || 0);
  }

  if (navigator.storage?.estimate) {
    try {
      const est = await navigator.storage.estimate();
      const quota = Number(est.quota || 0);
      const usage = Number(est.usage || 0);
      if (quota > 0) {
        const pct = Math.max(0, Math.min(100, Math.round((usage / quota) * 100)));
        textEl.textContent = `${formatBytes(localBytes)} saved here · ${formatBytes(Math.max(0, quota - usage))} browser space free`;
        if (fillEl && barEl) {
          barEl.classList.remove("hidden");
          fillEl.style.width = `${pct}%`;
        }
        return;
      }
    } catch {
      // Fall through to simple display
    }
  }
  textEl.textContent = `${formatBytes(localBytes)} saved for offline viewing`;
  barEl?.classList.add("hidden");
}

export function renderOfflineModal() {
  if (!offlineModalHandle?.isOpen()) return;
  const connBadge = byId("offlineConnBadge");
  if (connBadge) {
    connBadge.textContent = state.offlineMode ? "Offline Mode" : "Online";
    connBadge.classList.toggle("pill-accent", state.offlineMode);
  }

  renderOfflineActiveQueue();
  void renderStorageUsage();

  const listEl = byId("offlineSavedList");
  const emptyEl = byId("offlineEmptyState");
  const clearBtn = byId("clearAllOfflineBtn");
  if (!listEl || !emptyEl) return;

  if (clearBtn) {
    clearBtn.disabled = savedRecords.size === 0 && !activeDownload && downloadQueue.length === 0;
  }

  if (savedRecords.size === 0) {
    emptyEl.classList.remove("hidden");
    listEl.replaceChildren();
    return;
  }

  emptyEl.classList.add("hidden");
  const byShow = groupOfflineRecordsByShow();
  const frag = document.createDocumentFragment();

  for (const [showId, recs] of byShow.entries()) {
    const showName = recs[0].showName || "Offline Media";
    const totalBytes = recs.reduce((acc, r) => acc + (r.sizeBytes || 0), 0);
    const groupBox = el(
      "div",
      { className: "offline-show-group" },
      el(
        "div",
        { className: "offline-show-header" },
        el("strong", null, showName),
        el("span", { className: "muted small" }, formatBytes(totalBytes))
      )
    );

    for (const rec of recs) {
      const label =
        rec.mediaType === "movie"
          ? rec.showName || rec.title
          : `${rec.displayCode || "EP"} · ${rec.title}`;
      groupBox.appendChild(
        el(
          "div",
          { className: "offline-item-row" },
          el(
            "div",
            { className: "offline-item-info" },
            el("div", { className: "offline-item-title" }, label),
            el(
              "div",
              { className: "offline-item-meta" },
              formatBytes(rec.sizeBytes || 0)
            )
          ),
          el(
            "div",
            { className: "offline-item-actions" },
            el(
              "button",
              {
                className: "btn btn-secondary btn-xs",
                type: "button",
                dataset: { playOfflineShow: showId, playOfflineEp: rec.id },
              },
              "▶ Play"
            ),
            el(
              "button",
              {
                className: "btn btn-ghost btn-xs",
                type: "button",
                title: "Save video file to device",
                dataset: { exportOfflineEp: rec.id },
              },
              "⤓"
            ),
            el(
              "button",
              {
                className: "btn btn-danger btn-xs",
                type: "button",
                title: "Delete offline copy",
                dataset: { removeOfflineEp: rec.id },
              },
              "✕"
            )
          )
        )
      );
    }
    frag.appendChild(groupBox);
  }
  listEl.replaceChildren(frag);
}

export function openOfflineModal() {
  offlineModalHandle?.open();
  renderOfflineModal();
}

export async function initOffline(hooks = {}) {
  offlineCallbacks = { ...offlineCallbacks, ...hooks };
  offlineModalHandle = registerModal({
    backdropId: "offlineModalBackdrop",
    closeIds: ["closeOfflineModalBtn", "closeOfflineFooterBtn"],
  });

  onById("offlineBtn", "click", openOfflineModal);

  onById("offlineQueueList", "click", (ev) => {
    const cancelBtn = ev.target.closest("[data-cancel-offline-id]");
    if (cancelBtn) {
      cancelOfflineDownload(cancelBtn.dataset.cancelOfflineId);
    }
  });

  onById("offlineSavedList", "click", async (ev) => {
    const playBtn = ev.target.closest("[data-play-offline-ep]");
    if (playBtn) {
      const showId = playBtn.dataset.playOfflineShow;
      const epId = playBtn.dataset.playOfflineEp;
      offlineModalHandle?.close();
      await offlineCallbacks.onPlayOfflineEpisode(showId, epId);
      return;
    }

    const exportBtn = ev.target.closest("[data-export-offline-ep]");
    if (exportBtn) {
      const rec = savedRecords.get(exportBtn.dataset.exportOfflineEp);
      if (rec) {
        await triggerFileDownload({ id: rec.id, filename: rec.filename, title: rec.title });
      }
      return;
    }

    const removeBtn = ev.target.closest("[data-remove-offline-ep]");
    if (removeBtn) {
      await removeOfflineEpisode(removeBtn.dataset.removeOfflineEp);
      showToast("Removed offline copy.");
    }
  });

  onById("clearAllOfflineBtn", "click", async () => {
    await clearAllOfflineForCurrentScope();
    showToast("Cleared all offline downloads.");
  });

  await refreshOfflineCache();
}
