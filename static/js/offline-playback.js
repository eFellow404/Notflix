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

export function mergeVaultUserStates(baseState, incomingState) {
  const norm = (raw) => {
    if (!raw || typeof raw !== "object") {
      return { version: 1, current_episode_id: null, last_watched_at: null, episodes: {} };
    }
    return {
      version: 1,
      current_episode_id: raw.current_episode_id || null,
      last_watched_at: raw.last_watched_at || null,
      episodes: raw.episodes && typeof raw.episodes === "object" ? raw.episodes : {},
    };
  };

  const compareIso = (a, b) => {
    const sa = a ? String(a) : "";
    const sb = b ? String(b) : "";
    if (!sa && !sb) return 0;
    if (sa && !sb) return 1;
    if (!sa && sb) return -1;
    const ta = Date.parse(sa);
    const tb = Date.parse(sb);
    if (Number.isFinite(ta) && Number.isFinite(tb) && ta !== tb) {
      return ta - tb;
    }
    return sa === sb ? 0 : sa > sb ? 1 : -1;
  };

  const base = norm(baseState);
  const inc = norm(incomingState);

  const episodes = {};
  const epIds = new Set([...Object.keys(base.episodes), ...Object.keys(inc.episodes)]);
  for (const epId of epIds) {
    const a = base.episodes[epId];
    const b = inc.episodes[epId];
    const hasA = Boolean(a && typeof a === "object");
    const hasB = Boolean(b && typeof b === "object");
    if (hasA && !hasB) {
      episodes[epId] = { ...a };
    } else if (!hasA && hasB) {
      episodes[epId] = { ...b };
    } else if (hasA && hasB) {
      const cmp = compareIso(b.updated_at, a.updated_at);
      const older = cmp >= 0 ? a : b;
      const newer = cmp >= 0 ? b : a;
      const mergedEp = { ...older, ...newer };
      if (newer.intro_cleared === true) {
        delete mergedEp.intro_start_sec;
        delete mergedEp.intro_end_sec;
        delete mergedEp.intro_source;
      } else if (
        newer.intro_start_sec !== undefined &&
        newer.intro_start_sec !== null &&
        newer.intro_end_sec !== undefined &&
        newer.intro_end_sec !== null
      ) {
        delete mergedEp.intro_cleared;
      }
      episodes[epId] = mergedEp;
    }
  }

  const lastCmp = compareIso(inc.last_watched_at, base.last_watched_at);
  let lastWatchedAt;
  let currentEpisodeId;
  if (lastCmp > 0) {
    lastWatchedAt = inc.last_watched_at;
    currentEpisodeId = inc.current_episode_id || base.current_episode_id || null;
  } else if (lastCmp < 0) {
    lastWatchedAt = base.last_watched_at;
    currentEpisodeId = base.current_episode_id || inc.current_episode_id || null;
  } else {
    lastWatchedAt = inc.last_watched_at || base.last_watched_at || null;
    currentEpisodeId = inc.current_episode_id || base.current_episode_id || null;
  }

  return {
    version: 1,
    current_episode_id: currentEpisodeId,
    last_watched_at: lastWatchedAt,
    episodes,
  };
}

export async function decodeOfflineE2eeRecord(rec) {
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
  if (rawRecs.length > 0 && rawRecs[0]?.isE2ee && isVaultUnlocked()) {
    await getOrUnwrapKeyForOfflineRecord(rawRecs[0]).catch(() => null);
  }
  const recs = await Promise.all(rawRecs.map((r) => (r.isE2ee ? decodeOfflineE2eeRecord(r) : r)));
  recs.sort(compareOfflineRecords);
  const first = recs[0];

  if (first?.isE2ee && isVaultUnlocked()) {
    const showId = String(first.vaultItemId || first.showId);
    let merged = state.vaultStateByItem.get(showId) || null;
    for (const r of recs) {
      if (r._userState) {
        merged = mergeVaultUserStates(merged, r._userState);
      }
    }
    if (merged) {
      state.vaultStateByItem.set(showId, merged);
      for (const r of recs) {
        const epState = merged.episodes?.[r.id];
        if (!epState) continue;
        const epMeta = Array.isArray(r._meta?.episodes)
          ? r._meta.episodes.find((e) => e.id === r.id)
          : null;
        r.positionSec = Number.isFinite(epState.position_sec) ? Math.max(0, epState.position_sec) : 0;
        if (Number.isFinite(epState.duration_sec) && epState.duration_sec > 0) {
          r.durationSec = epState.duration_sec;
        }
        r.watched = Boolean(epState.watched);
        r.updatedAt = epState.updated_at || r.updatedAt || null;
        r.introStartSec = epState.intro_cleared
          ? null
          : (epState.intro_start_sec ?? epMeta?.intro_start_sec ?? null);
        r.introEndSec = epState.intro_cleared
          ? null
          : (epState.intro_end_sec ?? epMeta?.intro_end_sec ?? null);
      }
    }
  }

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

export async function saveOfflineProgressLocal(
  episodeId,
  payload,
  e2eeNextState = null,
  { queuePending = true } = {},
) {
  const rec = savedRecords.get(episodeId);
  if (state.e2eeEnabled || rec?.isE2ee) {
    const itemId = rec?.vaultItemId || rec?.showId || state.activeShow?.id;
    if (!itemId || !getUserStateKey()) return null;
    const stateObj = e2eeNextState || state.vaultStateByItem.get(String(itemId));
    if (!stateObj) return null;
    const encryptedStateB64 = await encryptUserStateObject(stateObj).catch(() => null);
    if (!encryptedStateB64) return null;
    const itemIdStr = String(itemId);
    for (const r of savedRecords.values()) {
      if (String(r.vaultItemId || r.showId) === itemIdStr) {
        r.encryptedStateB64 = encryptedStateB64;
        await idbPut("episodes", r).catch(() => {});
      }
    }
    if (queuePending) {
      await idbPut("pendingProgress", {
        episodeId,
        ownerScope: getOfflineOwnerScope(),
        isE2ee: true,
        vaultItemId: itemId,
        encryptedStateB64,
        updatedAt: new Date().toISOString(),
      }).catch(() => {});
    } else {
      await idbDelete("pendingProgress", episodeId).catch(() => {});
    }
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

  if (queuePending) {
    await idbPut("pendingProgress", {
      episodeId,
      ownerScope: getOfflineOwnerScope(),
      positionSec: pos,
      durationSec: dur > 0 ? dur : null,
      watched,
      updatedAt: now,
    }).catch(() => {});
  } else {
    await idbDelete("pendingProgress", episodeId).catch(() => {});
  }

  return rec ? toEpisodeApiObject(rec) : null;
}

export async function syncPendingOfflineProgress() {
  if (state.offlineMode) return 0;
  const scope = getOfflineOwnerScope();
  const rows = await idbGetAll("pendingProgress").catch(() => []);
  const ours = rows.filter((r) => r && r.ownerScope === scope);
  if (ours.length === 0) return 0;

  let synced = 0;

  if (state.e2eeEnabled) {
    const e2eeByItem = new Map();
    for (const row of ours) {
      if (row.isE2ee && row.vaultItemId && row.encryptedStateB64) {
        const key = String(row.vaultItemId);
        if (!e2eeByItem.has(key)) e2eeByItem.set(key, []);
        e2eeByItem.get(key).push(row);
      }
    }

    const stateKey = getUserStateKey();
    for (const [itemId, group] of e2eeByItem.entries()) {
      group.sort((a, b) => String(a.updatedAt || "").localeCompare(String(b.updatedAt || "")));
      try {
        let encryptedStateToPut = group[group.length - 1].encryptedStateB64;
        let mergedState = null;

        if (stateKey) {
          let localState = null;
          for (const row of group) {
            try {
              const dec = await decryptJsonWithKey(
                stateKey,
                b64UrlToBytes(row.encryptedStateB64),
                AAD_STATE,
              );
              localState = localState ? mergeVaultUserStates(localState, dec) : dec;
            } catch {
              // Skip unreadable pending row
            }
          }

          if (localState) {
            let serverState = null;
            try {
              const remote = await api(`/api/vault/items/${encodePath(itemId)}/state`);
              if (remote?.encrypted_state) {
                try {
                  serverState = await decryptJsonWithKey(
                    stateKey,
                    b64UrlToBytes(remote.encrypted_state),
                    AAD_STATE,
                  );
                } catch {
                  serverState = null;
                }
              }
            } catch (fetchErr) {
              if (fetchErr?.status !== 404) {
                throw fetchErr;
              }
            }

            mergedState = mergeVaultUserStates(serverState, localState);
            encryptedStateToPut = await encryptUserStateObject(mergedState);
          }
        }

        await api(`/api/vault/items/${encodePath(itemId)}/state`, {
          method: "PUT",
          body: JSON.stringify({ encrypted_state: encryptedStateToPut }),
        });

        if (mergedState) {
          state.vaultStateByItem.set(itemId, mergedState);
          const entry = state.vaultItemsById.get(itemId);
          if (entry) entry.userState = mergedState;
        }
        for (const r of savedRecords.values()) {
          if (String(r.vaultItemId || r.showId) === itemId) {
            r.encryptedStateB64 = encryptedStateToPut;
            await idbPut("episodes", r).catch(() => {});
          }
        }
        for (const row of group) {
          await idbDelete("pendingProgress", row.episodeId).catch(() => {});
        }
        synced += group.length;
      } catch (err) {
        if (err?.status === 404) {
          for (const row of group) {
            await idbDelete("pendingProgress", row.episodeId).catch(() => {});
          }
        } else if (!err?.status) {
          break;
        }
      }
    }
    return synced;
  }

  for (const item of ours) {
    if (item.isE2ee) continue;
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
