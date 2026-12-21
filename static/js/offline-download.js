// Streaming offline save queue (plaintext & E2EE NFV1).

import { MEDIA_CACHE_NAME, api, encodePath, showToast } from "./utils.js";
import { state } from "./state.js";
import { getUserStateKey } from "./crypto.js";
import { encryptUserStateObject, getVaultBlobMeta, getVaultItemEntry } from "./vault-api.js";
import {
  cacheKeyForMedia,
  deleteStoredMedia,
  getOfflineOwnerScope,
  idbDelete,
  idbPut,
  savedRecords,
  storeStreamToCacheStorage,
  storeStreamToIndexedDb,
} from "./offline-store.js";
import { fetchResilientCipherResponse, triggerFileDownload } from "./offline-export.js";

export { triggerFileDownload };

export const downloadQueue = [];
let activeDownload = null;

let downloadHooks = {
  onChanged: () => {},
  onProgressTick: () => {},
  onOpenModal: () => {},
};

export function setOfflineDownloadHooks(hooks = {}) {
  downloadHooks = { ...downloadHooks, ...hooks };
}

export function getActiveDownload() {
  return activeDownload;
}

export function getDownloadStatus(episodeId) {
  if (!episodeId) return null;
  if (activeDownload && activeDownload.episode.id === episodeId) {
    const { receivedBytes, totalBytes } = activeDownload;
    return {
      state: "downloading",
      receivedBytes,
      totalBytes,
      percent: totalBytes > 0 ? Math.min(99, Math.round((receivedBytes / totalBytes) * 100)) : null,
    };
  }
  if (downloadQueue.some((item) => item.episode.id === episodeId)) {
    return { state: "queued", percent: 0 };
  }
  if (savedRecords.has(episodeId)) {
    return { state: "saved", percent: 100 };
  }
  return null;
}

/* ==================== STREAMING OFFLINE SAVE QUEUE ==================== */

function storeMediaResponse(mediaId, response, contentType, item = null, trackProgress = false) {
  const onTick = trackProgress ? () => downloadHooks.onProgressTick() : undefined;
  return typeof caches !== "undefined"
    ? storeStreamToCacheStorage(cacheKeyForMedia(mediaId), response, contentType, item, trackProgress, onTick)
    : storeStreamToIndexedDb(mediaId, response, contentType, item, trackProgress, onTick);
}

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
    const res = await fetch(`/api/shows/${encodePath(show.id)}/poster`, { credentials: "same-origin" });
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
          { credentials: "same-origin" },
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
    return { subtitles, needsRemuxHint: Boolean(data.needs_remux_hint) };
  } catch {
    return { subtitles: [], needsRemuxHint: false };
  }
}

async function cacheAuxEncryptedBlob(blobId, signal) {
  if (!blobId) return;
  if (typeof caches !== "undefined") {
    const cache = await caches.open(MEDIA_CACHE_NAME);
    if (await cache.match(cacheKeyForMedia(blobId))) return;
  }
  const resp = await fetchResilientCipherResponse(blobId, 0, signal);
  if (!resp.ok) return;
  await storeMediaResponse(blobId, resp, "application/octet-stream", null, false);
}

async function cacheEpisodeAuxBlobs(ep, entry, signal) {
  const auxBlobIds = [];
  for (const sub of Array.isArray(ep.subtitles) ? ep.subtitles : []) {
    if (sub?.blob_id) {
      await cacheAuxEncryptedBlob(sub.blob_id, signal).catch(() => {});
      auxBlobIds.push(sub.blob_id);
    }
  }
  for (const bid of [ep.thumb_blob_id, ep.storyboard_blob_id]) {
    if (bid) {
      await cacheAuxEncryptedBlob(bid, signal).catch(() => {});
      auxBlobIds.push(bid);
    }
  }
  const posterBlobId = entry.metadata?.poster_blob_id || entry.item?.poster_blob_id || null;
  if (posterBlobId) {
    await cacheAuxEncryptedBlob(posterBlobId, signal).catch(() => {});
  }
  return { auxBlobIds, posterBlobId };
}

async function processE2eeDownloadItem(item) {
  const { episode: ep, show, ownerScope, controller } = item;
  const itemId = show?.id || ep.show_id;
  const entry = getVaultItemEntry(itemId);
  const blobMeta = getVaultBlobMeta(itemId, ep.blob_id);
  if (!entry || !ep.blob_id || !blobMeta) {
    throw new Error("Missing encrypted vault metadata for this episode.");
  }

  const expectedCipherBytes = Number(blobMeta.cipher_size || 0);
  const response = await fetchResilientCipherResponse(ep.blob_id, expectedCipherBytes, controller.signal);
  if (!response.ok) {
    throw new Error(`Encrypted download failed (${response.status})`);
  }

  const lenHdr = Number(response.headers.get("Content-Length") || 0);
  item.totalBytes =
    expectedCipherBytes > 0 ? expectedCipherBytes : lenHdr > 0 ? lenHdr : ep.file_size || 0;
  downloadHooks.onProgressTick();

  const stored = await storeMediaResponse(ep.blob_id, response, "application/octet-stream", item, true);
  const { auxBlobIds, posterBlobId } = await cacheEpisodeAuxBlobs(ep, entry, controller.signal);

  let encryptedStateB64 = entry.item?.encrypted_state || null;
  const userState = state.vaultStateByItem.get(String(itemId));
  if (userState && getUserStateKey()) {
    encryptedStateB64 = await encryptUserStateObject(userState).catch(() => encryptedStateB64);
  }

  const record = {
    id: ep.id,
    ownerScope,
    isE2ee: true,
    vaultItemId: itemId,
    showId: itemId,
    blobId: ep.blob_id,
    headerBytesB64: blobMeta.header_bytes,
    chunkSize: blobMeta.chunk_size,
    plainSize: blobMeta.plain_size,
    cipherSize: blobMeta.cipher_size,
    mimeType: ep.mime_type || "video/mp4",
    sizeBytes: stored.sizeBytes,
    posterBlobId,
    auxBlobIds,
    encryptedMetadataB64: entry.item.encrypted_metadata,
    kemCiphertextB64: entry.item.kem_ciphertext,
    wrappedItemKeyB64: entry.item.wrapped_item_key,
    keyEpoch: entry.item.key_epoch,
    encryptedStateB64,
    savedAt: new Date().toISOString(),
    storageKind: stored.storageKind,
  };

  await idbPut("episodes", record);
  savedRecords.set(record.id, record);
}

async function processDownloadItem(item) {
  const { episode: ep, show, ownerScope, controller } = item;

  if (typeof navigator !== "undefined" && navigator.storage?.persist) {
    navigator.storage.persist().catch(() => {});
  }
  if (state.e2eeEnabled) {
    await processE2eeDownloadItem(item);
    return;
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
  const response = await fetch(url, { credentials: "same-origin", signal: controller.signal });
  if (!response.ok) {
    throw new Error(`Download failed (${response.status})`);
  }

  const lenHdr = Number(response.headers.get("Content-Length") || 0);
  item.totalBytes = lenHdr > 0 ? lenHdr : ep.file_size || 0;
  const contentType = response.headers.get("Content-Type") || "video/mp4";
  downloadHooks.onProgressTick();

  const stored = await storeMediaResponse(ep.id, response, contentType, item, true);
  const nowIso = new Date().toISOString();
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
    savedAt: nowIso,
    updatedAt: ep.position_sec > 0 ? nowIso : null,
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
    downloadHooks.onProgressTick();

    try {
      await processDownloadItem(item);
      showToast(
        `Saved offline: ${item.show?.name || ""} ${item.episode.display_code || ""}`.trim(),
        "success",
      );
    } catch (err) {
      if (err?.name !== "AbortError") {
        showToast(`Offline save failed: ${err.message || "Network error"}`);
      }
    } finally {
      activeDownload = null;
      downloadHooks.onChanged();
    }
  }
}

function enqueueEpisodeItem(ep, show, remux) {
  downloadQueue.push({
    episode: { ...ep },
    show: show ? { ...show } : null,
    ownerScope: getOfflineOwnerScope(),
    remux,
    receivedBytes: 0,
    totalBytes: ep.file_size || 0,
    controller: new AbortController(),
  });
}

function isEpisodeQueued(episodeId) {
  return (
    activeDownload?.episode.id === episodeId ||
    downloadQueue.some((q) => q.episode.id === episodeId)
  );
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
  if (isEpisodeQueued(episode.id)) {
    showToast("Already queued for offline download.");
    return false;
  }

  enqueueEpisodeItem(episode, show, remux);
  downloadHooks.onChanged();
  void pumpDownloadQueue();
  return true;
}

export function saveSeasonOffline(episodes, show = state.activeShow) {
  if (!Array.isArray(episodes) || episodes.length === 0) return 0;
  let added = 0;
  for (const ep of episodes) {
    if (!savedRecords.has(ep.id) && !isEpisodeQueued(ep.id)) {
      enqueueEpisodeItem(ep, show, null);
      added += 1;
    }
  }
  if (added === 0) {
    showToast("All episodes in this group are already saved or queued.");
    return 0;
  }
  showToast(`Queued ${added} episode${added === 1 ? "" : "s"} for offline viewing.`, "success");
  downloadHooks.onChanged();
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
    downloadHooks.onChanged();
    return true;
  }
  return false;
}

export function cancelAllDownloads() {
  downloadQueue.length = 0;
  if (activeDownload) activeDownload.controller.abort();
  downloadHooks.onChanged();
}

export async function removeOfflineEpisode(episodeId) {
  const rec = savedRecords.get(episodeId);
  if (!rec) return;
  await deleteStoredMedia(rec);
  await idbDelete("episodes", episodeId).catch(() => {});
  await idbDelete("pendingProgress", episodeId).catch(() => {});
  savedRecords.delete(episodeId);
  downloadHooks.onChanged();
}

export function toggleEpisodeOfflineAction(ep, show = state.activeShow) {
  if (!ep?.id) return;
  const status = getDownloadStatus(ep.id);
  if (status?.state === "downloading" || status?.state === "queued") {
    cancelOfflineDownload(ep.id);
    showToast("Offline download canceled.");
  } else if (status?.state === "saved") {
    downloadHooks.onOpenModal();
  } else {
    saveEpisodeOffline(ep, show);
  }
}
