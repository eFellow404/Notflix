// Portable watch history JSON export & import helpers for E2EE vault items.

import { state } from "./state.js";
import {
  buildEpisodesForEntry,
  getVaultUserState,
  normalizeRelPath,
  normalizeUserState,
} from "./vault-models.js";

export function exportVaultWatchHistoryJson() {
  const shows = [];
  for (const [itemId, entry] of state.vaultItemsById.entries()) {
    const userState = getVaultUserState(itemId);
    const episodes = buildEpisodesForEntry(entry);
    const currentEp = userState.current_episode_id
      ? episodes.find((e) => e.id === userState.current_episode_id)
      : null;

    shows.push({
      name: entry.metadata?.name || "Untitled",
      folder_path: `vault:${itemId}`,
      current_episode_relative_path: currentEp?.relative_path || null,
      last_watched_at: userState.last_watched_at || null,
      episodes: episodes.map((ep) => ({
        relative_path: ep.relative_path,
        filename: ep.filename,
        position_sec: ep.position_sec || 0,
        duration_sec: ep.duration_sec || 0,
        watched: Boolean(ep.watched),
        intro_start_sec: ep.intro_start_sec ?? null,
        intro_end_sec: ep.intro_end_sec ?? null,
        intro_source: ep.intro_source || "none",
        outro_start_sec: ep.outro_start_sec ?? null,
        outro_source: ep.outro_source || "none",
      })),
    });
  }

  return {
    version: 1,
    exported_at: new Date().toISOString(),
    shows,
  };
}

function buildShowLookupMaps() {
  const byPath = new Map();
  const byName = new Map();
  for (const [itemId, entry] of state.vaultItemsById.entries()) {
    byPath.set(`vault:${itemId}`.toLowerCase(), itemId);
    const nameKey = String(entry.metadata?.name || "").trim().toLowerCase();
    if (nameKey && !byName.has(nameKey)) {
      byName.set(nameKey, itemId);
    }
  }
  return { byPath, byName };
}

function buildEpisodeLookupMaps(metaEps) {
  const byRel = new Map();
  const byFilename = new Map();
  for (const ep of metaEps) {
    byRel.set(normalizeRelPath(ep.relative_path), ep.id);
    const fname = String(ep.filename || "").trim().toLowerCase();
    if (fname) {
      byFilename.set(fname, byFilename.has(fname) ? null : ep.id); // null marks ambiguous
    }
  }
  return { byRel, byFilename };
}

function mergeImportedEpisodeState(prev, expEp) {
  const nextEpState = {
    ...prev,
    position_sec: Number.isFinite(Number(expEp.position_sec))
      ? Math.max(0, Number(expEp.position_sec))
      : prev.position_sec || 0,
    duration_sec:
      Number.isFinite(Number(expEp.duration_sec)) && Number(expEp.duration_sec) > 0
        ? Number(expEp.duration_sec)
        : prev.duration_sec || 0,
    watched: Boolean(expEp.watched),
    updated_at: new Date().toISOString(),
  };
  if (
    expEp.intro_start_sec !== null &&
    expEp.intro_start_sec !== undefined &&
    expEp.intro_end_sec !== null &&
    expEp.intro_end_sec !== undefined
  ) {
    nextEpState.intro_start_sec = Number(expEp.intro_start_sec);
    nextEpState.intro_end_sec = Number(expEp.intro_end_sec);
    nextEpState.intro_source = expEp.intro_source || "manual";
    delete nextEpState.intro_cleared;
  }
  return nextEpState;
}

function applyImportedShowToState(expShow, itemId, entry) {
  const metaEps = Array.isArray(entry?.metadata?.episodes) ? entry.metadata.episodes : [];
  const { byRel, byFilename } = buildEpisodeLookupMaps(metaEps);
  const nextState = normalizeUserState(getVaultUserState(itemId));
  let dirty = false;
  let updatedEpisodes = 0;
  let skippedEpisodes = 0;

  for (const expEp of Array.isArray(expShow?.episodes) ? expShow.episodes : []) {
    const relKey = normalizeRelPath(expEp?.relative_path);
    const fnameKey = String(expEp?.filename || "").trim().toLowerCase();
    const epId = byRel.get(relKey) || byFilename.get(fnameKey) || null;
    if (!epId) {
      skippedEpisodes += 1;
      continue;
    }
    nextState.episodes[epId] = mergeImportedEpisodeState(nextState.episodes[epId] || {}, expEp);
    updatedEpisodes += 1;
    dirty = true;
  }

  if (expShow?.current_episode_relative_path) {
    const curId = byRel.get(normalizeRelPath(expShow.current_episode_relative_path));
    if (curId) {
      nextState.current_episode_id = curId;
      dirty = true;
    }
  }
  if (expShow?.last_watched_at) {
    nextState.last_watched_at = String(expShow.last_watched_at);
    dirty = true;
  }

  return { nextState, dirty, updatedEpisodes, skippedEpisodes };
}

export async function applyVaultWatchHistoryImport(parsed, saveUserState) {
  const importShows = Array.isArray(parsed?.shows) ? parsed.shows : [];
  const { byPath, byName } = buildShowLookupMaps();

  let matchedShows = 0;
  let unmatchedShows = 0;
  let updatedEpisodes = 0;
  let skippedEpisodes = 0;

  for (const expShow of importShows) {
    const pathKey = String(expShow?.folder_path || "").trim().toLowerCase();
    const nameKey = String(expShow?.name || "").trim().toLowerCase();
    const itemId = byPath.get(pathKey) || byName.get(nameKey);
    if (!itemId) {
      unmatchedShows += 1;
      continue;
    }

    const result = applyImportedShowToState(expShow, itemId, state.vaultItemsById.get(itemId));
    updatedEpisodes += result.updatedEpisodes;
    skippedEpisodes += result.skippedEpisodes;

    if (result.dirty && typeof saveUserState === "function") {
      await saveUserState(itemId, result.nextState);
    }
    matchedShows += 1;
  }

  return {
    summary: {
      matched_shows: matchedShows,
      unmatched_shows: unmatchedShows,
      updated_episodes: updatedEpisodes,
      skipped_episodes: skippedEpisodes,
    },
  };
}
