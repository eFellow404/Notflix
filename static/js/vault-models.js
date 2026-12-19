// Pure data-model builders and RAM state accessors for decrypted E2EE vault items.

import { computeProgressPercent } from "./utils.js";
import { state } from "./state.js";

export const AAD_META = "notflix-meta-v1";
export const AAD_STATE = "notflix-state-v1";

export function defaultUserState() {
  return {
    version: 1,
    current_episode_id: null,
    last_watched_at: null,
    episodes: {},
  };
}

export function normalizeUserState(raw) {
  if (!raw || typeof raw !== "object") return defaultUserState();
  return {
    version: 1,
    current_episode_id: raw.current_episode_id || null,
    last_watched_at: raw.last_watched_at || null,
    episodes: raw.episodes && typeof raw.episodes === "object" ? { ...raw.episodes } : {},
  };
}

export function buildBlobsMap(blobs) {
  const map = new Map();
  if (!Array.isArray(blobs)) return map;
  for (const b of blobs) {
    if (b?.id) map.set(String(b.id), b);
  }
  return map;
}

export function normalizeRelPath(raw) {
  return String(raw || "")
    .trim()
    .replace(/\\/g, "/")
    .replace(/^(\.\/|\/)+/, "")
    .toLowerCase();
}

export function getVaultBlobMeta(itemId, blobId) {
  if (!itemId || !blobId) return null;
  const entry = state.vaultItemsById.get(String(itemId));
  return entry?.blobsById?.get(String(blobId)) || null;
}

export function getVaultItemEntry(itemId) {
  if (!itemId) return null;
  return state.vaultItemsById.get(String(itemId)) || null;
}

export function getVaultUserState(itemId) {
  const id = String(itemId);
  const existing = state.vaultStateByItem.get(id);
  if (existing) return existing;
  const created = defaultUserState();
  state.vaultStateByItem.set(id, created);
  return created;
}

export function mergeEpisodeWithState(
  itemId,
  epMeta,
  epState,
  prevId = null,
  nextId = null,
  index = 0,
) {
  const st = epState && typeof epState === "object" ? epState : {};
  const pos = Number.isFinite(st.position_sec) ? Math.max(0, st.position_sec) : 0;
  const dur =
    Number.isFinite(st.duration_sec) && st.duration_sec > 0
      ? st.duration_sec
      : Number(epMeta.duration_sec) || 0;
  const watched = Boolean(st.watched);

  // User state overrides intro only when explicitly edited/cleared by this user.
  let introStart = epMeta.intro_start_sec ?? null;
  let introEnd = epMeta.intro_end_sec ?? null;
  let introSource = epMeta.intro_source || "none";
  if (st.intro_cleared === true) {
    introStart = null;
    introEnd = null;
    introSource = "manual";
  } else if (
    st.intro_start_sec !== undefined &&
    st.intro_end_sec !== undefined &&
    st.intro_start_sec !== null &&
    st.intro_end_sec !== null
  ) {
    introStart = st.intro_start_sec;
    introEnd = st.intro_end_sec;
    introSource = st.intro_source || "manual";
  }

  return {
    id: epMeta.id,
    show_id: itemId,
    blob_id: epMeta.blob_id || null,
    mime_type: epMeta.mime_type || "video/mp4",
    file_path: epMeta.relative_path || epMeta.filename || epMeta.id,
    relative_path: epMeta.relative_path || epMeta.filename || epMeta.id,
    filename: epMeta.filename || epMeta.title || epMeta.id,
    title: epMeta.title || epMeta.filename || "Untitled",
    season: epMeta.season ?? null,
    episode_number: epMeta.episode_number ?? null,
    disc: epMeta.disc ?? null,
    is_extra: Boolean(epMeta.is_extra),
    display_code: epMeta.display_code || "EP",
    duration_sec: dur,
    file_size: Number(epMeta.file_size) || 0,
    thumb_blob_id: epMeta.thumb_blob_id || null,
    storyboard_blob_id: epMeta.storyboard_blob_id || null,
    storyboard_meta: epMeta.storyboard_meta || null,
    subtitles: Array.isArray(epMeta.subtitles) ? epMeta.subtitles : [],
    chapters: Array.isArray(epMeta.chapters) ? epMeta.chapters : null,
    position_sec: pos,
    watched,
    progress_percent: computeProgressPercent(pos, dur, watched),
    intro_start_sec: introStart,
    intro_end_sec: introEnd,
    intro_confidence: epMeta.intro_confidence ?? null,
    intro_source: introSource,
    outro_start_sec: epMeta.outro_start_sec ?? null,
    outro_source: epMeta.outro_source || "none",
    prev_id: prevId,
    next_id: nextId,
    index,
  };
}

export function buildEpisodesForEntry(entry) {
  const itemId = entry.item.id;
  const metaEps = Array.isArray(entry.metadata?.episodes) ? entry.metadata.episodes : [];
  const userState = getVaultUserState(itemId);
  const epsState = userState.episodes || {};
  return metaEps.map((epMeta, i) =>
    mergeEpisodeWithState(
      itemId,
      epMeta,
      epsState[epMeta.id],
      i > 0 ? metaEps[i - 1].id : null,
      i + 1 < metaEps.length ? metaEps[i + 1].id : null,
      i,
    ),
  );
}

export function resolveCurrentEpisodeForList(episodes, userState) {
  if (!episodes.length) return null;
  if (userState?.current_episode_id) {
    const match = episodes.find((e) => e.id === userState.current_episode_id);
    if (match) return match;
  }
  return episodes.find((e) => !e.watched) || episodes[0];
}

export function buildVaultShowSummary(entry) {
  const item = entry.item;
  const meta = entry.metadata || {};
  const userState = getVaultUserState(item.id);
  const episodes = buildEpisodesForEntry(entry);
  const watchedCount = episodes.filter((e) => e.watched).length;
  const currentEpisode = resolveCurrentEpisodeForList(episodes, userState);
  const posterBlobId = meta.poster_blob_id || item.poster_blob_id || null;
  const cachedPosterUrl = state.vaultPosterUrls.get(item.id) || null;

  return {
    id: item.id,
    name: meta.name || "Untitled Media",
    media_type: meta.media_type === "movie" ? "movie" : "tv",
    visibility: item.visibility || "private",
    episode_count: episodes.length,
    watched_count: watchedCount,
    has_poster: Boolean(posterBlobId),
    poster_blob_id: posterBlobId,
    poster_mime: meta.poster_mime || "image/jpeg",
    offline_poster_url: cachedPosterUrl,
    folder_exists: true,
    can_manage: item.can_manage !== false,
    is_managed_upload: true,
    manual_order: Boolean(meta.manual_order),
    intro_scanned_at: meta.intro_scanned_at || null,
    last_watched_at: userState.last_watched_at || null,
    current_episode: currentEpisode,
  };
}

export function sortShowSummaries(shows) {
  return [...shows].sort(
    (a, b) =>
      String(b.last_watched_at || "").localeCompare(String(a.last_watched_at || "")) ||
      String(a.name || "").localeCompare(String(b.name || ""), undefined, {
        sensitivity: "base",
      }),
  );
}
