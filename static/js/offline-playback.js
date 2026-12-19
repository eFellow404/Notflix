// Offline media playback resolution, E2EE record decoding, library builders, and progress sync.

import { MEDIA_CACHE_NAME, api, computeProgressPercent, encodePath } from "./utils.js";
import { state } from "./state.js";
import {
  b64UrlToBytes,
  decryptJsonWithKey,
  decryptNfv1Blob,
  getUserStateKey,
  isVaultUnlocked,
  resolveNfv1SaltUuid,
} from "./crypto.js";
import {
  AAD_META,
  AAD_STATE,
  decryptVaultSubtitles,
  encryptUserStateObject,
  ensureSwKeyForBlob,
} from "./vault-api.js";
import {
  cacheKeyForMedia,
  compareOfflineRecords,
  getOfflineOwnerScope,
  getOrUnwrapKeyForOfflineRecord,
  groupOfflineRecordsByShow,
  idbDelete,
  idbGetAll,
  idbPut,
  loadOfflineMediaBlob,
  readOfflineCipherBlob,
  savedRecords,
} from "./offline-store.js";

async function decodeOfflineE2eeRecord(rec) {
  if (!rec?.isE2ee) return rec;
  if (!isVaultUnlocked()) {
    return {
      ...rec,
      showName: "Encrypted Media",
      mediaType: "tv",
      displayCode: "E2EE",
      title: "Unlock vault to view title",
      filename: rec.blobId,
      subtitles: [],
    };
  }
  const keyEntry = await getOrUnwrapKeyForOfflineRecord(rec).catch(() => null);
  if (!keyEntry) return rec;

  let meta = null;
  try {
    meta = await decryptJsonWithKey(
      keyEntry.raw,
      b64UrlToBytes(rec.encryptedMetadataB64),
      AAD_META,
    );
  } catch {
    meta = null;
  }
  let userState = null;
  const stateKey = getUserStateKey();
  if (rec.encryptedStateB64 && stateKey) {
    try {
      userState = await decryptJsonWithKey(
        stateKey,
        b64UrlToBytes(rec.encryptedStateB64),
        AAD_STATE,
      );
    } catch {
      userState = null;
    }
  }
  const epMeta = Array.isArray(meta?.episodes) ? meta.episodes.find((e) => e.id === rec.id) : null;
  const epState = userState?.episodes?.[rec.id] || {};
  const dur = epState.duration_sec || epMeta?.duration_sec || 0;
  const pos = epState.position_sec || 0;
  const watched = Boolean(epState.watched);

  return {
    ...rec,
    showName: meta?.name || "Encrypted Media",
    mediaType: meta?.media_type === "movie" ? "movie" : "tv",
    displayCode: epMeta?.display_code || "EP",
    title: epMeta?.title || epMeta?.filename || "Episode",
    season: epMeta?.season ?? null,
    episodeNumber: epMeta?.episode_number ?? null,
    disc: epMeta?.disc ?? null,
    isExtra: Boolean(epMeta?.is_extra),
    filename: epMeta?.filename || rec.blobId,
    durationSec: dur,
    introStartSec: epState.intro_cleared
      ? null
      : (epState.intro_start_sec ?? epMeta?.intro_start_sec ?? null),
    introEndSec: epState.intro_cleared
      ? null
      : (epState.intro_end_sec ?? epMeta?.intro_end_sec ?? null),
    outroStartSec: epMeta?.outro_start_sec ?? null,
    positionSec: pos,
    watched,
    updatedAt: epState.updated_at || null,
    posterDataUrl: state.vaultPosterUrls.get(rec.showId) || null,
    subtitleRefs: Array.isArray(epMeta?.subtitles) ? epMeta.subtitles : [],
    thumbBlobId: epMeta?.thumb_blob_id || null,
    storyboardBlobId: epMeta?.storyboard_blob_id || null,
    storyboardMeta: epMeta?.storyboard_meta || null,
    posterMime: meta?.poster_mime || "image/jpeg",
    _meta: meta,
    _userState: userState,
  };
}

async function ensureOfflineE2eePosterUrl(rec) {
  if (!rec?.isE2ee || !rec.posterBlobId || !isVaultUnlocked()) return null;
  const cachedUrl = state.vaultPosterUrls.get(rec.showId);
  if (cachedUrl) return cachedUrl;
  const keyEntry = await getOrUnwrapKeyForOfflineRecord(rec).catch(() => null);
  if (!keyEntry) return null;
  const cipherBlob = await readOfflineCipherBlob(rec.posterBlobId);
  if (!cipherBlob) return null;
  try {
    const saltUuid = await resolveNfv1SaltUuid(cipherBlob);
    const plainBlob = await decryptNfv1Blob(
      cipherBlob,
      keyEntry,
      saltUuid,
      rec.posterMime || "image/jpeg",
    );
    const url = URL.createObjectURL(plainBlob);
    state.vaultPosterUrls.set(rec.showId, url);
    return url;
  } catch {
    return null;
  }
}

async function decodeShowOfflineRecords(rawRecs) {
  const recs = await Promise.all(rawRecs.map((r) => (r.isE2ee ? decodeOfflineE2eeRecord(r) : r)));
  recs.sort(compareOfflineRecords);
  const first = recs[0];
  const posterUrl =
    recs.find((r) => r.posterDataUrl)?.posterDataUrl ||
    (first.isE2ee ? await ensureOfflineE2eePosterUrl(first) : null);
  const currentRec =
    recs
      .filter((r) => !r.watched && r.positionSec > 1)
      .sort((a, b) => String(b.updatedAt || "").localeCompare(String(a.updatedAt || "")))[0] ||
    recs.find((r) => !r.watched) ||
    recs[0];
  return { recs, first, posterUrl, currentRec };
}

function toEpisodeApiObject(rec, prevId = null, nextId = null, index = 0) {
  const dur = rec.durationSec || 0;
  return {
    id: rec.id,
    show_id: rec.showId,
    blob_id: rec.blobId || null,
    mime_type: rec.mimeType || "video/mp4",
    thumb_blob_id: rec.thumbBlobId || null,
    storyboard_blob_id: rec.storyboardBlobId || null,
    storyboard_meta: rec.storyboardMeta || null,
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
    progress_percent: computeProgressPercent(rec.positionSec, dur, rec.watched),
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

export async function resolveOfflinePlaybackSource(episodeId) {
  const rec = savedRecords.get(episodeId);
  if (!rec) return null;

  if (rec.isE2ee) {
    if (!isVaultUnlocked()) return null;
    const keyEntry = await getOrUnwrapKeyForOfflineRecord(rec);
    if (!keyEntry) return null;
    const decoded = await decodeOfflineE2eeRecord(rec);
    await ensureSwKeyForBlob(
      rec.vaultItemId || rec.showId,
      { id: rec.blobId, headerBytesB64: rec.headerBytesB64 },
      rec.mimeType,
      keyEntry,
    );

    const subtitles = await decryptVaultSubtitles(
      rec.vaultItemId || rec.showId,
      decoded.subtitleRefs || [],
      { keyOverride: keyEntry, readCipherBlob: readOfflineCipherBlob },
    );

    return {
      url: `/e2ee-media/${encodeURIComponent(rec.blobId)}`,
      isObjectUrl: false,
      subtitles,
      record: decoded,
      isE2ee: true,
    };
  }

  if (
    rec.storageKind === "cache" &&
    typeof caches !== "undefined" &&
    navigator.serviceWorker?.controller
  ) {
    try {
      const cache = await caches.open(MEDIA_CACHE_NAME);
      const cacheKey = cacheKeyForMedia(episodeId);
      const hit = await cache.match(cacheKey);
      if (hit) {
        return {
          url: cacheKey,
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

export async function buildOfflineLibraryShows() {
  const byShow = groupOfflineRecordsByShow();
  const shows = [];
  for (const [showId, rawRecs] of byShow.entries()) {
    const { recs, first, posterUrl, currentRec } = await decodeShowOfflineRecords(rawRecs);
    const watchedCount = recs.filter((r) => r.watched).length;
    const lastWatchedAt =
      recs
        .map((r) => r.updatedAt)
        .filter(Boolean)
        .sort()
        .pop() || null;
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
      current_episode: toEpisodeApiObject(currentRec),
    });
  }
  shows.sort(
    (a, b) =>
      String(b.last_watched_at || "").localeCompare(String(a.last_watched_at || "")) ||
      a.name.localeCompare(b.name),
  );
  return shows;
}

export async function buildOfflineShowData(showId) {
  const byShow = groupOfflineRecordsByShow();
  const rawRecs = byShow.get(showId) || [];
  if (rawRecs.length === 0) {
    throw new Error("No offline episodes saved for this title.");
  }
  const { recs, first, posterUrl, currentRec } = await decodeShowOfflineRecords(rawRecs);
  const episodes = recs.map((r, i) =>
    toEpisodeApiObject(
      r,
      i > 0 ? recs[i - 1].id : null,
      i + 1 < recs.length ? recs[i + 1].id : null,
      i,
    ),
  );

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

export async function saveOfflineProgressLocal(episodeId, payload, e2eeNextState = null) {
  const rec = savedRecords.get(episodeId);
  if (state.e2eeEnabled || rec?.isE2ee) {
    const itemId = rec?.vaultItemId || state.activeShow?.id;
    if (!itemId || !getUserStateKey()) return null;
    const stateObj = e2eeNextState || state.vaultStateByItem.get(String(itemId));
    if (!stateObj) return null;
    const encryptedStateB64 = await encryptUserStateObject(stateObj).catch(() => null);
    if (!encryptedStateB64) return null;
    if (rec) {
      rec.encryptedStateB64 = encryptedStateB64;
      await idbPut("episodes", rec).catch(() => {});
    }
    await idbPut("pendingProgress", {
      episodeId,
      ownerScope: getOfflineOwnerScope(),
      isE2ee: true,
      vaultItemId: itemId,
      encryptedStateB64,
      updatedAt: new Date().toISOString(),
    }).catch(() => {});
    return null;
  }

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
      if (item.isE2ee && item.vaultItemId && item.encryptedStateB64) {
        if (!state.e2eeEnabled) continue;
        await api(`/api/vault/items/${encodePath(item.vaultItemId)}/state`, {
          method: "PUT",
          body: JSON.stringify({ encrypted_state: item.encryptedStateB64 }),
        });
      } else {
        if (state.e2eeEnabled) continue;
        await api(`/api/episodes/${encodePath(item.episodeId)}/progress`, {
          method: "PATCH",
          body: JSON.stringify({
            position_sec: item.positionSec,
            duration_sec: item.durationSec,
            watched: item.watched,
          }),
        });
      }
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
