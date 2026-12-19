// Browser-side file ordering, subtitle conversion, container probing, video thumbnails,
// storyboard sprites, and direct TVMaze poster lookup via wasm-worker.js, <video>, and <canvas>.

import { wasmCall } from "./crypto.js";

const HEADER_SLICE_BYTES = 2 * 1024 * 1024; // 2 MiB head/tail container probe
const MAX_POSTER_BYTES = 8 * 1024 * 1024; // 8 MiB
const VIDEO_EVENT_TIMEOUT_MS = 15000;

// ---------------------------------------------------------------------------
// File ordering & subtitles
// ---------------------------------------------------------------------------

export async function orderSelectedFiles(fileEntries) {
  return wasmCall("orderPaths", { entries: Array.isArray(fileEntries) ? fileEntries : [] });
}

export async function convertSubtitleFileToVtt(file, videoRelPath, subRelPath) {
  const bytes = new Uint8Array(await file.arrayBuffer());
  const [vttText, meta] = await Promise.all([
    wasmCall("srtToVtt", { bytes }, [bytes.buffer]),
    wasmCall("parseSubtitleMeta", {
      videoRelPath: String(videoRelPath || ""),
      subRelPath: String(subRelPath || file?.name || ""),
    }),
  ]);
  const info = meta && typeof meta === "object" ? meta : {};
  const label = info.label || info.name || file?.name || subRelPath || "Subtitle";
  const lang = info.lang || info.language || "und";
  return {
    ...info,
    label,
    lang,
    format: "vtt",
    vttText: typeof vttText === "string" ? vttText : String(vttText ?? ""),
  };
}

// ---------------------------------------------------------------------------
// Container header probe (audio codecs + chapters)
// ---------------------------------------------------------------------------

function extractExt(name) {
  const match = String(name || "").match(/\.([a-z0-9]{1,8})$/i);
  return match ? match[1].toLowerCase() : "mp4";
}

function normalizeAudioTracks(raw) {
  if (Array.isArray(raw)) return raw;
  if (Array.isArray(raw?.tracks)) return raw.tracks;
  if (Array.isArray(raw?.audio_tracks)) return raw.audio_tracks;
  return [];
}

function normalizeChapters(raw) {
  if (Array.isArray(raw)) return raw;
  if (Array.isArray(raw?.chapters)) return raw.chapters;
  return [];
}

export async function inspectVideoHeader(file) {
  if (!file || typeof file.slice !== "function") {
    return { audioTracks: [], needsRemuxHint: false, chapters: [] };
  }
  const ext = extractExt(file.name);
  const size = file.size || 0;
  const headEnd = Math.min(HEADER_SLICE_BYTES, size);
  const headBytes = new Uint8Array(await file.slice(0, headEnd).arrayBuffer());

  let [rawAudio, rawChapters] = await Promise.all([
    wasmCall("inspectAudioCodecs", { bytes: headBytes, ext }).catch(() => []),
    wasmCall("extractChapters", { bytes: headBytes, ext }).catch(() => []),
  ]);

  let audioTracks = normalizeAudioTracks(rawAudio);
  let chapters = normalizeChapters(rawChapters);

  // MP4 files often place `moov` (tracks + chapters) at the end of the file.
  if (size > HEADER_SLICE_BYTES && (audioTracks.length === 0 || chapters.length === 0)) {
    const tailStart = Math.max(headEnd, size - HEADER_SLICE_BYTES);
    if (tailStart < size) {
      const tailBytes = new Uint8Array(await file.slice(tailStart, size).arrayBuffer());
      const tasks = [];
      if (audioTracks.length === 0) {
        tasks.push(
          wasmCall("inspectAudioCodecs", { bytes: tailBytes, ext })
            .then((r) => {
              const tracks = normalizeAudioTracks(r);
              if (tracks.length > 0) audioTracks = tracks;
            })
            .catch(() => {}),
        );
      }
      if (chapters.length === 0) {
        tasks.push(
          wasmCall("extractChapters", { bytes: tailBytes, ext })
            .then((r) => {
              const ch = normalizeChapters(r);
              if (ch.length > 0) chapters = ch;
            })
            .catch(() => {}),
        );
      }
      await Promise.all(tasks);
    }
  }

  const needsRemuxHint = audioTracks.some(
    (t) => t && (t.browser_compatible === false || t.needs_remux === true),
  );
  return { audioTracks, needsRemuxHint, chapters };
}

// ---------------------------------------------------------------------------
// Offscreen <video> + <canvas> helpers
// ---------------------------------------------------------------------------

function resolveMediaSource(fileOrUrl) {
  if (fileOrUrl instanceof Blob) {
    const url = URL.createObjectURL(fileOrUrl);
    return { url, revoke: () => URL.revokeObjectURL(url) };
  }
  return { url: String(fileOrUrl || ""), revoke: () => {} };
}

function waitForVideoEvent(video, eventName, timeoutMs = VIDEO_EVENT_TIMEOUT_MS) {
  return new Promise((resolve, reject) => {
    let settled = false;
    const cleanup = () => {
      clearTimeout(timer);
      video.removeEventListener(eventName, onOk);
      video.removeEventListener("error", onErr);
    };
    const onOk = () => {
      if (settled) return;
      settled = true;
      cleanup();
      resolve();
    };
    const onErr = () => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(new Error(video.error?.message || `Video failed during ${eventName}`));
    };
    const timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(new Error(`Timed out waiting for video ${eventName}`));
    }, timeoutMs);
    video.addEventListener(eventName, onOk, { once: true });
    video.addEventListener("error", onErr, { once: true });
  });
}

export async function seekVideoTo(video, targetSec) {
  const clamped = Math.max(0, Number.isFinite(targetSec) ? targetSec : 0);
  if (Math.abs(video.currentTime - clamped) < 0.05 && video.readyState >= 2) {
    return;
  }
  const promise = waitForVideoEvent(video, "seeked");
  video.currentTime = clamped;
  await promise;
}

function disposeVideo(video, revoke) {
  try {
    video.pause();
    video.removeAttribute("src");
    video.load();
  } catch {
    // ignore
  }
  revoke();
}

export async function withOffscreenVideo(fileOrUrl, { preload = "auto" } = {}, fn) {
  const { url, revoke } = resolveMediaSource(fileOrUrl);
  if (!url) return null;

  const video = document.createElement("video");
  video.muted = true;
  video.playsInline = true;
  video.preload = preload;
  video.crossOrigin = "anonymous";

  try {
    const metaReady = waitForVideoEvent(video, "loadedmetadata");
    video.src = url;
    await metaReady;
    return await fn(video);
  } finally {
    disposeVideo(video, revoke);
  }
}

function drawCover(ctx, video, destX, destY, destW, destH) {
  const vw = video.videoWidth || destW;
  const vh = video.videoHeight || destH;
  const srcRatio = vw / vh;
  const destRatio = destW / destH;
  let sx = 0;
  let sy = 0;
  let sw = vw;
  let sh = vh;
  if (srcRatio > destRatio) {
    sw = vh * destRatio;
    sx = (vw - sw) / 2;
  } else if (srcRatio < destRatio) {
    sh = vw / destRatio;
    sy = (vh - sh) / 2;
  }
  ctx.drawImage(video, sx, sy, sw, sh, destX, destY, destW, destH);
}

function canvasToJpegBlob(canvas, quality = 0.82) {
  return new Promise((resolve) => {
    canvas.toBlob((blob) => resolve(blob || null), "image/jpeg", quality);
  });
}

// ---------------------------------------------------------------------------
// Video metadata, thumbnails & storyboards
// ---------------------------------------------------------------------------

export async function extractVideoMetadataAndThumbnail(
  fileOrUrl,
  { captureThumbnail = true } = {},
) {
  const empty = { durationSec: 0, canPlay: false, thumbnailBlob: null };
  try {
    const result = await withOffscreenVideo(
      fileOrUrl,
      { preload: captureThumbnail ? "auto" : "metadata" },
      async (video) => {
        const durationSec =
          Number.isFinite(video.duration) && video.duration > 0 ? video.duration : 0;
        const canPlay = video.videoWidth > 0 && video.videoHeight > 0;
        let thumbnailBlob = null;

        if (captureThumbnail && canPlay) {
          try {
            const target =
              durationSec > 4
                ? Math.min(Math.max(durationSec * 0.12, 2), durationSec - 1)
                : durationSec > 0
                  ? durationSec * 0.5
                  : 0;
            await seekVideoTo(video, target);
            const canvas = document.createElement("canvas");
            canvas.width = 320;
            canvas.height = 180;
            const ctx = canvas.getContext("2d");
            if (ctx) {
              drawCover(ctx, video, 0, 0, 320, 180);
              thumbnailBlob = await canvasToJpegBlob(canvas, 0.82);
            }
          } catch {
            thumbnailBlob = null;
          }
        }

        return { durationSec, canPlay, thumbnailBlob };
      },
    );
    return result || empty;
  } catch {
    return empty;
  }
}

export async function generateStoryboardSprite(
  fileOrUrl,
  durationSec,
  { maxFrames = 120, tileW = 240, tileH = 135, onProgress = null } = {},
) {
  const dur = Number(durationSec);
  if (!fileOrUrl || !Number.isFinite(dur) || dur <= 0) {
    return null;
  }

  const frameCount = Math.max(1, Math.min(maxFrames, Math.floor(dur / 5) || 1));
  const intervalSec = dur / frameCount;
  const cols = Math.min(10, frameCount);
  const rows = Math.ceil(frameCount / cols);
  const width = cols * tileW;
  const height = rows * tileH;

  try {
    return await withOffscreenVideo(fileOrUrl, { preload: "auto" }, async (video) => {
      if (video.videoWidth <= 0 || video.videoHeight <= 0) {
        return null;
      }

      const canvas = document.createElement("canvas");
      canvas.width = width;
      canvas.height = height;
      const ctx = canvas.getContext("2d");
      if (!ctx) return null;

      for (let i = 0; i < frameCount; i++) {
        const targetSec = Math.min(Math.max(i * intervalSec, 0), Math.max(dur - 0.1, 0));
        try {
          await seekVideoTo(video, targetSec);
          const col = i % cols;
          const row = Math.floor(i / cols);
          drawCover(ctx, video, col * tileW, row * tileH, tileW, tileH);
        } catch {
          // leave tile blank on transient seek error and continue
        }
        if (typeof onProgress === "function") {
          onProgress({ current: i + 1, total: frameCount });
        }
      }

      const spriteBlob = await canvasToJpegBlob(canvas, 0.72);
      if (!spriteBlob) return null;
      return {
        spriteBlob,
        meta: {
          width,
          height,
          cols,
          rows,
          frame_count: frameCount,
          interval_sec: intervalSec,
        },
      };
    });
  } catch {
    return null;
  }
}

// ---------------------------------------------------------------------------
// Direct browser-side TVMaze poster lookup (never leaks title to notflix-server)
// ---------------------------------------------------------------------------

async function fetchWithTimeout(url, timeoutMs = 8000) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    return await fetch(url, { signal: controller.signal, credentials: "omit" });
  } finally {
    clearTimeout(timer);
  }
}

export async function fetchPosterInBrowser(showTitle) {
  const title = String(showTitle || "").trim();
  if (!title) return null;

  try {
    const planOrQueries = await wasmCall("buildPosterQueries", { rawTitle: title });
    const list = Array.isArray(planOrQueries?.queries)
      ? planOrQueries.queries.slice(0, 4)
      : Array.isArray(planOrQueries)
        ? planOrQueries.slice(0, 4)
        : [title];
    if (list.length === 0) return null;

    let bestUrl = null;
    for (const q of list) {
      const trimmed = String(q || "").trim();
      if (!trimmed) continue;
      let res;
      try {
        res = await fetchWithTimeout(
          `https://api.tvmaze.com/search/shows?q=${encodeURIComponent(trimmed)}`,
          8000,
        );
      } catch {
        continue;
      }
      if (!res?.ok) continue;
      const tvmazeJson = await res.text();
      let picked = null;
      try {
        picked = await wasmCall("pickTvmazePoster", { tvmazeJson, rawTitle: title });
      } catch {
        picked = null;
      }
      const candidateUrl =
        typeof picked === "string"
          ? picked
          : picked?.url || picked?.poster_url || picked?.image_url || null;
      if (candidateUrl && /^https:\/\//i.test(candidateUrl)) {
        bestUrl = candidateUrl;
        break;
      }
    }

    if (!bestUrl) return null;
    const imgRes = await fetchWithTimeout(bestUrl, 10000);
    if (!imgRes?.ok) return null;
    const contentType = imgRes.headers.get("content-type") || "";
    if (contentType && !contentType.toLowerCase().startsWith("image/")) {
      return null;
    }
    const contentLength = Number(imgRes.headers.get("content-length") || 0);
    if (contentLength > MAX_POSTER_BYTES) return null;

    const blob = await imgRes.blob();
    if (!blob || blob.size === 0 || blob.size > MAX_POSTER_BYTES) return null;
    return blob;
  } catch {
    return null;
  }
}
