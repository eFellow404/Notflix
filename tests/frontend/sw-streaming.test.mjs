// Unit tests for static/sw.js E2EE NFV1 streaming, idle key recovery, backpressure,
// cache lookup coalescing, IndexedDB fallback, 416 handling, and key clearing.

import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";

import {
  MockMessageChannel,
  STATIC_DIR,
  createMockCaches,
  createMockIndexedDB,
  ensureWebCrypto,
} from "./helpers.mjs";

const cryptoImpl = ensureWebCrypto();

const { randomUuid } = await import("../../static/js/crypto-wasm.js");
const { deriveBlobKey, encryptBlobNfv1 } = await import("../../static/js/crypto-nfv1.js");

const SW_SOURCE = fs.readFileSync(path.join(STATIC_DIR, "sw.js"), "utf8");

function makePlainBytes(len) {
  const bytes = new Uint8Array(len);
  for (let i = 0; i < len; i++) {
    bytes[i] = (i * 17 + 13) & 0xff;
  }
  return bytes;
}

async function createEncryptedFixture({ plainSize = 10000, chunkSize = 4096 } = {}) {
  const rawItemKey = new Uint8Array(32);
  cryptoImpl.getRandomValues(rawItemKey);
  const blobId = randomUuid();
  const plainBytes = makePlainBytes(plainSize);
  const enc = await encryptBlobNfv1(new Blob([plainBytes]), { raw: rawItemKey }, blobId, {
    chunkSize,
  });
  const blobKey = await deriveBlobKey({ raw: rawItemKey }, blobId);
  const cipherBytes = new Uint8Array(await enc.encryptedBlob.arrayBuffer());
  return {
    blobId,
    blobKey,
    header: enc.header,
    plainBytes,
    cipherBytes,
    encryptedBlob: enc.encryptedBlob,
  };
}

function createSwSandbox({
  clients = [],
  cachesImpl = createMockCaches(),
  indexedDBImpl = createMockIndexedDB(),
  fetchImpl = null,
} = {}) {
  const listeners = new Map();
  const fetchedRanges = [];

  const defaultFetch = async (url, init = {}) => {
    fetchedRanges.push({ url: String(url), range: init.headers?.Range || null });
    return new Response("Not Found", { status: 404 });
  };

  const sandbox = {
    console,
    crypto: cryptoImpl,
    MessageChannel: MockMessageChannel,
    Response,
    Request,
    Headers,
    Blob,
    URL,
    ReadableStream,
    AbortController,
    Uint8Array,
    DataView,
    BigInt,
    TextEncoder,
    TextDecoder,
    setTimeout,
    clearTimeout,
    caches: cachesImpl,
    indexedDB: indexedDBImpl,
    fetch: fetchImpl || defaultFetch,
    location: new URL("https://notflix.local/sw.js"),
    clients: {
      async matchAll() {
        return clients;
      },
      async claim() {},
    },
    skipWaiting: async () => {},
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
  };
  sandbox.self = sandbox;

  vm.createContext(sandbox);
  vm.runInContext(SW_SOURCE, sandbox, { filename: "sw.js" });

  async function sendMessage(data) {
    const channel = new MockMessageChannel();
    const replyPromise = new Promise((resolve) => {
      channel.port1.onmessage = (ev) => resolve(ev.data);
    });
    for (const fn of listeners.get("message") || []) {
      fn({ data, ports: [channel.port2] });
    }
    return replyPromise;
  }

  async function dispatchFetch(urlPath, { method = "GET", headers = {} } = {}) {
    const req = new Request(`https://notflix.local${urlPath}`, { method, headers });
    let responsePromise = null;
    const event = {
      request: req,
      respondWith(p) {
        responsePromise = Promise.resolve(p);
      },
    };
    for (const fn of listeners.get("fetch") || []) {
      fn(event);
    }
    assert.ok(responsePromise, `SW did not call respondWith() for ${urlPath}`);
    return responsePromise;
  }

  return { sandbox, cachesImpl, indexedDBImpl, fetchedRanges, sendMessage, dispatchFetch };
}

function makeRangeFetchHandler(expectedBlobId, cipherBytes, fetchedRanges) {
  return async (url, init = {}) => {
    const range = init.headers?.Range || "";
    fetchedRanges.push({ url: String(url), range });
    assert.equal(String(url), `/api/vault/blobs/${encodeURIComponent(expectedBlobId)}/stream`);
    const m = range.match(/^bytes=(\d+)-(\d+)$/);
    assert.ok(m, `Expected exact Range header, got "${range}"`);
    const start = Number(m[1]);
    const end = Number(m[2]);
    const slice = cipherBytes.slice(start, end + 1);
    return new Response(slice, {
      status: 206,
      headers: {
        "Content-Range": `bytes ${start}-${end}/${cipherBytes.byteLength}`,
        "Content-Length": String(slice.byteLength),
      },
    });
  };
}

test("sw.js: REQUEST_E2EE_KEY recovers key from window client when e2eeKeys is empty", async () => {
  const fix = await createEncryptedFixture({ plainSize: 10000, chunkSize: 4096 });
  const fetchedRanges = [];
  const keyRequests = [];

  const mockClient = {
    postMessage(msg, ports) {
      keyRequests.push(msg);
      if (msg.type === "REQUEST_E2EE_KEY" && msg.blobId === fix.blobId) {
        ports[0].postMessage({
          ok: true,
          key: fix.blobKey,
          header: fix.header,
          mimeType: "video/mp4",
        });
      }
    },
  };

  const sw = createSwSandbox({
    clients: [mockClient],
    fetchImpl: makeRangeFetchHandler(fix.blobId, fix.cipherBytes, fetchedRanges),
  });

  const res = await sw.dispatchFetch(`/e2ee-media/${fix.blobId}`, {
    headers: { Range: "bytes=100-5099" },
  });

  assert.equal(res.status, 206);
  assert.equal(res.headers.get("Content-Range"), "bytes 100-5099/10000");
  assert.equal(res.headers.get("Content-Length"), "5000");
  assert.equal(keyRequests.length, 1);
  assert.equal(keyRequests[0].type, "REQUEST_E2EE_KEY");

  const body = new Uint8Array(await res.arrayBuffer());
  assert.deepEqual(body, fix.plainBytes.subarray(100, 5100));
});

test("sw.js: demand-driven pull() backpressure fetches only chunk 0 on open-ended Range and stops on cancel()", async () => {
  const fix = await createEncryptedFixture({ plainSize: 10000, chunkSize: 4096 }); // 3 chunks
  const fetchedRanges = [];

  const sw = createSwSandbox({
    fetchImpl: makeRangeFetchHandler(fix.blobId, fix.cipherBytes, fetchedRanges),
  });

  const ack = await sw.sendMessage({
    type: "SET_E2EE_KEY",
    blobId: fix.blobId,
    key: fix.blobKey,
    header: fix.header,
    mimeType: "video/mp4",
  });
  assert.equal(ack?.ok, true);

  const res = await sw.dispatchFetch(`/e2ee-media/${fix.blobId}`, {
    headers: { Range: "bytes=0-" },
  });
  assert.equal(res.status, 206);
  assert.equal(res.headers.get("Content-Range"), "bytes 0-9999/10000");

  const reader = res.body.getReader();
  const first = await reader.read();
  assert.equal(first.done, false);
  assert.deepEqual(first.value, fix.plainBytes.subarray(0, 4096));
  assert.equal(fetchedRanges.length, 1, "Only chunk 0 should have been fetched on first read");

  await reader.cancel("user seeked away");
  // Wait a microtask tick to ensure no background pull occurred
  await new Promise((r) => setTimeout(r, 10));
  assert.equal(fetchedRanges.length, 1, "Chunks 1 & 2 must never be fetched after cancel()");
});

test("sw.js: single Cache Storage lookup per request across multi-chunk reads", async () => {
  const fix = await createEncryptedFixture({ plainSize: 10000, chunkSize: 4096 }); // 3 chunks
  const mockCaches = createMockCaches();
  const mediaCache = await mockCaches.open("notflix-offline-media-v1");
  await mediaCache.put(
    `/offline-media/${encodeURIComponent(fix.blobId)}`,
    new Response(fix.cipherBytes, { status: 200 }),
  );
  // Reset stats after seeding
  mockCaches.stats.openCalls = 0;
  mockCaches.stats.matchCalls = 0;

  let networkCalls = 0;
  const sw = createSwSandbox({
    cachesImpl: mockCaches,
    fetchImpl: async () => {
      networkCalls += 1;
      throw new Error("Should not hit network when cached");
    },
  });

  await sw.sendMessage({
    type: "SET_E2EE_KEY",
    blobId: fix.blobId,
    key: fix.blobKey,
    header: fix.header,
    mimeType: "video/mp4",
  });

  const res = await sw.dispatchFetch(`/e2ee-media/${fix.blobId}`, {
    headers: { Range: "bytes=0-9999" },
  });
  assert.equal(res.status, 206);
  const body = new Uint8Array(await res.arrayBuffer());
  assert.deepEqual(body, fix.plainBytes);

  assert.equal(networkCalls, 0);
  assert.equal(mockCaches.stats.openCalls, 1, "caches.open should only be called once per request");
  assert.equal(mockCaches.stats.matchCalls, 1, "cache.match should only be called once per request");
});

test("sw.js: falls back to IndexedDB 'media' store when Cache Storage misses", async () => {
  const fix = await createEncryptedFixture({ plainSize: 10000, chunkSize: 4096 });
  const mockCaches = createMockCaches(); // empty cache
  const mockIdb = createMockIndexedDB({
    "notflix-offline-v1": {
      media: [[fix.blobId, { id: fix.blobId, blob: fix.encryptedBlob }]],
    },
  });

  let networkCalls = 0;
  const sw = createSwSandbox({
    cachesImpl: mockCaches,
    indexedDBImpl: mockIdb,
    fetchImpl: async () => {
      networkCalls += 1;
      throw new Error("Should not hit network when present in IDB");
    },
  });

  await sw.sendMessage({
    type: "SET_E2EE_KEY",
    blobId: fix.blobId,
    key: fix.blobKey,
    header: fix.header,
    mimeType: "video/mp4",
  });

  const res = await sw.dispatchFetch(`/e2ee-media/${fix.blobId}`, {
    headers: { Range: "bytes=3000-5000" },
  });
  assert.equal(res.status, 206);
  assert.equal(res.headers.get("Content-Range"), "bytes 3000-5000/10000");

  const body = new Uint8Array(await res.arrayBuffer());
  assert.deepEqual(body, fix.plainBytes.subarray(3000, 5001));
  assert.equal(networkCalls, 0);
  assert.equal(mockIdb.stats.getCalls.length, 1);
  assert.equal(mockIdb.stats.getCalls[0].key, fix.blobId);
});

test("sw.js: unsatisfiable Range returns 416 with Content-Range bytes */total", async () => {
  const fix = await createEncryptedFixture({ plainSize: 10000, chunkSize: 4096 });
  const sw = createSwSandbox();

  await sw.sendMessage({
    type: "SET_E2EE_KEY",
    blobId: fix.blobId,
    key: fix.blobKey,
    header: fix.header,
    mimeType: "video/mp4",
  });

  const res = await sw.dispatchFetch(`/e2ee-media/${fix.blobId}`, {
    headers: { Range: "bytes=99999999-" },
  });
  assert.equal(res.status, 416);
  assert.equal(res.headers.get("Content-Range"), "bytes */10000");
  assert.equal(res.headers.get("Content-Length"), "0");
});

test("sw.js: CLEAR_E2EE_KEYS clears keys and causes 403 when no client provides key", async () => {
  const fix = await createEncryptedFixture({ plainSize: 5000, chunkSize: 4096 });
  const fetchedRanges = [];
  const sw = createSwSandbox({
    clients: [],
    fetchImpl: makeRangeFetchHandler(fix.blobId, fix.cipherBytes, fetchedRanges),
  });

  await sw.sendMessage({
    type: "SET_E2EE_KEY",
    blobId: fix.blobId,
    key: fix.blobKey,
    header: fix.header,
    mimeType: "video/mp4",
  });

  const okRes = await sw.dispatchFetch(`/e2ee-media/${fix.blobId}`, {
    method: "HEAD",
  });
  assert.equal(okRes.status, 200);

  const clearAck = await sw.sendMessage({ type: "CLEAR_E2EE_KEYS" });
  assert.equal(clearAck?.ok, true);

  const deniedRes = await sw.dispatchFetch(`/e2ee-media/${fix.blobId}`, {
    headers: { Range: "bytes=0-100" },
  });
  assert.equal(deniedRes.status, 403);
});
