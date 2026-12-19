// Zero-knowledge E2EE vault API & client-side state/metadata facade.
// All decryption, key unwrapping, and object URL caching happen strictly in RAM.

import { MEDIA_CACHE_NAME, api, byId, encodePath, showToast } from "./utils.js";
import { state } from "./state.js";
import {
  b64UrlToBytes,
  blobIdBytesToUuid,
  bytesToB64Url,
  decodeNfv1Header,
  decryptJsonWithKey,
  decryptNfv1Blob,
  deriveBlobKey,
  encryptJsonWithKey,
  getUserStateKey,
  getVaultItemKey,
  isVaultUnlocked,
  registerBlobKeyWithSW,
  resolveNfv1SaltUuid,
  setVaultItemKey,
  unwrapItemKey,
  wrapItemKeyForUsers,
} from "./crypto.js";
import {
  AAD_META,
  AAD_STATE,
  buildBlobsMap,
  buildEpisodesForEntry,
  buildVaultShowSummary,
  defaultUserState,
  getVaultUserState,
  normalizeUserState,
  resolveCurrentEpisodeForList,
  sortShowSummaries,
} from "./vault-models.js";
import { applyVaultWatchHistoryImport, exportVaultWatchHistoryJson } from "./vault-history.js";

export {
  AAD_META,
  AAD_STATE,
  buildVaultShowSummary,
  getVaultBlobMeta,
  getVaultItemEntry,
  getVaultUserState,
} from "./vault-models.js";
export { exportVaultWatchHistoryJson };
export { blobIdBytesToUuid, resolveNfv1SaltUuid };

const posterLoadPromises = new Map();
const thumbLoadPromises = new Map();
let syncInFlight = false;

async function decodeVaultItem(item) {
  const existing = state.vaultItemsById.get(item.id);
  let keyEntry = getVaultItemKey(item.id);
  if (!keyEntry || existing?.keyEpoch !== item.key_epoch) {
    keyEntry = await unwrapItemKey(item.kem_ciphertext, item.wrapped_item_key);
    setVaultItemKey(item.id, keyEntry);
  }

  const metadata = await decryptJsonWithKey(
    keyEntry.raw,
    b64UrlToBytes(item.encrypted_metadata),
    AAD_META,
  );

  let userState = defaultUserState();
  if (item.encrypted_state) {
    const stateKey = getUserStateKey();
    if (stateKey) {
      try {
        const decrypted = await decryptJsonWithKey(
          stateKey,
          b64UrlToBytes(item.encrypted_state),
          AAD_STATE,
        );
        userState = normalizeUserState(decrypted);
      } catch {
        userState = defaultUserState();
      }
    }
  }

  const entry = {
    item,
    keyEpoch: item.key_epoch,
    metadata:
      metadata && typeof metadata === "object"
        ? metadata
        : { version: 1, name: "Untitled", episodes: [] },
    userState,
    blobsById: buildBlobsMap(item.blobs),
  };
  state.vaultItemsById.set(item.id, entry);
  state.vaultStateByItem.set(item.id, userState);
  return entry;
}

export async function loadVaultLibrary() {
  if (!isVaultUnlocked()) {
    throw new Error("Vault is locked.");
  }
  const res = await api("/api/vault/items");
  const rawItems = Array.isArray(res?.items) ? res.items : [];
  const seenIds = new Set();
  const summaries = [];

  for (const item of rawItems) {
    seenIds.add(item.id);
    try {
      const entry = await decodeVaultItem(item);
      summaries.push(buildVaultShowSummary(entry));
    } catch (err) {
      console.warn(`Failed to decrypt vault item ${item.id}:`, err?.message || err);
    }
  }

  // Drop deleted items and revoke stale poster object URLs.
  for (const oldId of Array.from(state.vaultItemsById.keys())) {
    if (!seenIds.has(oldId)) {
      state.vaultItemsById.delete(oldId);
      state.vaultStateByItem.delete(oldId);
      const oldPoster = state.vaultPosterUrls.get(oldId);
      if (oldPoster) {
        URL.revokeObjectURL(oldPoster);
        state.vaultPosterUrls.delete(oldId);
      }
      posterLoadPromises.delete(oldId);
    }
  }

  return sortShowSummaries(summaries);
}

export async function buildVaultShowData(showId) {
  const id = String(showId);
  let entry = state.vaultItemsById.get(id);
  if (!entry) {
    const res = await api(`/api/vault/items/${encodePath(id)}`);
    if (!res?.item) {
      throw new Error("Vault item not found.");
    }
    entry = await decodeVaultItem(res.item);
  }
  const episodes = buildEpisodesForEntry(entry);
  const userState = getVaultUserState(id);
  const current = resolveCurrentEpisodeForList(episodes, userState);

  return {
    show: buildVaultShowSummary(entry),
    linked_list: {
      head_id: episodes[0]?.id || null,
      tail_id: episodes[episodes.length - 1]?.id || null,
      current_id: current?.id || null,
      episodes,
    },
  };
}

export async function encryptUserStateObject(stateObj) {
  const stateKey = getUserStateKey();
  if (!stateKey) {
    throw new Error("Vault user state key is unavailable.");
  }
  const normalized = normalizeUserState(stateObj);
  const cipherBytes = await encryptJsonWithKey(stateKey, normalized, AAD_STATE);
  return bytesToB64Url(cipherBytes);
}

export async function saveVaultUserState(itemId, stateObj, { useBeacon = false } = {}) {
  const id = String(itemId);
  const normalized = normalizeUserState(stateObj);
  state.vaultStateByItem.set(id, normalized);
  const entry = state.vaultItemsById.get(id);
  if (entry) entry.userState = normalized;

  const encryptedStateB64 = await encryptUserStateObject(normalized);
  const body = JSON.stringify({ encrypted_state: encryptedStateB64 });
  const endpoint = `/api/vault/items/${encodePath(id)}/state`;

  if (useBeacon && navigator.sendBeacon) {
    const sent = navigator.sendBeacon(endpoint, new Blob([body], { type: "application/json" }));
    if (sent) return { ok: true, beacon: true };
  }

  return api(endpoint, {
    method: "PUT",
    body,
    keepalive: useBeacon,
  });
}

export function setVaultCurrentEpisode(itemId, epId) {
  if (!itemId || !epId) return Promise.resolve(null);
  const curState = getVaultUserState(itemId);
  const nextState = {
    ...curState,
    version: 1,
    current_episode_id: epId,
    last_watched_at: new Date().toISOString(),
  };
  return saveVaultUserState(itemId, nextState);
}

export async function saveVaultItemMetadata(itemId, metadataObj, extraPatch = {}) {
  const id = String(itemId);
  const keyEntry = getVaultItemKey(id);
  if (!keyEntry?.raw) {
    throw new Error("Vault item key is unavailable.");
  }
  const cipherBytes = await encryptJsonWithKey(keyEntry.raw, metadataObj, AAD_META);
  const payload = {
    ...extraPatch,
    encrypted_metadata: bytesToB64Url(cipherBytes),
  };
  const res = await api(`/api/vault/items/${encodePath(id)}`, {
    method: "PATCH",
    body: JSON.stringify(payload),
  });
  const entry = state.vaultItemsById.get(id);
  if (entry) {
    entry.metadata = metadataObj;
    if (res?.item) {
      entry.item = res.item;
      entry.keyEpoch = res.item.key_epoch;
      entry.blobsById = buildBlobsMap(res.item.blobs);
    }
  }
  return res?.item || null;
}

export async function updateVaultItemMeta(itemId, { name, visibility } = {}) {
  const id = String(itemId);
  const entry = state.vaultItemsById.get(id);
  if (!entry) throw new Error("Vault item is not loaded.");

  const wasPrivate = entry.item.visibility === "private";
  const nextVisibility = visibility || entry.item.visibility;
  const nextMeta = {
    ...entry.metadata,
    name: name !== undefined ? String(name).trim() || entry.metadata.name : entry.metadata.name,
  };

  const extraPatch = visibility ? { visibility: nextVisibility } : {};
  const updatedItem = await saveVaultItemMetadata(id, nextMeta, extraPatch);

  // When sharing a previously private item, wrap its ItemKey for all users.
  if (wasPrivate && nextVisibility === "shared") {
    const keyEntry = getVaultItemKey(id);
    if (!keyEntry?.raw) {
      throw new Error("Cannot share item: raw item key unavailable.");
    }
    const dir = await api("/api/vault/users/keys");
    const users = Array.isArray(dir?.users) ? dir.users : [];
    if (users.length > 0) {
      const keys = await wrapItemKeyForUsers(keyEntry, users);
      await api(`/api/vault/items/${encodePath(id)}/keys`, {
        method: "POST",
        body: JSON.stringify({
          key_epoch: updatedItem?.key_epoch ?? entry.item.key_epoch,
          keys,
        }),
      });
    }
  }

  return updatedItem;
}

export async function deleteVaultItem(itemId) {
  const id = String(itemId);
  const res = await api(`/api/vault/items/${encodePath(id)}`, { method: "DELETE" });

  const entry = state.vaultItemsById.get(id);
  if (entry?.metadata?.episodes) {
    for (const ep of entry.metadata.episodes) {
      if (ep?.thumb_blob_id) {
        const u = state.vaultThumbUrls.get(ep.thumb_blob_id);
        if (u) {
          URL.revokeObjectURL(u);
          state.vaultThumbUrls.delete(ep.thumb_blob_id);
        }
        thumbLoadPromises.delete(ep.thumb_blob_id);
      }
    }
  }
  const posterUrl = state.vaultPosterUrls.get(id);
  if (posterUrl) {
    URL.revokeObjectURL(posterUrl);
    state.vaultPosterUrls.delete(id);
  }
  posterLoadPromises.delete(id);
  state.vaultItemsById.delete(id);
  state.vaultStateByItem.delete(id);
  return res;
}

async function readCipherBlobFromCacheOrNetwork(blobId) {
  const cacheKey = `/offline-media/${encodeURIComponent(String(blobId))}`;
  if (typeof caches !== "undefined") {
    try {
      const cache = await caches.open(MEDIA_CACHE_NAME);
      const cached = await cache.match(cacheKey);
      if (cached) {
        return await cached.blob();
      }
    } catch {
      // Fall through to network
    }
  }
  const res = await fetch(`/api/vault/blobs/${encodePath(blobId)}/stream`, {
    credentials: "same-origin",
  });
  if (!res.ok) {
    throw new Error(`Failed to fetch encrypted blob (${res.status})`);
  }
  return await res.blob();
}

export async function fetchVaultBlobDecrypted(
  itemId,
  blobId,
  mimeType = "application/octet-stream",
  keyOverride = null,
) {
  const keyEntry = keyOverride || getVaultItemKey(itemId);
  if (!keyEntry) {
    throw new Error("Vault item key is unavailable.");
  }
  const cipherBlob = await readCipherBlobFromCacheOrNetwork(blobId);
  // Derive HKDF blob key from the client UUID embedded in NFV1 header bytes 32..48,
  // NOT the server-assigned storage blob_id.
  const saltUuid = await resolveNfv1SaltUuid(cipherBlob);
  return decryptNfv1Blob(cipherBlob, keyEntry, saltUuid, mimeType);
}

export async function decryptVaultSubtitles(
  itemId,
  subRefs,
  { keyOverride = null, readCipherBlob = null } = {},
) {
  const decryptedSubs = [];
  for (const sub of Array.isArray(subRefs) ? subRefs : []) {
    if (!sub?.blob_id) continue;
    try {
      let plainBlob;
      if (typeof readCipherBlob === "function") {
        const keyEntry = keyOverride || getVaultItemKey(itemId);
        if (!keyEntry) break;
        const cipherBlob = await readCipherBlob(sub.blob_id);
        if (!cipherBlob) continue;
        const saltUuid = await resolveNfv1SaltUuid(cipherBlob);
        plainBlob = await decryptNfv1Blob(cipherBlob, keyEntry, saltUuid, "text/vtt");
      } else {
        plainBlob = await fetchVaultBlobDecrypted(itemId, sub.blob_id, "text/vtt", keyOverride);
      }
      decryptedSubs.push({
        index: sub.index ?? decryptedSubs.length,
        label: sub.label || sub.lang || "Subtitles",
        lang: sub.lang || "und",
        vttText: await plainBlob.text(),
      });
    } catch {
      // Skip unreadable subtitle track
    }
  }
  return decryptedSubs;
}

export function ensureVaultPosterUrl(itemId) {
  const id = String(itemId);
  const cached = state.vaultPosterUrls.get(id);
  if (cached) return Promise.resolve(cached);
  const existing = posterLoadPromises.get(id);
  if (existing) return existing;

  const entry = state.vaultItemsById.get(id);
  const posterBlobId = entry?.metadata?.poster_blob_id || entry?.item?.poster_blob_id;
  if (!posterBlobId || !isVaultUnlocked()) return Promise.resolve(null);

  const mimeType = entry?.metadata?.poster_mime || "image/jpeg";
  const promise = fetchVaultBlobDecrypted(id, posterBlobId, mimeType)
    .then((blob) => {
      if (!isVaultUnlocked()) return null;
      const url = URL.createObjectURL(blob);
      state.vaultPosterUrls.set(id, url);
      return url;
    })
    .catch(() => null)
    .finally(() => {
      posterLoadPromises.delete(id);
    });

  posterLoadPromises.set(id, promise);
  return promise;
}

export function ensureVaultThumbUrl(itemId, blobId) {
  if (!itemId || !blobId) return Promise.resolve(null);
  const bKey = String(blobId);
  const cached = state.vaultThumbUrls.get(bKey);
  if (cached) return Promise.resolve(cached);
  const existing = thumbLoadPromises.get(bKey);
  if (existing) return existing;
  if (!isVaultUnlocked()) return Promise.resolve(null);

  const promise = fetchVaultBlobDecrypted(itemId, bKey, "image/jpeg")
    .then((blob) => {
      if (!isVaultUnlocked()) return null;
      const url = URL.createObjectURL(blob);
      state.vaultThumbUrls.set(bKey, url);
      return url;
    })
    .catch(() => null)
    .finally(() => {
      thumbLoadPromises.delete(bKey);
    });

  thumbLoadPromises.set(bKey, promise);
  return promise;
}

export async function ensureSwKeyForBlob(
  itemId,
  blobMeta,
  mimeType = "video/mp4",
  keyOverride = null,
) {
  if (!blobMeta) {
    throw new Error("Missing encrypted blob metadata.");
  }
  const blobId = blobMeta.id || blobMeta.blobId;
  if (!blobId) {
    throw new Error("Missing encrypted blob ID.");
  }
  const keyEntry = keyOverride || getVaultItemKey(itemId);
  if (!keyEntry) {
    throw new Error("Vault item key is unavailable.");
  }
  const headerB64 = blobMeta.header_bytes || blobMeta.headerBytesB64;
  const header = blobMeta.header
    ? blobMeta.header
    : headerB64
      ? decodeNfv1Header(b64UrlToBytes(headerB64))
      : null;
  if (!header) {
    throw new Error("Missing NFV1 header metadata.");
  }
  // Derive HKDF blob key from the client UUID embedded in header.blobIdBytes (bytes 32..48),
  // while registering the derived key under the server blob_id used by /e2ee-media/<blobId>.
  const saltUuid = blobIdBytesToUuid(header.blobIdBytes);
  const blobKey = await deriveBlobKey(keyEntry, saltUuid);
  const ok = await registerBlobKeyWithSW(blobId, blobKey, header, mimeType || "video/mp4");
  if (!ok) {
    throw new Error("Service Worker is unavailable for E2EE playback.");
  }
  return true;
}

function setSyncKeysBannerVisible(visible, count = 0) {
  const banner = byId("syncKeysBanner");
  if (!banner) return;
  banner.classList.toggle("hidden", !visible);
  const btn = byId("syncSharedKeysBtn");
  if (btn && count > 0) {
    btn.title = `Share keys with newly added users (${count} item${count === 1 ? "" : "s"} pending)`;
  }
}

export async function checkAndSyncMissingSharedKeys({ autoSync = true } = {}) {
  if (!state.e2eeEnabled || !isVaultUnlocked() || state.offlineMode) {
    setSyncKeysBannerVisible(false);
    return { synced: 0, remaining: 0 };
  }
  if (syncInFlight) return { synced: 0, remaining: 0 };
  syncInFlight = true;

  try {
    const res = await api("/api/vault/items/missing-recipients");
    const items = Array.isArray(res?.items) ? res.items : [];
    if (items.length === 0) {
      setSyncKeysBannerVisible(false);
      return { synced: 0, remaining: 0 };
    }
    if (!autoSync) {
      setSyncKeysBannerVisible(true, items.length);
      return { synced: 0, remaining: items.length };
    }

    let synced = 0;
    let remaining = 0;
    for (const item of items) {
      const missingUsers = Array.isArray(item.missing_users) ? item.missing_users : [];
      if (missingUsers.length === 0) continue;
      try {
        let keyEntry = getVaultItemKey(item.item_id);
        if (!keyEntry?.raw) {
          keyEntry = await unwrapItemKey(item.kem_ciphertext, item.wrapped_item_key);
          setVaultItemKey(item.item_id, keyEntry);
        }
        const keys = await wrapItemKeyForUsers(keyEntry, missingUsers);
        await api(`/api/vault/items/${encodePath(item.item_id)}/keys`, {
          method: "POST",
          body: JSON.stringify({
            key_epoch: item.key_epoch,
            keys,
          }),
        });
        synced += 1;
      } catch (err) {
        console.warn(`Key sync failed for item ${item.item_id}:`, err?.message || err);
        remaining += 1;
      }
    }

    setSyncKeysBannerVisible(remaining > 0, remaining);
    if (synced > 0) {
      showToast(
        `Synced encryption keys for ${synced} shared item${synced === 1 ? "" : "s"}.`,
        "success",
      );
    }
    return { synced, remaining };
  } catch {
    return { synced: 0, remaining: 0 };
  } finally {
    syncInFlight = false;
  }
}

export function importVaultWatchHistoryJson(parsed) {
  return applyVaultWatchHistoryImport(parsed, saveVaultUserState);
}

export function revokeVaultObjectUrls() {
  for (const url of state.vaultPosterUrls.values()) {
    URL.revokeObjectURL(url);
  }
  state.vaultPosterUrls.clear();
  posterLoadPromises.clear();

  for (const url of state.vaultThumbUrls.values()) {
    URL.revokeObjectURL(url);
  }
  state.vaultThumbUrls.clear();
  thumbLoadPromises.clear();
}

export function clearVaultState() {
  revokeVaultObjectUrls();
  state.vaultItemsById.clear();
  state.vaultStateByItem.clear();
  setSyncKeysBannerVisible(false);
}
