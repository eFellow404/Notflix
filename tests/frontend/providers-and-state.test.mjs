// Unit tests for static/js/state.js, static/js/provider*.js,
// static/js/vault-models.js, static/js/seasons.js, and static/js/utils.js.

import test from "node:test";
import assert from "node:assert/strict";

import { ensureWebCrypto } from "./helpers.mjs";

ensureWebCrypto();

const {
  applyAuthStatusState,
  clearAuthSessionState,
  getActiveMode,
  getEffectiveDuration,
  getEffectiveTime,
  getEpisodeById,
  resetEpisodePlaybackState,
  resetWatchSessionState,
  setActiveShowData,
  setLinkedList,
  setShowsList,
  state,
  updateEpisodeInState,
} = await import("../../static/js/state.js");

const {
  e2eeProvider,
  getMediaProvider,
  getProviderCapabilities,
  localProvider,
  offlineProvider,
} = await import("../../static/js/provider.js");

const {
  buildEpisodesForEntry,
  buildVaultShowSummary,
  mergeEpisodeWithState,
  resolveCurrentEpisodeForList,
  sortShowSummaries,
} = await import("../../static/js/vault-models.js");

const {
  buildEpisodeGroups,
  compactEpisodeBadge,
  findGroupKeyForEpisode,
} = await import("../../static/js/seasons.js");

const {
  computeProgressPercent,
  formatTime,
  hasValidIntro,
  hasValidOutro,
  parseTimeInput,
} = await import("../../static/js/utils.js");

function resetGlobalState() {
  state.offlineMode = false;
  state.e2eeEnabled = false;
  state.authEnabled = false;
  state.ffmpegAvailable = false;
  state.vaultUnlocked = false;
  state.cryptoBundle = null;
  state.currentUser = null;
  state.shows = [];
  state.vaultItemsById.clear();
  state.vaultPosterUrls.clear();
  state.vaultThumbUrls.clear();
  state.vaultStateByItem.clear();
  resetWatchSessionState();
  resetEpisodePlaybackState();
}

// ---------------------------------------------------------------------------
// state.js
// ---------------------------------------------------------------------------

test("state.js: getActiveMode switches between local, e2ee, and offline", () => {
  resetGlobalState();
  assert.equal(getActiveMode(), "local");

  state.e2eeEnabled = true;
  assert.equal(getActiveMode(), "e2ee");

  state.offlineMode = true;
  assert.equal(getActiveMode(), "offline");

  state.e2eeEnabled = false;
  assert.equal(getActiveMode(), "offline");
  resetGlobalState();
});

test("state.js: setShowsList, setActiveShowData, setLinkedList, getEpisodeById, updateEpisodeInState", () => {
  resetGlobalState();

  assert.deepEqual(setShowsList(null), []);
  setShowsList([{ id: "s1", name: "Andor" }]);
  assert.equal(state.shows.length, 1);

  const ep1 = {
    id: "e1",
    show_id: "s1",
    season: 1,
    episode_number: 1,
    display_code: "S01E01",
    title: "Kassa",
    position_sec: 10,
    prev_id: null,
    next_id: "e2",
    index: 0,
  };
  const ep2 = {
    id: "e2",
    show_id: "s1",
    season: 1,
    episode_number: 2,
    display_code: "S01E02",
    title: "That Would Be Me",
    position_sec: 0,
    prev_id: "e1",
    next_id: null,
    index: 1,
  };
  const linkedList = { head_id: "e1", tail_id: "e2", current_id: "e1", episodes: [ep1, ep2] };

  setActiveShowData({ id: "s1", name: "Andor" }, linkedList);
  assert.equal(state.activeShow.id, "s1");
  assert.equal(state.episodeGroups.length, 1);
  assert.equal(getEpisodeById("e1"), ep1);
  assert.equal(getEpisodeById("e2"), ep2);
  assert.equal(getEpisodeById("missing"), null);

  state.currentEpisode = ep1;
  const updated = updateEpisodeInState({ id: "e1", position_sec: 450, watched: false });
  assert.equal(updated, ep1);
  assert.equal(ep1.position_sec, 450);
  assert.equal(ep1.index, 0);
  assert.equal(ep1.prev_id, null);
  assert.equal(ep1.next_id, "e2");
  assert.equal(state.currentEpisode, ep1);
  assert.equal(updateEpisodeInState({ id: "unknown", position_sec: 1 }), null);

  // Passing null clears linkedList, episodeById, and episodeGroups cleanly
  setLinkedList(null);
  assert.equal(state.linkedList, null);
  assert.deepEqual(state.episodeGroups, []);
  assert.equal(getEpisodeById("e1"), null);

  resetGlobalState();
});

test("state.js: resetEpisodePlaybackState, resetWatchSessionState, auth state, and effective time/duration", () => {
  resetGlobalState();

  const ep = { id: "e1", duration_sec: 2700 };
  state.remuxMode = true;
  state.remuxOffsetSec = 300;
  state.subtitleTracks = [{ index: 0, label: "English", lang: "en" }];
  state.needsRemuxHint = true;
  state.upNextDismissedFor = "e1";

  // Effective time/duration in remux mode
  state.currentEpisode = ep;
  assert.equal(getEffectiveTime({ currentTime: 45 }), 345);
  assert.equal(getEffectiveDuration({ duration: 100 }), 2700);
  state.currentEpisode = { id: "e1", duration_sec: 0 };
  assert.equal(getEffectiveDuration({ duration: 100 }), 400);

  // Normal mode
  resetEpisodePlaybackState({ episode: ep, autoPlay: true, pendingSeekSec: 120 });
  assert.equal(state.currentEpisode, ep);
  assert.equal(state.autoPlayOnLoad, true);
  assert.equal(state.pendingSeekSec, 120);
  assert.equal(state.remuxMode, false);
  assert.equal(state.remuxOffsetSec, 0);
  assert.deepEqual(state.subtitleTracks, []);
  assert.equal(state.upNextDismissedFor, null);
  assert.equal(getEffectiveTime({ currentTime: 45 }), 45);
  assert.equal(getEffectiveDuration({ duration: 2690 }), 2690);
  assert.equal(getEffectiveDuration({ duration: NaN }), 2700);

  // resetWatchSessionState increments introScanToken
  const prevToken = state.introScanToken;
  state.activeShow = { id: "s1" };
  state.introScanning = true;
  state.activeGroupKey = "season:1";
  resetWatchSessionState();
  assert.equal(state.activeShow, null);
  assert.equal(state.currentEpisode, null);
  assert.equal(state.introScanning, false);
  assert.equal(state.activeGroupKey, null);
  assert.equal(state.introScanToken, prevToken + 1);

  // Auth status & clear
  applyAuthStatusState({
    auth_enabled: true,
    e2ee_enabled: true,
    needs_setup: false,
    signup_enabled: true,
    user: { id: "u1", username: "alice", role: "admin" },
    crypto_bundle: {
      kdf_salt: "salt",
      kdf_params: { m: 65536, t: 3, p: 1 },
      pq_public_key: "pk",
      encrypted_private_key: "epk",
    },
  });
  assert.equal(state.authEnabled, true);
  assert.equal(state.e2eeEnabled, true);
  assert.equal(state.currentUser.username, "alice");
  assert.equal(state.cryptoBundle.kdf_salt, "salt");

  state.vaultUnlocked = true;
  state.shows = [{ id: "x" }];
  clearAuthSessionState();
  assert.equal(state.vaultUnlocked, false);
  assert.equal(state.cryptoBundle, null);
  assert.equal(state.currentUser, null);
  assert.deepEqual(state.shows, []);

  resetGlobalState();
});

// ---------------------------------------------------------------------------
// provider.js & provider-{local,e2ee,offline}.js
// ---------------------------------------------------------------------------

test("providers: getMediaProvider switches dynamically and all 3 providers share identical contract", () => {
  resetGlobalState();

  assert.equal(getMediaProvider(), localProvider);
  assert.equal(getProviderCapabilities(), localProvider.capabilities);

  state.e2eeEnabled = true;
  assert.equal(getMediaProvider(), e2eeProvider);
  assert.equal(getProviderCapabilities(), e2eeProvider.capabilities);

  state.offlineMode = true;
  assert.equal(getMediaProvider(), offlineProvider);
  assert.equal(getProviderCapabilities(), offlineProvider.capabilities);

  // Identical top-level keys across all 3 providers
  const localKeys = Object.keys(localProvider).sort();
  const e2eeKeys = Object.keys(e2eeProvider).sort();
  const offlineKeys = Object.keys(offlineProvider).sort();
  assert.deepEqual(e2eeKeys, localKeys);
  assert.deepEqual(offlineKeys, localKeys);

  // Identical capability keys across all 3 providers
  const localCapKeys = Object.keys(localProvider.capabilities).sort();
  const e2eeCapKeys = Object.keys(e2eeProvider.capabilities).sort();
  const offlineCapKeys = Object.keys(offlineProvider.capabilities).sort();
  assert.deepEqual(e2eeCapKeys, localCapKeys);
  assert.deepEqual(offlineCapKeys, localCapKeys);

  // Capability values accurately reflect each mode
  state.authEnabled = false;
  state.ffmpegAvailable = true;
  assert.equal(localProvider.capabilities.canUpload, false);
  assert.equal(localProvider.capabilities.canRescanFolder, true);
  assert.equal(localProvider.capabilities.canManageShows, true);
  assert.equal(localProvider.capabilities.canSaveOffline, true);
  assert.equal(localProvider.capabilities.canServerRemux, true);
  assert.equal(localProvider.capabilities.canUseServerPreview, true);
  assert.equal(localProvider.capabilities.usesVaultAuth, false);

  state.authEnabled = true;
  state.ffmpegAvailable = false;
  assert.equal(localProvider.capabilities.canUpload, true);
  assert.equal(localProvider.capabilities.canServerRemux, false);

  assert.equal(e2eeProvider.capabilities.canUpload, true);
  assert.equal(e2eeProvider.capabilities.canRescanFolder, false);
  assert.equal(e2eeProvider.capabilities.canManageShows, true);
  assert.equal(e2eeProvider.capabilities.canSaveOffline, true);
  assert.equal(e2eeProvider.capabilities.canServerRemux, false);
  assert.equal(e2eeProvider.capabilities.canUseServerPreview, false);
  assert.equal(e2eeProvider.capabilities.usesVaultAuth, true);

  for (const capKey of offlineCapKeys) {
    assert.equal(
      offlineProvider.capabilities[capKey],
      false,
      `Expected offline capability ${capKey} to be false`,
    );
  }

  resetGlobalState();
});

test("offlineProvider: rejects mutating operations cleanly and navigates linkedList locally without network", async () => {
  resetGlobalState();
  const origFetch = globalThis.fetch;
  let fetchCalled = 0;
  globalThis.fetch = async () => {
    fetchCalled += 1;
    throw new Error("Unexpected network fetch in offlineProvider");
  };

  try {
    await assert.rejects(() => offlineProvider.updateShow("s1", { name: "X" }), /Offline Mode/);
    await assert.rejects(() => offlineProvider.deleteShow("s1"), /Offline Mode/);
    await assert.rejects(() => offlineProvider.rescanShow("s1"), /Offline Mode/);
    await assert.rejects(() => offlineProvider.reorderEpisode("s1", "e1", 0), /Offline Mode/);
    await assert.rejects(() => offlineProvider.resetSmartOrder("s1"), /Offline Mode/);
    await assert.rejects(
      () => offlineProvider.saveManualIntro("s1", { id: "e1" }, { startSec: 10, endSec: 60 }),
      /Offline Mode/,
    );
    await assert.rejects(() => offlineProvider.exportWatchHistory(), /Offline Mode/);
    await assert.rejects(() => offlineProvider.importWatchHistory({}), /Offline Mode/);

    const ep1 = { id: "e1", prev_id: null, next_id: "e2", title: "One" };
    const ep2 = { id: "e2", prev_id: "e1", next_id: null, title: "Two" };
    setLinkedList({ head_id: "e1", tail_id: "e2", current_id: "e1", episodes: [ep1, ep2] });
    state.currentEpisode = ep1;

    const nextRes = await offlineProvider.stepEpisode("s1", "next");
    assert.equal(nextRes.episode, ep2);
    assert.equal(state.linkedList.current_id, "e2");

    state.currentEpisode = ep2;
    const endRes = await offlineProvider.stepEpisode("s1", "next");
    assert.equal(endRes.episode, null);

    const prevRes = await offlineProvider.stepEpisode("s1", "prev");
    assert.equal(prevRes.episode, ep1);
    assert.equal(state.linkedList.current_id, "e1");

    const selRes = await offlineProvider.selectEpisode("s1", "e2");
    assert.equal(selRes.episode, ep2);
    assert.equal(state.linkedList.current_id, "e2");

    assert.equal(fetchCalled, 0);
  } finally {
    globalThis.fetch = origFetch;
    resetGlobalState();
  }
});

// ---------------------------------------------------------------------------
// vault-models.js
// ---------------------------------------------------------------------------

test("vault-models: mergeEpisodeWithState, buildEpisodesForEntry, resolveCurrentEpisodeForList, buildVaultShowSummary, sortShowSummaries", () => {
  resetGlobalState();

  const metaEp1 = {
    id: "ep1",
    filename: "S01E01.mp4",
    title: "Ep 1",
    duration_sec: 1000,
    intro_start_sec: 30,
    intro_end_sec: 90,
    intro_source: "audio",
  };
  const metaEp2 = {
    id: "ep2",
    filename: "S01E02.mp4",
    title: "Ep 2",
    duration_sec: 1200,
    intro_start_sec: 25,
    intro_end_sec: 85,
    intro_source: "audio",
  };

  // Manual override
  const overridden = mergeEpisodeWithState("show1", metaEp1, {
    position_sec: 250,
    watched: false,
    intro_start_sec: 10,
    intro_end_sec: 70,
  });
  assert.equal(overridden.intro_start_sec, 10);
  assert.equal(overridden.intro_end_sec, 70);
  assert.equal(overridden.intro_source, "manual");
  assert.equal(overridden.progress_percent, 25);

  // intro_cleared hides metadata intro
  const cleared = mergeEpisodeWithState("show1", metaEp1, {
    intro_cleared: true,
    watched: true,
  });
  assert.equal(cleared.intro_start_sec, null);
  assert.equal(cleared.intro_end_sec, null);
  assert.equal(cleared.intro_source, "manual");
  assert.equal(cleared.progress_percent, 100);

  // Entry builder & show summary
  state.vaultStateByItem.set("show1", {
    version: 1,
    current_episode_id: "ep2",
    last_watched_at: "2026-06-10T12:00:00Z",
    episodes: {
      ep1: { watched: true, position_sec: 1000 },
      ep2: { watched: false, position_sec: 300 },
    },
  });

  const entry = {
    item: { id: "show1", visibility: "shared", can_manage: true },
    metadata: {
      name: "Severance",
      media_type: "tv",
      poster_blob_id: "poster-1",
      episodes: [metaEp1, metaEp2],
    },
  };

  const builtEps = buildEpisodesForEntry(entry);
  assert.equal(builtEps.length, 2);
  assert.equal(builtEps[0].prev_id, null);
  assert.equal(builtEps[0].next_id, "ep2");
  assert.equal(builtEps[1].prev_id, "ep1");
  assert.equal(builtEps[1].next_id, null);

  assert.equal(resolveCurrentEpisodeForList(builtEps, { current_episode_id: "ep2" }).id, "ep2");
  assert.equal(resolveCurrentEpisodeForList(builtEps, null).id, "ep2"); // first unwatched
  assert.equal(resolveCurrentEpisodeForList([], null), null);

  const summary = buildVaultShowSummary(entry);
  assert.equal(summary.episode_count, 2);
  assert.equal(summary.watched_count, 1);
  assert.equal(summary.has_poster, true);
  assert.equal(summary.current_episode.id, "ep2");

  const sorted = sortShowSummaries([
    { name: "Zeta", last_watched_at: null },
    { name: "alpha", last_watched_at: null },
    { name: "Beta", last_watched_at: "2026-01-01T00:00:00Z" },
    { name: "Gamma", last_watched_at: "2026-06-01T00:00:00Z" },
  ]);
  assert.deepEqual(
    sorted.map((s) => s.name),
    ["Gamma", "Beta", "alpha", "Zeta"],
  );

  resetGlobalState();
});

// ---------------------------------------------------------------------------
// seasons.js & utils.js
// ---------------------------------------------------------------------------

test("seasons.js: buildEpisodeGroups, compactEpisodeBadge, findGroupKeyForEpisode", () => {
  const episodes = [
    { id: "s0", season: 0, episode_number: 1, disc: null, is_extra: false, display_code: "S00E01" },
    { id: "s1d1", season: 1, episode_number: 1, disc: 1, is_extra: false, display_code: "S01E01" },
    { id: "s1d2", season: 1, episode_number: 2, disc: 2, is_extra: false, display_code: "S01E02" },
    { id: "unassigned", season: null, episode_number: null, disc: null, is_extra: false, display_code: "EP" },
    { id: "ext1", season: null, episode_number: null, disc: null, is_extra: true, display_code: "EXTRA" },
  ];

  const groups = buildEpisodeGroups(episodes);
  assert.deepEqual(
    groups.map((g) => ({ key: g.key, label: g.label, showDiscDividers: g.showDiscDividers })),
    [
      { key: "season:0", label: "Specials", showDiscDividers: false },
      { key: "season:1", label: "Season 1", showDiscDividers: true },
      { key: "other", label: "Other Episodes", showDiscDividers: false },
      { key: "extras", label: "Extras", showDiscDividers: false },
    ],
  );

  assert.equal(findGroupKeyForEpisode(groups, "s1d2"), "season:1");
  assert.equal(findGroupKeyForEpisode(groups, "ext1"), "extras");
  assert.equal(findGroupKeyForEpisode(groups, "missing"), "season:0");
  assert.equal(findGroupKeyForEpisode([], "x"), null);

  assert.equal(compactEpisodeBadge(episodes[1], "season", false), "E01");
  assert.equal(compactEpisodeBadge(episodes[1], "season", true), "S01E01");
  assert.equal(compactEpisodeBadge(episodes[1], "disc", false), "T01");
  assert.equal(compactEpisodeBadge(episodes[4], "extras", false), "EXTRA");

  // Disc-only grouping when no season numbers exist
  const discGroups = buildEpisodeGroups([
    { id: "d2", season: null, disc: 2, episode_number: 1, is_extra: false, display_code: "D2T01" },
    { id: "d1", season: null, disc: 1, episode_number: 1, is_extra: false, display_code: "D1T01" },
  ]);
  assert.deepEqual(
    discGroups.map((g) => g.key),
    ["disc:1", "disc:2"],
  );
});

test("utils.js: formatTime, parseTimeInput, computeProgressPercent, hasValidIntro, hasValidOutro", () => {
  assert.equal(formatTime(0), "0:00");
  assert.equal(formatTime(65), "1:05");
  assert.equal(formatTime(3723.9), "1:02:03");
  assert.equal(formatTime(-5), "0:00");
  assert.equal(formatTime(NaN), "0:00");

  assert.equal(parseTimeInput("95"), 95);
  assert.equal(parseTimeInput("90.5"), 90.5);
  assert.equal(parseTimeInput("1:35"), 95);
  assert.equal(parseTimeInput("1:02:03"), 3723);
  assert.equal(parseTimeInput(""), null);
  assert.equal(parseTimeInput("1:2:3:4"), null);
  assert.equal(parseTimeInput("abc"), null);

  assert.equal(computeProgressPercent(0, 1000, true), 100);
  assert.equal(computeProgressPercent(333, 1000, false), 33.3);
  assert.equal(computeProgressPercent(1200, 1000, false), 100);
  assert.equal(computeProgressPercent(50, 0, false), 0);

  assert.equal(hasValidIntro({ intro_start_sec: 10, intro_end_sec: 85 }), true);
  assert.equal(hasValidIntro({ intro_start_sec: 10, intro_end_sec: 10.5 }), false);
  assert.equal(hasValidIntro({ intro_start_sec: null, intro_end_sec: 85 }), false);

  assert.equal(hasValidOutro({ outro_start_sec: 2200, duration_sec: 2400 }), true);
  assert.equal(hasValidOutro({ outro_start_sec: 25, duration_sec: 2400 }), false);
  assert.equal(hasValidOutro({ outro_start_sec: 2399, duration_sec: 2400 }), false);
  assert.equal(hasValidOutro({ outro_start_sec: null, duration_sec: 2400 }), false);
});
