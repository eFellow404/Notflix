// Central reactive-style application state container and explicit state helpers.

import { buildEpisodeGroups } from "./seasons.js";
import { sanitizeCryptoBundle } from "./types.js";

/** @typedef {import("./types.js").ActiveMode} ActiveMode */
/** @typedef {import("./types.js").AudioTrackInfo} AudioTrackInfo */
/** @typedef {import("./types.js").AuthStatusResponse} AuthStatusResponse */
/** @typedef {import("./types.js").CryptoBundle} CryptoBundle */
/** @typedef {import("./types.js").EpisodeGroup} EpisodeGroup */
/** @typedef {import("./types.js").EpisodeView} EpisodeView */
/** @typedef {import("./types.js").LinkedList} LinkedList */
/** @typedef {import("./types.js").OfflineUserSummary} OfflineUserSummary */
/** @typedef {import("./types.js").ShowSummary} ShowSummary */
/** @typedef {import("./types.js").SubtitleRef} SubtitleRef */

export const state = {
  /* ==================== VIEW & LIBRARY ==================== */
  /** @type {"library" | "watch"} */
  view: "library",
  /** @type {ShowSummary[]} */
  shows: [],
  libraryQuery: "",
  librarySort: "recent",
  libraryMediaFilter: "all",
  /** @type {ShowSummary | null} */
  activeShow: null,
  /** @type {LinkedList | null} */
  linkedList: null,
  /** @type {EpisodeView | null} */
  currentEpisode: null,

  /* ==================== AUTH, USER & VAULT RAM STATE ==================== */
  authEnabled: false,
  e2eeEnabled: false,
  vaultUnlocked: false,
  /** @type {CryptoBundle | null} */
  cryptoBundle: null,
  needsSetup: false,
  signupEnabled: false,
  /** @type {OfflineUserSummary | null} */
  currentUser: null,
  /** @type {Map<string, any>} */
  vaultItemsById: new Map(),
  /** @type {Map<string, string>} */
  vaultPosterUrls: new Map(),
  /** @type {Map<string, string>} */
  vaultThumbUrls: new Map(),
  /** @type {Map<string, any>} */
  vaultStateByItem: new Map(),

  /* ==================== SEASON & EPISODE BROWSER ==================== */
  /** @type {EpisodeGroup[]} */
  episodeGroups: [],
  /** @type {string | null} */
  activeGroupKey: null,
  episodeQuery: "",
  reorderMode: false,

  /* ==================== PLAYBACK, CONTROLS & FOLDER BROWSER ==================== */
  lastSavedAt: 0,
  /** @type {string | null} */
  upNextDismissedFor: null,
  autoplayNext: true,
  /** @type {ReturnType<typeof setInterval> | null} */
  autoplayTimer: null,
  autoplayCountdown: 0,
  /** @type {string | null} */
  browseParent: null,
  /** @type {Array<{ name: string, path: string }>} */
  browseDirs: [],
  lastAddedParent: "",
  /** @type {number | null} */
  pendingSeekSec: null,
  autoPlayOnLoad: false,
  ffmpegAvailable: false,
  isSeeking: false,
  /** @type {ReturnType<typeof setTimeout> | null} */
  controlsHideTimer: null,
  /** @type {ReturnType<typeof setTimeout> | null} */
  clickToggleTimer: null,

  /* ==================== INTRO DETECTION ==================== */
  introScanToken: 0,
  introScanning: false,

  /* ==================== SUBTITLE, AUDIO TRACK & REMUX ==================== */
  tracksRequestToken: 0,
  /** @type {SubtitleRef[]} */
  subtitleTracks: [],
  activeSubtitleIndex: -1,
  /** @type {AudioTrackInfo[]} */
  audioTracks: [],
  activeAudioIndex: 0,
  needsRemuxHint: false,
  remuxMode: false,
  remuxOffsetSec: 0,
  /** @type {number | null} */
  pendingRemuxSeekSec: null,

  /* ==================== OFFLINE MODE & ACTIVE OBJECT URLS ==================== */
  offlineMode: false,
  /** @type {string | null} */
  activeOfflineObjectUrl: null,
  /** @type {string[]} */
  activeOfflineSubtitleUrls: [],

  /* ==================== MODAL TARGETS ==================== */
  /** @type {string | null} */
  pendingRenameShowId: null,
  /** @type {string | null} */
  pendingDeleteShowId: null,
};

/* ==================== MODE & PLAYBACK QUERIES ==================== */

/**
 * Determine the currently active data/playback mode.
 * @returns {ActiveMode}
 */
export function getActiveMode() {
  if (state.offlineMode) return "offline";
  if (state.e2eeEnabled) return "e2ee";
  return "local";
}

/**
 * Compute effective playback timestamp in seconds, accounting for remux seek offsets.
 * @param {HTMLVideoElement | { currentTime?: number } | null | undefined} video
 * @returns {number}
 */
export function getEffectiveTime(video) {
  const base = state.remuxMode ? state.remuxOffsetSec : 0;
  const raw = video && Number.isFinite(video.currentTime) ? video.currentTime : 0;
  return Math.max(0, base + raw);
}

/**
 * Compute effective media duration in seconds, falling back to episode metadata when remuxing.
 * @param {HTMLVideoElement | { duration?: number } | null | undefined} video
 * @returns {number}
 */
export function getEffectiveDuration(video) {
  const epDur = state.currentEpisode?.duration_sec || 0;
  const vDur = video && Number.isFinite(video.duration) && video.duration > 0 ? video.duration : 0;
  if (state.remuxMode) {
    if (epDur > 0) return epDur;
    return vDur > 0 ? state.remuxOffsetSec + vDur : 0;
  }
  return vDur > 0 ? vDur : epDur;
}

/* ==================== LINKED LIST & SHOW MUTATIONS ==================== */

/** @type {Map<string, EpisodeView>} */
const episodeById = new Map();

/**
 * Replace the library show summaries list.
 * @param {ShowSummary[] | null | undefined} shows
 * @returns {ShowSummary[]}
 */
export function setShowsList(shows) {
  state.shows = Array.isArray(shows) ? shows : [];
  return state.shows;
}

/**
 * Replace the active show and its linked episode list together.
 * @param {ShowSummary | null | undefined} show
 * @param {LinkedList | null | undefined} linkedList
 */
export function setActiveShowData(show, linkedList) {
  state.activeShow = show || null;
  setLinkedList(linkedList || null);
}

/**
 * Replace the active linked list, rebuild the O(1) episode lookup index, and group episodes by season/disc.
 * Null-safe: passing `null` or `undefined` clears the linked list and episode groups.
 * @param {LinkedList | null | undefined} linkedList
 */
export function setLinkedList(linkedList) {
  state.linkedList = linkedList || null;
  episodeById.clear();
  const episodes = Array.isArray(linkedList?.episodes) ? linkedList.episodes : [];
  for (const ep of episodes) {
    if (ep?.id) {
      episodeById.set(ep.id, ep);
    }
  }
  state.episodeGroups = buildEpisodeGroups(episodes);
}

/**
 * Look up an episode in the currently loaded show by ID in O(1) time.
 * @param {string | null | undefined} id
 * @returns {EpisodeView | null}
 */
export function getEpisodeById(id) {
  if (!id) return null;
  return episodeById.get(id) || null;
}

/**
 * Merge updated episode fields into the indexed episode and active `currentEpisode` reference,
 * preserving linked-list position metadata unless explicitly provided.
 * @param {Partial<EpisodeView> | null | undefined} updated
 * @returns {EpisodeView | null}
 */
export function updateEpisodeInState(updated) {
  if (!updated || !updated.id) return null;
  const existing = episodeById.get(updated.id);
  const target = existing || (state.currentEpisode?.id === updated.id ? state.currentEpisode : null);
  if (!target) return null;

  const preservedIndex = target.index;
  const prevId = updated.prev_id !== undefined ? updated.prev_id : target.prev_id;
  const nextId = updated.next_id !== undefined ? updated.next_id : target.next_id;

  Object.assign(target, updated, {
    index: preservedIndex,
    prev_id: prevId,
    next_id: nextId,
  });

  if (state.currentEpisode && state.currentEpisode.id === updated.id) {
    state.currentEpisode = target;
  }
  return target;
}

/* ==================== PLAYBACK & AUTH SESSION MUTATIONS ==================== */

/**
 * Reset all per-episode playback, track, and remux state fields in one place (used by `loadEpisode`).
 * @param {{
 *   episode?: EpisodeView | null,
 *   autoPlay?: boolean,
 *   pendingSeekSec?: number | null
 * }} [opts]
 */
export function resetEpisodePlaybackState({
  episode = null,
  autoPlay = false,
  pendingSeekSec = 0,
} = {}) {
  state.currentEpisode = episode;
  state.upNextDismissedFor = null;
  state.autoPlayOnLoad = Boolean(autoPlay);
  state.pendingSeekSec = pendingSeekSec;
  state.remuxMode = false;
  state.remuxOffsetSec = 0;
  state.pendingRemuxSeekSec = null;
  state.subtitleTracks = [];
  state.activeSubtitleIndex = -1;
  state.audioTracks = [];
  state.activeAudioIndex = 0;
  state.needsRemuxHint = false;
}

/**
 * Clear the active watch session, cancel any in-flight intro scan token, and reset episode lists.
 */
export function resetWatchSessionState() {
  state.activeShow = null;
  state.currentEpisode = null;
  state.introScanning = false;
  state.introScanToken += 1;
  state.activeGroupKey = null;
  setLinkedList(null);
}

/**
 * Apply an `/api/auth/status` response payload to auth/E2EE state fields.
 * @param {AuthStatusResponse | null | undefined} res
 */
export function applyAuthStatusState(res) {
  const data = res && typeof res === "object" ? res : {};
  state.authEnabled = Boolean(data.auth_enabled);
  state.e2eeEnabled = Boolean(data.e2ee_enabled);
  state.needsSetup = Boolean(data.needs_setup);
  state.signupEnabled = Boolean(data.signup_enabled);
  state.currentUser = data.user || null;
  state.cryptoBundle = state.e2eeEnabled ? sanitizeCryptoBundle(data.crypto_bundle) : null;
}

/**
 * Clear active authenticated session credentials and library items from memory.
 */
export function clearAuthSessionState() {
  state.vaultUnlocked = false;
  state.cryptoBundle = null;
  state.currentUser = null;
  state.shows = [];
}
