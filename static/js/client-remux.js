// Client-side single-threaded FFmpeg WASM worker client.
// Runs embedded /static/wasm/ffmpeg/ffmpeg-core.{js,wasm} inside /static/js/ffmpeg-worker.js
// with streaming BLOBFS / RANGEFS mounts so multi-GB videos never copy into RAM.

const WORKER_URL = "/static/js/ffmpeg-worker.js";
const MAX_CLIENT_REMUX_BYTES = 1.5 * 1024 * 1024 * 1024; // 1.5 GiB output safety guard for remux
const DEFAULT_EXTRACT_TIMEOUT_MS = 120000;

let worker = null;
let workerLoaded = false;
let nextMsgId = 1;
let activeJob = null;
let jobQueue = Promise.resolve();

function resetWorker(err) {
  if (worker) {
    try {
      worker.terminate();
    } catch {
      // ignore termination errors
    }
    worker = null;
  }
  workerLoaded = false;

  if (activeJob) {
    const job = activeJob;
    activeJob = null;
    if (job.timer) clearTimeout(job.timer);
    job.reject(err instanceof Error ? err : new Error(String(err || "FFmpeg worker failed.")));
  }
}

function ensureWorker() {
  if (worker) return worker;
  const instance = new Worker(WORKER_URL, { type: "module" });
  instance.onmessage = (event) => {
    const data = event.data || {};
    if (!activeJob || data.id !== activeJob.id) return;

    if (data.type === "progress") {
      if (typeof activeJob.onProgress === "function") {
        activeJob.onProgress({
          progress: Number.isFinite(data.progress) ? data.progress : 0,
          timeUs: Number.isFinite(data.timeUs) ? data.timeUs : 0,
        });
      }
      return;
    }

    const job = activeJob;
    activeJob = null;
    if (job.timer) clearTimeout(job.timer);

    if (data.ok) {
      workerLoaded = true;
      job.resolve(data.result);
    } else {
      job.reject(new Error(data.error || "FFmpeg worker operation failed."));
    }
  };
  instance.onerror = (event) => {
    const msg = event?.message || "FFmpeg worker encountered a fatal error.";
    resetWorker(new Error(msg));
  };
  instance.onmessageerror = () => {
    resetWorker(new Error("FFmpeg worker message deserialization failed."));
  };
  worker = instance;
  return instance;
}

function enqueueWorkerJob(op, args, { onProgress = null, timeoutMs = 0 } = {}) {
  const run = () =>
    new Promise((resolve, reject) => {
      const id = nextMsgId++;
      let w;
      try {
        w = ensureWorker();
      } catch (err) {
        reject(err);
        return;
      }

      const job = { id, resolve, reject, onProgress, timer: null };
      if (Number.isFinite(timeoutMs) && timeoutMs > 0) {
        job.timer = setTimeout(() => {
          if (activeJob && activeJob.id === id) {
            resetWorker(new Error(`FFmpeg worker op "${op}" timed out after ${timeoutMs}ms.`));
          }
        }, timeoutMs);
      }

      activeJob = job;
      try {
        w.postMessage({ id, op, args });
      } catch (err) {
        if (job.timer) clearTimeout(job.timer);
        if (activeJob && activeJob.id === id) activeJob = null;
        reject(err);
      }
    });

  const next = jobQueue.then(run, run);
  jobQueue = next.catch(() => {});
  return next;
}

function isBlobLike(value) {
  return (
    value !== null &&
    typeof value === "object" &&
    typeof value.slice === "function" &&
    typeof value.arrayBuffer === "function"
  );
}

function buildSourceArgs(fileOrUrl, filename = "") {
  if (isBlobLike(fileOrUrl)) {
    return {
      sourceKind: "blob",
      blob: fileOrUrl,
      filename: filename || fileOrUrl.name || "",
    };
  }
  if (typeof fileOrUrl === "string" && fileOrUrl.trim()) {
    return {
      sourceKind: "url",
      url: fileOrUrl.trim(),
      filename: filename || "",
    };
  }
  return null;
}

export function isClientRemuxLoaded() {
  return worker !== null && workerLoaded;
}

export async function preloadClientRemux() {
  return enqueueWorkerJob("preload", {});
}

/**
 * Remuxes a video file in-browser: copies video stream and transcodes the selected audio track to stereo AAC MP4.
 * Runs sequentially in a dedicated Module Web Worker using streaming BLOBFS input.
 */
export function remuxVideoToAacMp4(
  fileOrBlob,
  { audioIndex = 0, onProgress = null, timeoutMs = 0 } = {},
) {
  if (!isBlobLike(fileOrBlob)) {
    return Promise.reject(new Error("No video file provided for client remuxing."));
  }
  if (fileOrBlob.size > MAX_CLIENT_REMUX_BYTES) {
    return Promise.reject(
      new Error(
        "This file is larger than 1.5 GB and may exceed browser RAM for in-browser audio conversion. Please remux locally before uploading.",
      ),
    );
  }

  const safeAudioIdx = Number.isInteger(audioIndex) && audioIndex >= 0 ? audioIndex : 0;
  return enqueueWorkerJob(
    "remux",
    {
      blob: fileOrBlob,
      filename: fileOrBlob.name || "",
      audioIndex: safeAudioIdx,
    },
    { onProgress, timeoutMs },
  ).then(({ outBytes, outFileName }) => {
    if (typeof onProgress === "function") {
      onProgress({ progress: 1, timeUs: 0 });
    }
    return new File([outBytes], outFileName, { type: "video/mp4" });
  });
}

/**
 * Extracts 8 kHz mono 16-bit signed little-endian PCM from a File/Blob or HTTP Range URL
 * using FFmpeg in the worker (streaming via BLOBFS or RANGEFS with no input file-size cap).
 */
export async function extractAudioPcm8kViaFfmpeg(
  fileOrUrl,
  { filename = "", startSec = 0, durationSec = 480, timeoutMs = DEFAULT_EXTRACT_TIMEOUT_MS } = {},
) {
  const sourceArgs = buildSourceArgs(fileOrUrl, filename);
  if (!sourceArgs) return null;

  try {
    const res = await enqueueWorkerJob(
      "extractAudioPcm8k",
      {
        ...sourceArgs,
        startSec,
        durationSec,
      },
      { timeoutMs },
    );
    if (!res?.pcmI16Le || res.pcmI16Le.byteLength === 0) {
      return null;
    }
    return {
      pcmI16Le: res.pcmI16Le,
      durationSec: Number.isFinite(res.durationSec) && res.durationSec > 0 ? res.durationSec : 0,
    };
  } catch {
    return null;
  }
}

/**
 * Extracts low-resolution RGB24 video frames from a File/Blob or HTTP Range URL
 * using FFmpeg in the worker (keyframe-only fast pass with full-decode fallback).
 */
export async function extractVisualRgb24ViaFfmpeg(
  fileOrUrl,
  {
    filename = "",
    startSec = 0,
    durationSec = 480,
    width = 16,
    height = 12,
    fps = 1,
    timeoutMs = DEFAULT_EXTRACT_TIMEOUT_MS,
  } = {},
) {
  const sourceArgs = buildSourceArgs(fileOrUrl, filename);
  if (!sourceArgs) return null;

  try {
    const res = await enqueueWorkerJob(
      "extractVisualRgb24",
      {
        ...sourceArgs,
        startSec,
        durationSec,
        width,
        height,
        fps,
      },
      { timeoutMs },
    );
    if (!res?.rgb24 || res.rgb24.byteLength === 0) {
      return null;
    }
    return {
      rgb24: res.rgb24,
      durationSec: Number.isFinite(res.durationSec) && res.durationSec > 0 ? res.durationSec : 0,
      stepSec: Number.isFinite(res.stepSec) && res.stepSec > 0 ? res.stepSec : 1 / (fps || 1),
    };
  } catch {
    return null;
  }
}
