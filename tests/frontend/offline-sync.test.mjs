// Unit tests for static/js/types.js, static/js/offline-playback.js (mergeVaultUserStates),
// static/js/offline-export.js (fetchResilientCipherResponse), and static/js/offline-store.js.

import test from "node:test";
import assert from "node:assert/strict";

import {
  concatBytes,
  createMockCaches,
  createMockIndexedDB,
  createMockLocalStorage,
  ensureWebCrypto,
  readStreamAll,
} from "./helpers.mjs";

ensureWebCrypto();

const {
  createOfflineProfile,
  createVaultEpisodeMetadata,
  createVaultShowMetadata,
  sanitizeCryptoBundle,
} = await import("../../static/js/types.js");

const { mergeVaultUserStates } = await import("../../static/js/offline-playback.js");
const { fetchResilientCipherResponse } = await import("../../static/js/offline-export.js");
const {
  cacheKeyForMedia,
  clearOfflineProfile,
  deleteStoredMedia,
  getStoredOfflineProfile,
  saveOfflineProfile,
  savedRecords,
} = await import("../../static/js/offline-store.js");

// ---------------------------------------------------------------------------
// types.js canonical contracts
// ---------------------------------------------------------------------------

test("types.js: sanitizeCryptoBundle validates required fields and strips extras", () => {
  assert.equal(sanitizeCryptoBundle(null), null);
  assert.equal(sanitizeCryptoBundle({ kdf_salt: "abc" }), null);
  assert.equal(sanitizeCryptoBundle({ kdf_salt: "  ", encrypted_private_key: "xyz" }), null);

  const paramsObj = { m: 65536, t: 3, p: 1 };
  const clean = sanitizeCryptoBundle({
    kdf_salt: "salt123",
    kdf_params: paramsObj,
    pq_public_key: "pub456",
    encrypted_private_key: "enc789",
    secret_leak: "should-be-dropped",
  });
  assert.deepEqual(clean, {
    kdf_salt: "salt123",
    kdf_params: { m: 65536, t: 3, p: 1 },
    pq_public_key: "pub456",
    encrypted_private_key: "enc789",
  });
  // Object kdf_params should be shallow-cloned
  assert.notEqual(clean.kdf_params, paramsObj);

  // String kdf_params preserved
  const withStringParams = sanitizeCryptoBundle({
    kdf_salt: "s",
    kdf_params: '{"m":65536}',
    encrypted_private_key: "e",
  });
  assert.equal(withStringParams.kdf_params, '{"m":65536}');
  assert.equal(withStringParams.pq_public_key, "");
});

test("types.js: createOfflineProfile handles e2eeEnabled true/false and user normalization", () => {
  const bundle = {
    kdf_salt: "s1",
    kdf_params: { m: 65536, t: 3, p: 1 },
    pq_public_key: "pk1",
    encrypted_private_key: "epk1",
  };

  const e2eeProfile = createOfflineProfile({
    authEnabled: true,
    e2eeEnabled: true,
    user: { id: 42, username: "alice", role: "admin", extraField: "drop" },
    cryptoBundle: bundle,
  });
  assert.deepEqual(e2eeProfile, {
    authEnabled: true,
    e2eeEnabled: true,
    user: { id: "42", username: "alice", role: "admin" },
    cryptoBundle: bundle,
  });

  const plainProfile = createOfflineProfile({
    authEnabled: true,
    e2eeEnabled: false,
    user: { id: "u1", username: "bob", role: "user" },
    cryptoBundle: bundle,
  });
  assert.equal(plainProfile.e2eeEnabled, false);
  assert.equal(plainProfile.cryptoBundle, null);

  const anonProfile = createOfflineProfile({ user: { username: "missing-id" } });
  assert.equal(anonProfile.user, null);
});

test("types.js: createVaultEpisodeMetadata normalizes camelCase/snake_case and preserves chapters", () => {
  const ep = createVaultEpisodeMetadata({
    id: "ep-1",
    blobId: "blob-1",
    mimeType: "video/x-matroska",
    fileName: "Show.S01E01.mkv",
    relativePath: "Season 1/Show.S01E01.mkv",
    title: "Pilot",
    season: 1,
    episodeNumber: 1,
    disc: null,
    isExtra: false,
    displayCode: "S01E01",
    durationSec: 2710.5,
    fileSize: 987654321,
    chapters: [
      { startSec: 0, endSec: 45, title: "Cold Open" },
      { start_sec: 45, end_sec: 135, title: "Opening Credits" },
      { invalid: true },
    ],
    thumbBlobId: "thumb-1",
    storyboardBlobId: "sb-1",
    storyboardMeta: { cols: 10, rows: 6 },
    subtitles: [{ blobId: "sub-1", label: "English", lang: "en" }],
    introStartSec: 45,
    introEndSec: 135,
    introConfidence: 0.96,
    introSource: "chapters",
    outroStartSec: 2600,
    outroSource: "audio",
  });

  assert.equal(ep.id, "ep-1");
  assert.equal(ep.blob_id, "blob-1");
  assert.equal(ep.mime_type, "video/x-matroska");
  assert.equal(ep.filename, "Show.S01E01.mkv");
  assert.equal(ep.relative_path, "Season 1/Show.S01E01.mkv");
  assert.equal(ep.episode_number, 1);
  assert.equal(ep.display_code, "S01E01");
  assert.equal(ep.duration_sec, 2710.5);
  assert.equal(ep.file_size, 987654321);
  assert.deepEqual(ep.chapters, [
    { start_sec: 0, end_sec: 45, title: "Cold Open" },
    { start_sec: 45, end_sec: 135, title: "Opening Credits" },
  ]);
  assert.equal(ep.thumb_blob_id, "thumb-1");
  assert.equal(ep.storyboard_blob_id, "sb-1");
  assert.deepEqual(ep.storyboard_meta, { cols: 10, rows: 6 });
  assert.deepEqual(ep.subtitles, [{ index: 0, label: "English", lang: "en", blob_id: "sub-1" }]);
  assert.equal(ep.intro_start_sec, 45);
  assert.equal(ep.intro_end_sec, 135);
  assert.equal(ep.outro_start_sec, 2600);
});

test("types.js: createVaultShowMetadata normalizes show fields and nested episodes", () => {
  const show = createVaultShowMetadata({
    title: "Arrival",
    mediaType: "movie",
    manualOrder: true,
    posterBlobId: "p-1",
    posterMime: "image/webp",
    introScannedAt: "2026-01-01T00:00:00Z",
    episodes: [{ id: "m1", fileName: "Arrival.mp4", durationSec: 6960 }],
  });
  assert.equal(show.version, 1);
  assert.equal(show.name, "Arrival");
  assert.equal(show.media_type, "movie");
  assert.equal(show.manual_order, true);
  assert.equal(show.poster_blob_id, "p-1");
  assert.equal(show.poster_mime, "image/webp");
  assert.equal(show.episodes.length, 1);
  assert.equal(show.episodes[0].filename, "Arrival.mp4");
  assert.equal(show.episodes[0].duration_sec, 6960);

  const fallback = createVaultShowMetadata({});
  assert.equal(fallback.name, "Untitled Media");
  assert.equal(fallback.media_type, "tv");
  assert.deepEqual(fallback.episodes, []);
});

// ---------------------------------------------------------------------------
// offline-playback.js: mergeVaultUserStates
// ---------------------------------------------------------------------------

test("offline-playback: mergeVaultUserStates resolves per-episode timestamps, preserves non-conflicting episodes, and tracks intros & last_watched_at", () => {
  const serverState = {
    version: 1,
    current_episode_id: "ep1",
    last_watched_at: "2026-05-01T10:00:00.000Z",
    episodes: {
      // Newer on server
      ep1: {
        position_sec: 800,
        duration_sec: 2400,
        watched: false,
        updated_at: "2026-05-01T10:00:00.000Z",
      },
      // Older on server; server had manual intro, local cleared it later
      ep2: {
        position_sec: 120,
        duration_sec: 2400,
        watched: false,
        intro_start_sec: 30,
        intro_end_sec: 110,
        intro_source: "manual",
        updated_at: "2026-05-01T08:00:00.000Z",
      },
      // Server cleared intro earlier; local set manual intro later
      ep3: {
        position_sec: 50,
        intro_cleared: true,
        updated_at: "2026-05-01T07:00:00.000Z",
      },
      // Only on server -> MUST be preserved
      epServerOnly: {
        position_sec: 2300,
        watched: true,
        updated_at: "2026-04-30T12:00:00.000Z",
      },
    },
  };

  const localState = {
    version: 1,
    current_episode_id: "ep2",
    last_watched_at: "2026-05-01T12:00:00.000Z",
    episodes: {
      // Older locally -> server should win
      ep1: {
        position_sec: 300,
        duration_sec: 2400,
        watched: false,
        updated_at: "2026-05-01T09:00:00.000Z",
      },
      // Newer locally with intro_cleared -> must strip older manual intro fields
      ep2: {
        position_sec: 1800,
        watched: true,
        intro_cleared: true,
        updated_at: "2026-05-01T12:00:00.000Z",
      },
      // Newer locally with manual intro -> must drop older intro_cleared
      ep3: {
        position_sec: 500,
        intro_start_sec: 20,
        intro_end_sec: 95,
        intro_source: "manual",
        updated_at: "2026-05-01T11:00:00.000Z",
      },
      // Only locally -> MUST be preserved
      epLocalOnly: {
        position_sec: 420,
        watched: false,
        updated_at: "2026-05-01T11:30:00.000Z",
      },
    },
  };

  const merged = mergeVaultUserStates(serverState, localState);

  // Newer last_watched_at (local) wins current_episode_id
  assert.equal(merged.current_episode_id, "ep2");
  assert.equal(merged.last_watched_at, "2026-05-01T12:00:00.000Z");

  // ep1: server was newer
  assert.equal(merged.episodes.ep1.position_sec, 800);

  // ep2: local was newer and cleared intro
  assert.equal(merged.episodes.ep2.position_sec, 1800);
  assert.equal(merged.episodes.ep2.watched, true);
  assert.equal(merged.episodes.ep2.intro_cleared, true);
  assert.equal(merged.episodes.ep2.intro_start_sec, undefined);
  assert.equal(merged.episodes.ep2.intro_end_sec, undefined);
  assert.equal(merged.episodes.ep2.intro_source, undefined);

  // ep3: local was newer with manual intro -> intro_cleared removed
  assert.equal(merged.episodes.ep3.intro_start_sec, 20);
  assert.equal(merged.episodes.ep3.intro_end_sec, 95);
  assert.equal(merged.episodes.ep3.intro_cleared, undefined);

  // Non-conflicting episodes from both sides preserved
  assert.equal(merged.episodes.epServerOnly.watched, true);
  assert.equal(merged.episodes.epLocalOnly.position_sec, 420);

  // Reverse direction: base newer last_watched_at selects base current_episode_id
  const reverse = mergeVaultUserStates(
    {
      current_episode_id: "epA",
      last_watched_at: "2026-06-01T00:00:00Z",
      episodes: {},
    },
    {
      current_episode_id: "epB",
      last_watched_at: "2026-05-01T00:00:00Z",
      episodes: {},
    },
  );
  assert.equal(reverse.current_episode_id, "epA");
  assert.equal(reverse.last_watched_at, "2026-06-01T00:00:00Z");
});

// ---------------------------------------------------------------------------
// offline-export.js: fetchResilientCipherResponse
// ---------------------------------------------------------------------------

test("offline-export: fetchResilientCipherResponse retries 503 & network errors on 4 MiB Range chunks", async () => {
  const CHUNK = 4 * 1024 * 1024;
  const totalBytes = CHUNK + 1024; // 2 Range chunks
  const expected = new Uint8Array(totalBytes);
  for (let i = 0; i < totalBytes; i += 4096) {
    expected[i] = (i / 4096) & 0xff;
  }
  expected[totalBytes - 1] = 0xab;

  const origFetch = globalThis.fetch;
  const origSetTimeout = globalThis.setTimeout;
  const calls = [];
  let chunk0Attempts = 0;
  let chunk1Attempts = 0;

  // Compress backoff waits to 0ms so test executes in milliseconds while exercising retry timers
  globalThis.setTimeout = (fn, _ms, ...args) => origSetTimeout(fn, 0, ...args);
  globalThis.fetch = async (url, init = {}) => {
    const range = init.headers?.Range || "";
    calls.push({ url: String(url), range });
    const m = range.match(/^bytes=(\d+)-(\d+)$/);
    assert.ok(m, `Unexpected Range header: ${range}`);
    const start = Number(m[1]);
    const end = Number(m[2]);

    if (start === 0) {
      chunk0Attempts += 1;
      if (chunk0Attempts === 1) {
        return new Response("Service Unavailable", { status: 503 });
      }
    } else {
      chunk1Attempts += 1;
      if (chunk1Attempts === 1) {
        throw new TypeError("Simulated transient network drop");
      }
    }

    return new Response(expected.subarray(start, end + 1), {
      status: 206,
      headers: { "Content-Range": `bytes ${start}-${end}/${totalBytes}` },
    });
  };

  try {
    const res = await fetchResilientCipherResponse("blob-resilient", totalBytes);
    assert.equal(res.status, 200);
    const actual = await readStreamAll(res.body);
    assert.equal(actual.byteLength, totalBytes);
    assert.deepEqual(actual, expected);
    assert.equal(chunk0Attempts, 2);
    assert.equal(chunk1Attempts, 2);
    assert.equal(calls.length, 4);
  } finally {
    globalThis.fetch = origFetch;
    globalThis.setTimeout = origSetTimeout;
  }
});

test("offline-export: fetchResilientCipherResponse handles 200 fallback when proxy ignores Range at offset 0", async () => {
  const totalBytes = 4 * 1024 * 1024 + 512;
  const partA = new Uint8Array(1024).fill(0x11);
  const partB = new Uint8Array(totalBytes - 1024).fill(0x22);
  const expected = concatBytes(partA, partB);

  const origFetch = globalThis.fetch;
  let fetchCount = 0;
  globalThis.fetch = async () => {
    fetchCount += 1;
    let sent = 0;
    const body = new ReadableStream({
      pull(controller) {
        if (sent === 0) {
          sent = 1;
          controller.enqueue(partA);
        } else if (sent === 1) {
          sent = 2;
          controller.enqueue(partB);
        } else {
          controller.close();
        }
      },
    });
    return new Response(body, { status: 200 });
  };

  try {
    const res = await fetchResilientCipherResponse("blob-200", totalBytes);
    const actual = await readStreamAll(res.body);
    assert.equal(fetchCount, 1);
    assert.equal(actual.byteLength, totalBytes);
    assert.deepEqual(actual.subarray(0, 1024), partA);
    assert.deepEqual(actual.subarray(1024), partB);
    assert.deepEqual(actual, expected);
  } finally {
    globalThis.fetch = origFetch;
  }
});

test("offline-export: fetchResilientCipherResponse aborts cleanly on AbortSignal", async () => {
  const totalBytes = 4 * 1024 * 1024 + 256;
  const origFetch = globalThis.fetch;

  const controller = new AbortController();
  globalThis.fetch = async (_url, init = {}) => {
    return new Promise((_resolve, reject) => {
      const onAbort = () => reject(new DOMException("Aborted", "AbortError"));
      if (init.signal?.aborted) {
        onAbort();
        return;
      }
      init.signal?.addEventListener("abort", onAbort, { once: true });
    });
  };

  try {
    const res = await fetchResilientCipherResponse("blob-abort", totalBytes, controller.signal);
    const readPromise = readStreamAll(res.body);
    controller.abort();
    await assert.rejects(readPromise, (err) => err?.name === "AbortError");
  } finally {
    globalThis.fetch = origFetch;
  }
});

// ---------------------------------------------------------------------------
// offline-store.js: saveOfflineProfile / getStoredOfflineProfile & deleteStoredMedia
// ---------------------------------------------------------------------------

test("offline-store: saveOfflineProfile / getStoredOfflineProfile persists & restores cryptoBundle", () => {
  const origLS = globalThis.localStorage;
  globalThis.localStorage = createMockLocalStorage();

  try {
    const bundle = {
      kdf_salt: "salt-xyz",
      kdf_params: { m: 65536, t: 3, p: 1 },
      pq_public_key: "pq-pub",
      encrypted_private_key: "enc-priv",
      ignored: "extra",
    };
    saveOfflineProfile(true, { id: "u7", username: "dana", role: "user" }, true, bundle);

    const restored = getStoredOfflineProfile();
    assert.deepEqual(restored, {
      authEnabled: true,
      e2eeEnabled: true,
      user: { id: "u7", username: "dana", role: "user" },
      cryptoBundle: {
        kdf_salt: "salt-xyz",
        kdf_params: { m: 65536, t: 3, p: 1 },
        pq_public_key: "pq-pub",
        encrypted_private_key: "enc-priv",
      },
    });

    // Non-E2EE clears bundle
    saveOfflineProfile(false, null, false, bundle);
    const localProfile = getStoredOfflineProfile();
    assert.equal(localProfile.e2eeEnabled, false);
    assert.equal(localProfile.cryptoBundle, null);

    clearOfflineProfile();
    assert.equal(getStoredOfflineProfile(), null);
  } finally {
    if (origLS === undefined) delete globalThis.localStorage;
    else globalThis.localStorage = origLS;
  }
});

test("offline-store: deleteStoredMedia keeps shared posterBlobId when sibling remains and deletes it when excludeIds covers siblings", async () => {
  const origCaches = globalThis.caches;
  const origIDB = globalThis.indexedDB;
  const mockCaches = createMockCaches();
  const mockIdb = createMockIndexedDB({
    "notflix-offline-v1": {
      episodes: [],
      media: [
        ["blob-ep1", { id: "blob-ep1", blob: new Blob(["1"]) }],
        ["blob-ep2", { id: "blob-ep2", blob: new Blob(["2"]) }],
        ["sub-ep1", { id: "sub-ep1", blob: new Blob(["s1"]) }],
        ["poster-shared", { id: "poster-shared", blob: new Blob(["p"]) }],
      ],
      pendingProgress: [],
    },
  });

  globalThis.caches = mockCaches;
  globalThis.indexedDB = mockIdb;

  const ep1 = {
    id: "ep1",
    showId: "show1",
    isE2ee: true,
    blobId: "blob-ep1",
    posterBlobId: "poster-shared",
    auxBlobIds: ["sub-ep1"],
  };
  const ep2 = {
    id: "ep2",
    showId: "show1",
    isE2ee: true,
    blobId: "blob-ep2",
    posterBlobId: "poster-shared",
    auxBlobIds: [],
  };

  savedRecords.clear();
  savedRecords.set("ep1", ep1);
  savedRecords.set("ep2", ep2);

  try {
    // Seed cache entries
    const cache = await mockCaches.open("notflix-offline-media-v1");
    for (const id of ["blob-ep1", "blob-ep2", "sub-ep1", "poster-shared"]) {
      await cache.put(cacheKeyForMedia(id), new Response(id));
    }

    // Case 1: Delete ep1 while ep2 still remains -> poster-shared MUST survive!
    await deleteStoredMedia(ep1);
    const deletedKeys1 = mockCaches.stats.deleteCalls.map((d) => d.key);
    assert.ok(deletedKeys1.includes(cacheKeyForMedia("blob-ep1")));
    assert.ok(deletedKeys1.includes(cacheKeyForMedia("sub-ep1")));
    assert.equal(
      deletedKeys1.includes(cacheKeyForMedia("poster-shared")),
      false,
      "Shared poster must NOT be deleted while sibling ep2 remains",
    );

    // Case 2: Delete ep1 with excludeIds containing both ep1 and ep2 -> poster-shared MUST be cleaned up!
    mockCaches.stats.deleteCalls.length = 0;
    await deleteStoredMedia(ep1, { excludeIds: new Set(["ep1", "ep2"]) });
    const deletedKeys2 = mockCaches.stats.deleteCalls.map((d) => d.key);
    assert.ok(deletedKeys2.includes(cacheKeyForMedia("blob-ep1")));
    assert.ok(deletedKeys2.includes(cacheKeyForMedia("sub-ep1")));
    assert.ok(
      deletedKeys2.includes(cacheKeyForMedia("poster-shared")),
      "Shared poster MUST be deleted when all sibling episodes are excluded",
    );
  } finally {
    savedRecords.clear();
    if (origCaches === undefined) delete globalThis.caches;
    else globalThis.caches = origCaches;
    if (origIDB === undefined) delete globalThis.indexedDB;
    else globalThis.indexedDB = origIDB;
  }
});
