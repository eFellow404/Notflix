// IndexedDB + Cache Storage persistence and owner-scope helpers for offline media.

import { MEDIA_CACHE_NAME, encodePath, storageGet, storageSet } from "./utils.js";
import { state } from "./state.js";
import { createOfflineProfile } from "./types.js";
import {
  getVaultItemKey,
  isVaultUnlocked,
  setVaultItemKey,
  unwrapItemKey,
} from "./crypto.js";

const OFFLINE_DB_NAME = "notflix-offline-v1";
const OFFLINE_DB_VERSION = 1;
const PROFILE_STORAGE_KEY = "notflix_offline_profile";

let dbPromise = null;
let storeHooks = {
  onRefreshed: () => {},
};

export const savedRecords = new Map();

export function setOfflineStoreHooks(hooks = {}) {
  storeHooks = { ...storeHooks, ...hooks };
}

export function cacheKeyForMedia(id) {
  return `/offline-media/${encodePath(id)}`;
}

/* ==================== OWNER SCOPE & PROFILE ==================== */

export function saveOfflineProfile(
  authEnabled,
  user,
  e2eeEnabled = state.e2eeEnabled,
  cryptoBundle = state.cryptoBundle,
) {
  const payload = createOfflineProfile({
    authEnabled,
    e2eeEnabled,
    user,
    cryptoBundle,
  });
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

export const idbGetAll = (storeName) =>
  idbRun(storeName, "readonly", (s) => s.getAll()).then((rows) =>
    Array.isArray(rows) ? rows : [],
  );
export const idbGet = (storeName, key) => idbRun(storeName, "readonly", (s) => s.get(key));
export const idbPut = (storeName, val) => idbRun(storeName, "readwrite", (s) => s.put(val));
export const idbDelete = (storeName, key) => idbRun(storeName, "readwrite", (s) => s.delete(key));

/* ==================== CACHE STORAGE & MEDIA HELPERS ==================== */

const inFlightUnwraps = new Map();

export async function getOrUnwrapKeyForOfflineRecord(rec) {
  const itemId = rec.vaultItemId || rec.showId;
  const key = String(itemId);
  const existing = getVaultItemKey(itemId);
  if (existing) return existing;
  if (!isVaultUnlocked() || !rec.kemCiphertextB64 || !rec.wrappedItemKeyB64) {
    return null;
  }
  if (inFlightUnwraps.has(key)) {
    return inFlightUnwraps.get(key);
  }
  const promise = (async () => {
    const keyEntry = await unwrapItemKey(rec.kemCiphertextB64, rec.wrappedItemKeyB64);
    const alreadySet = getVaultItemKey(itemId);
    if (alreadySet) return alreadySet;
    setVaultItemKey(itemId, keyEntry);
    return keyEntry;
  })().finally(() => {
    inFlightUnwraps.delete(key);
  });
  inFlightUnwraps.set(key, promise);
  return promise;
}

export async function fetchCipherResponseForBlob(blobId) {
  if (typeof caches !== "undefined") {
    try {
      const cache = await caches.open(MEDIA_CACHE_NAME);
      const cached = await cache.match(cacheKeyForMedia(blobId));
      if (cached) return cached;
    } catch {
      // Fall through to IDB / network
    }
  }
  const idbEntry = await idbGet("media", blobId).catch(() => null);
  if (idbEntry?.blob) {
    return new Response(idbEntry.blob, {
      status: 200,
      headers: { "Content-Type": "application/octet-stream" },
    });
  }
  return fetch(`/api/vault/blobs/${encodePath(blobId)}/stream`, {
    credentials: "same-origin",
  });
}

export async function readOfflineCipherBlob(blobId) {
  if (typeof caches !== "undefined") {
    try {
      const cache = await caches.open(MEDIA_CACHE_NAME);
      const cached = await cache.match(cacheKeyForMedia(blobId));
      if (cached) return await cached.blob();
    } catch {
      // Fall through to IDB
    }
  }
  const idbEntry = await idbGet("media", blobId).catch(() => null);
  return idbEntry?.blob || null;
}

export async function loadOfflineMediaBlob(record) {
  if (!record) return null;
  if (typeof caches !== "undefined") {
    try {
      const cache = await caches.open(MEDIA_CACHE_NAME);
      const match = await cache.match(cacheKeyForMedia(record.id));
      if (match) return await match.blob();
    } catch {
      // Fall through to IDB check
    }
  }
  const idbEntry = await idbGet("media", record.id).catch(() => null);
  return idbEntry?.blob || null;
}

export async function storeStreamToCacheStorage(
  cacheKey,
  response,
  contentType,
  item,
  trackProgress = true,
  onProgressTick = () => {},
) {
  const cache = await caches.open(MEDIA_CACHE_NAME);
  const body = response.body;
  if (!body || typeof body.getReader !== "function") {
    const blob = await response.blob();
    if (trackProgress && item) item.receivedBytes = blob.size;
    await cache.put(
      cacheKey,
      new Response(blob, {
        status: 200,
        headers: {
          "Content-Type": contentType,
          "Content-Length": String(blob.size),
        },
      }),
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
      if (trackProgress && item) {
        item.receivedBytes = bytesReceived;
        const now = Date.now();
        if (now - lastReportAt >= 200) {
          lastReportAt = now;
          onProgressTick();
        }
      }
      controller.enqueue(value);
    },
    cancel(reason) {
      reader.cancel(reason).catch(() => {});
    },
  });

  const headers = new Headers({ "Content-Type": contentType });
  try {
    await cache.put(cacheKey, new Response(stream, { status: 200, headers }));
  } catch (err) {
    await cache.delete(cacheKey).catch(() => {});
    throw err;
  }
  return { storageKind: "cache", sizeBytes: bytesReceived };
}

export async function storeStreamToIndexedDb(
  mediaId,
  response,
  contentType,
  item,
  trackProgress = true,
  onProgressTick = () => {},
) {
  const body = response.body;
  let blob;
  if (!body || typeof body.getReader !== "function") {
    blob = await response.blob();
    if (trackProgress && item) item.receivedBytes = blob.size;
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
      if (trackProgress && item) {
        item.receivedBytes = bytesReceived;
        const now = Date.now();
        if (now - lastReportAt >= 200) {
          lastReportAt = now;
          onProgressTick();
        }
      }
    }
    blob = new Blob(chunks, { type: contentType });
  }
  await idbPut("media", { id: mediaId, blob });
  return { storageKind: "idb", sizeBytes: blob.size };
}

export async function deleteStoredMedia(record, { excludeIds = null } = {}) {
  if (!record) return;
  const toDeleteIds = [];
  if (record.isE2ee && record.blobId) {
    toDeleteIds.push(record.blobId);
    const otherRecords = Array.from(savedRecords.values()).filter(
      (r) => r.id !== record.id && !excludeIds?.has(r.id),
    );
    const referencedBlobs = new Set();
    for (const r of otherRecords) {
      if (r.blobId) referencedBlobs.add(r.blobId);
      if (r.posterBlobId) referencedBlobs.add(r.posterBlobId);
      for (const bid of r.auxBlobIds || []) referencedBlobs.add(bid);
    }
    const toClean = [...(record.auxBlobIds || [])];
    if (record.posterBlobId) toClean.push(record.posterBlobId);
    for (const bid of toClean) {
      if (bid && !referencedBlobs.has(bid)) {
        toDeleteIds.push(bid);
      }
    }
  } else {
    toDeleteIds.push(record.id);
  }

  const uniqueIds = [...new Set(toDeleteIds)];
  if (typeof caches !== "undefined") {
    try {
      const cache = await caches.open(MEDIA_CACHE_NAME);
      for (const bid of uniqueIds) {
        await cache.delete(cacheKeyForMedia(bid));
      }
    } catch {
      // Ignore cache cleanup errors
    }
  }
  for (const bid of uniqueIds) {
    await idbDelete("media", bid).catch(() => {});
  }
}

/* ==================== RECORD QUERIES & SCOPE CLEANUP ==================== */

export async function refreshOfflineCache() {
  const scope = getOfflineOwnerScope();
  savedRecords.clear();
  const rows = await idbGetAll("episodes").catch(() => []);
  for (const row of rows) {
    if (row && row.ownerScope === scope) {
      savedRecords.set(row.id, row);
    }
  }
  storeHooks.onRefreshed();
}

export async function clearOfflineForScope(scope) {
  const rows = await idbGetAll("episodes").catch(() => []);
  const matchingRows = rows.filter((row) => row && row.ownerScope === scope);
  const excludeIds = new Set(matchingRows.map((row) => row.id));
  for (const row of matchingRows) {
    await deleteStoredMedia(row, { excludeIds });
    await idbDelete("episodes", row.id).catch(() => {});
    savedRecords.delete(row.id);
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

export function compareOfflineRecords(a, b) {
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

export function groupOfflineRecordsByShow() {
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
