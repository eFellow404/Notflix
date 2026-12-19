const SHELL_CACHE = "notflix-shell-v3";
const MEDIA_CACHE = "notflix-offline-media-v1";
const NFV1_HEADER_SIZE = 64;
const NFV1_TAG_SIZE = 16;

// In-memory E2EE blob keys received via MessageChannel (wiped on lock/logout/SW restart).
const e2eeKeys = new Map();

const SHELL_ASSETS = [
  "/",
  "/manifest.json",
  "/static/icon.svg",
  "/static/css/tokens.css",
  "/static/css/base.css",
  "/static/css/library.css",
  "/static/css/player.css",
  "/static/css/sidebar.css",
  "/static/css/modals.css",
  "/static/css/auth.css",
  "/static/css/mobile.css",
  "/static/app.js",
  "/static/js/auth.js",
  "/static/js/auth-account.js",
  "/static/js/auth-admin.js",
  "/static/js/client-media.js",
  "/static/js/client-media-intros.js",
  "/static/js/client-media-video.js",
  "/static/js/client-remux.js",
  "/static/js/crypto.js",
  "/static/js/crypto-nfv1.js",
  "/static/js/crypto-wasm.js",
  "/static/js/intro.js",
  "/static/js/intro-scan.js",
  "/static/js/library.js",
  "/static/js/library-modals.js",
  "/static/js/library-render.js",
  "/static/js/offline.js",
  "/static/js/offline-download.js",
  "/static/js/offline-playback.js",
  "/static/js/offline-store.js",
  "/static/js/player.js",
  "/static/js/player-controls.js",
  "/static/js/player-preview.js",
  "/static/js/player-preview-fallback.js",
  "/static/js/player-progress.js",
  "/static/js/player-seek.js",
  "/static/js/player-shortcuts.js",
  "/static/js/player-source.js",
  "/static/js/player-tracks.js",
  "/static/js/seasons.js",
  "/static/js/sidebar.js",
  "/static/js/sidebar-actions.js",
  "/static/js/state.js",
  "/static/js/updater.js",
  "/static/js/upload.js",
  "/static/js/upload-e2ee.js",
  "/static/js/upload-files.js",
  "/static/js/upload-transport.js",
  "/static/js/utils.js",
  "/static/js/vault-api.js",
  "/static/js/vault-history.js",
  "/static/js/vault-models.js",
  "/static/js/wasm-worker.js",
  "/static/wasm/notflix_wasm.js",
  "/static/wasm/notflix_wasm_bg.wasm",
];

self.addEventListener("message", (event) => {
  const data = event.data;
  if (!data || typeof data !== "object") return;
  if (data.type === "SET_E2EE_KEY" && data.blobId && data.key && data.header) {
    e2eeKeys.set(String(data.blobId), {
      key: data.key,
      header: {
        chunkSize: Number(data.header.chunkSize),
        plainSize: Number(data.header.plainSize),
        chunkCount: Number(data.header.chunkCount),
        cipherSize: Number(data.header.cipherSize),
        baseNonce:
          data.header.baseNonce instanceof Uint8Array
            ? data.header.baseNonce
            : new Uint8Array(data.header.baseNonce),
        blobIdBytes:
          data.header.blobIdBytes instanceof Uint8Array
            ? data.header.blobIdBytes
            : new Uint8Array(data.header.blobIdBytes),
      },
      mimeType: data.mimeType || "video/mp4",
    });
    event.ports?.[0]?.postMessage({ ok: true });
  } else if (data.type === "REMOVE_E2EE_KEY" && data.blobId) {
    e2eeKeys.delete(String(data.blobId));
    event.ports?.[0]?.postMessage({ ok: true });
  } else if (data.type === "CLEAR_E2EE_KEYS") {
    e2eeKeys.clear();
    event.ports?.[0]?.postMessage({ ok: true });
  }
});

function buildChunkNonce(baseNonce, chunkIndex) {
  const nonce = new Uint8Array(12);
  nonce.set(baseNonce);
  const view = new DataView(nonce.buffer);
  const idx = BigInt(chunkIndex);
  const prev = view.getBigUint64(4, false);
  view.setBigUint64(4, prev ^ idx, false);
  return nonce;
}

function buildChunkAad(blobIdBytes, chunkIndex, isFinal) {
  const aad = new Uint8Array(29);
  aad[0] = 0x4e; // 'N'
  aad[1] = 0x46; // 'F'
  aad[2] = 0x56; // 'V'
  aad[3] = 0x31; // '1'
  aad.set(blobIdBytes, 4);
  const view = new DataView(aad.buffer);
  view.setBigUint64(20, BigInt(chunkIndex), true);
  aad[28] = isFinal ? 1 : 0;
  return aad;
}

async function fetchCipherRange(blobId, cipherStart, cipherEnd) {
  const cache = await caches.open(MEDIA_CACHE);
  const cached = await cache.match(`/offline-media/${encodeURIComponent(blobId)}`);
  if (cached) {
    const blob = await cached.blob();
    return new Uint8Array(await blob.slice(cipherStart, cipherEnd + 1).arrayBuffer());
  }
  const resp = await fetch(`/api/vault/blobs/${encodeURIComponent(blobId)}/stream`, {
    method: "GET",
    headers: { Range: `bytes=${cipherStart}-${cipherEnd}` },
    credentials: "same-origin",
  });
  if (resp.status !== 206 && resp.status !== 200) {
    throw new Error(`Cipher fetch failed (${resp.status})`);
  }
  const full = new Uint8Array(await resp.arrayBuffer());
  if (resp.status === 200 && (cipherStart > 0 || full.byteLength > cipherEnd - cipherStart + 1)) {
    return full.slice(cipherStart, cipherEnd + 1);
  }
  return full;
}

async function handleE2eeMediaRequest(request, url) {
  const rawId = url.pathname.slice("/e2ee-media/".length).split("/")[0];
  const blobId = decodeURIComponent(rawId || "");
  const entry = e2eeKeys.get(blobId);
  if (!entry) {
    return new Response("Vault key unavailable", { status: 403 });
  }

  const { key, header, mimeType } = entry;
  const totalSize = header.plainSize;
  const chunkSize = header.chunkSize;
  const chunkCount = header.chunkCount;
  const isHead = request.method === "HEAD";
  const rangeHeader = request.headers.get("Range");

  let start = 0;
  let end = totalSize > 0 ? totalSize - 1 : 0;
  let status = 200;

  if (rangeHeader) {
    const parsed = parseByteRange(rangeHeader, totalSize);
    if (!parsed || parsed.unsatisfiable) {
      return new Response(null, {
        status: 416,
        headers: {
          "Content-Range": `bytes */${totalSize}`,
          "Content-Length": "0",
        },
      });
    }
    start = parsed.start;
    end = parsed.end;
    status = 206;
  } else if (totalSize > 0) {
    // Keep non-Range <video> probes snappy & bounded on huge files by returning 206 chunk window
    // only when Range is requested; otherwise stream sequentially via ReadableStream below.
    start = 0;
    end = totalSize - 1;
  }

  const headers = {
    "Content-Type": mimeType || "video/mp4",
    "Content-Length": String(totalSize === 0 ? 0 : end - start + 1),
    "Accept-Ranges": "bytes",
    "Cache-Control": "no-store",
  };
  if (status === 206) {
    headers["Content-Range"] = `bytes ${start}-${end}/${totalSize}`;
  }

  if (isHead || totalSize === 0) {
    return new Response(null, { status, headers });
  }

  const firstChunk = Math.floor(start / chunkSize);
  const lastChunk = Math.floor(end / chunkSize);

  const stream = new ReadableStream({
    async start(controller) {
      try {
        for (let c = firstChunk; c <= lastChunk; c++) {
          const isFinal = c === chunkCount - 1;
          const plainLen = isFinal ? totalSize - c * chunkSize : chunkSize;
          const cipherLen = plainLen + NFV1_TAG_SIZE;
          const cipherStart = NFV1_HEADER_SIZE + c * (chunkSize + NFV1_TAG_SIZE);
          const cipherEnd = cipherStart + cipherLen - 1;

          const cipherBytes = await fetchCipherRange(blobId, cipherStart, cipherEnd);
          const nonce = buildChunkNonce(header.baseNonce, c);
          const aad = buildChunkAad(header.blobIdBytes, c, isFinal);
          const plainBuf = await crypto.subtle.decrypt(
            { name: "AES-GCM", iv: nonce, additionalData: aad },
            key,
            cipherBytes
          );
          const plainChunk = new Uint8Array(plainBuf);
          const chunkStartOffset = c * chunkSize;
          const sliceStart = Math.max(0, start - chunkStartOffset);
          const sliceEnd = Math.min(plainChunk.byteLength, end - chunkStartOffset + 1);
          controller.enqueue(
            sliceStart === 0 && sliceEnd === plainChunk.byteLength
              ? plainChunk
              : plainChunk.slice(sliceStart, sliceEnd)
          );
        }
        controller.close();
      } catch (err) {
        controller.error(err);
      }
    },
  });

  return new Response(stream, { status, headers });
}

self.addEventListener("install", (event) => {
  event.waitUntil(
    caches
      .open(SHELL_CACHE)
      .then((cache) =>
        Promise.all(
          SHELL_ASSETS.map((url) =>
            fetch(url, { credentials: "same-origin", cache: "reload" })
              .then((res) => (res.ok ? cache.put(url, res) : null))
              .catch(() => null)
          )
        )
      )
      .then(() => self.skipWaiting())
  );
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) =>
        Promise.all(
          keys.map((key) => {
            if (key.startsWith("notflix-shell-") && key !== SHELL_CACHE) {
              return caches.delete(key);
            }
            return null;
          })
        )
      )
      .then(() => self.clients.claim())
  );
});

function parseByteRange(rangeHeader, totalSize) {
  if (!rangeHeader || !rangeHeader.startsWith("bytes=") || totalSize <= 0) return null;
  const spec = rangeHeader.slice(6).split(",")[0].trim();
  const dash = spec.indexOf("-");
  if (dash < 0) return null;
  const startStr = spec.slice(0, dash).trim();
  const endStr = spec.slice(dash + 1).trim();

  if (!startStr && !endStr) return null;

  if (!startStr) {
    const suffix = Number(endStr);
    if (!Number.isFinite(suffix) || suffix <= 0) return null;
    const start = Math.max(0, totalSize - suffix);
    return { start, end: totalSize - 1 };
  }

  const start = Number(startStr);
  if (!Number.isFinite(start) || start < 0 || start >= totalSize) return { unsatisfiable: true };
  let end = endStr ? Number(endStr) : totalSize - 1;
  if (!Number.isFinite(end) || end < start) return { unsatisfiable: true };
  end = Math.min(totalSize - 1, end);
  return { start, end };
}

async function handleOfflineMediaRequest(request, url) {
  const cache = await caches.open(MEDIA_CACHE);
  const cached = await cache.match(url.pathname);
  if (!cached) {
    return new Response("Offline video not found", { status: 404 });
  }

  const blob = await cached.blob();
  const totalSize = blob.size;
  const contentType = cached.headers.get("Content-Type") || blob.type || "video/mp4";
  const rangeHeader = request.headers.get("Range");
  const isHead = request.method === "HEAD";

  if (rangeHeader) {
    const parsed = parseByteRange(rangeHeader, totalSize);
    if (!parsed || parsed.unsatisfiable) {
      return new Response(null, {
        status: 416,
        headers: {
          "Content-Range": `bytes */${totalSize}`,
          "Content-Length": "0",
        },
      });
    }
    const { start, end } = parsed;
    const chunkLen = end - start + 1;
    const body = isHead ? null : blob.slice(start, end + 1);
    return new Response(body, {
      status: 206,
      headers: {
        "Content-Type": contentType,
        "Content-Range": `bytes ${start}-${end}/${totalSize}`,
        "Content-Length": String(chunkLen),
        "Accept-Ranges": "bytes",
        "Cache-Control": "no-store",
      },
    });
  }

  return new Response(isHead ? null : blob, {
    status: 200,
    headers: {
      "Content-Type": contentType,
      "Content-Length": String(totalSize),
      "Accept-Ranges": "bytes",
      "Cache-Control": "no-store",
    },
  });
}

async function networkFirstShell(request, url) {
  const cache = await caches.open(SHELL_CACHE);
  try {
    const response = await fetch(request);
    if (response && response.ok && url.pathname !== "") {
      cache.put(url.pathname, response.clone()).catch(() => {});
    }
    return response;
  } catch {
    const match = await cache.match(url.pathname);
    if (match) return match;
    if (request.mode === "navigate") {
      const fallbackIndex = await cache.match("/");
      if (fallbackIndex) return fallbackIndex;
    }
    return new Response("Offline", { status: 503, statusText: "Offline" });
  }
}

self.addEventListener("fetch", (event) => {
  const { request } = event;
  const url = new URL(request.url);
  if (url.origin !== self.location.origin) return;

  if (url.pathname.startsWith("/e2ee-media/") && (request.method === "GET" || request.method === "HEAD")) {
    event.respondWith(handleE2eeMediaRequest(request, url));
    return;
  }

  if (url.pathname.startsWith("/offline-media/") && (request.method === "GET" || request.method === "HEAD")) {
    event.respondWith(handleOfflineMediaRequest(request, url));
    return;
  }

  if (request.method !== "GET" || url.pathname.startsWith("/api/")) {
    return;
  }

  const isShellPath =
    url.pathname === "/" ||
    url.pathname === "/manifest.json" ||
    url.pathname.startsWith("/static/");
  if (request.mode === "navigate" || isShellPath) {
    event.respondWith(networkFirstShell(request, url));
  }
});
