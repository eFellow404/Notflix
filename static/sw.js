const SHELL_CACHE = "notflix-shell-v1";
const MEDIA_CACHE = "notflix-offline-media-v1";

const SHELL_ASSETS = [
  "/",
  "/manifest.json",
  "/static/icon.svg",
  "/static/styles.css",
  "/static/app.js",
  "/static/js/auth.js",
  "/static/js/intro.js",
  "/static/js/library.js",
  "/static/js/library-modals.js",
  "/static/js/offline.js",
  "/static/js/player-controls.js",
  "/static/js/player.js",
  "/static/js/player-preview.js",
  "/static/js/player-tracks.js",
  "/static/js/seasons.js",
  "/static/js/sidebar.js",
  "/static/js/state.js",
  "/static/js/updater.js",
  "/static/js/upload.js",
  "/static/js/utils.js",
];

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
