// Client-side single-threaded FFmpeg WASM audio remuxer.
// Uses embedded /static/wasm/ffmpeg/ffmpeg-core.{js,wasm} with zero CDN calls and no COOP/COEP headers.

const CORE_BASE_URL = "/static/wasm/ffmpeg/";
const CORE_JS_URL = `${CORE_BASE_URL}ffmpeg-core.js`;
const MAX_CLIENT_REMUX_BYTES = 1.5 * 1024 * 1024 * 1024; // 1.5 GiB browser RAM safety guard

let coreInstance = null;
let coreLoadPromise = null;
let remuxQueue = Promise.resolve();

export function isClientRemuxLoaded() {
  return coreInstance !== null;
}

export async function preloadClientRemux() {
  return loadCore();
}

async function loadCore() {
  if (coreInstance) return coreInstance;
  if (!coreLoadPromise) {
    coreLoadPromise = (async () => {
      const mod = await import(CORE_JS_URL);
      const createFFmpegCore = mod?.default;
      if (typeof createFFmpegCore !== "function") {
        throw new Error("Embedded ffmpeg-core.js did not export createFFmpegCore.");
      }
      const instance = await createFFmpegCore({
        mainScriptUrlOrBlob: CORE_JS_URL,
        locateFile: (path) => `${CORE_BASE_URL}${path}`,
      });
      coreInstance = instance;
      return instance;
    })().catch((err) => {
      coreLoadPromise = null;
      throw err;
    });
  }
  return coreLoadPromise;
}

function fileExtension(name) {
  const m = String(name || "").match(/(\.[a-z0-9]{1,8})$/i);
  return m ? m[1].toLowerCase() : ".mkv";
}

function toMp4FileName(name) {
  const base = String(name || "video").replace(/\.[^.]+$/, "");
  return `${base || "video"}.mp4`;
}

function safeUnlink(core, path) {
  try {
    core.FS.unlink(path);
  } catch {
    // ignore missing files
  }
}

/**
 * Remuxes a video file in-browser: copies video stream and transcodes the selected audio track to stereo AAC MP4.
 * Runs sequentially because Emscripten's single-threaded ffmpeg-core shares global state.
 */
export function remuxVideoToAacMp4(
  fileOrBlob,
  { audioIndex = 0, onProgress = null } = {},
) {
  const run = async () => {
    if (!fileOrBlob) {
      throw new Error("No video file provided for client remuxing.");
    }
    if (fileOrBlob.size > MAX_CLIENT_REMUX_BYTES) {
      throw new Error(
        "This file is larger than 1.5 GB and may exceed browser RAM for in-browser audio conversion. Please remux locally before uploading.",
      );
    }

    const core = await loadCore();
    const id = `${Date.now()}_${Math.random().toString(36).slice(2, 8)}`;
    const ext = fileExtension(fileOrBlob.name);
    const inName = `/notflix_in_${id}${ext}`;
    const outName = `/notflix_out_${id}.mp4`;
    const logs = [];

    const prevAudioIdx = Number.isInteger(audioIndex) && audioIndex >= 0 ? audioIndex : 0;
    const outFileName = toMp4FileName(fileOrBlob.name);

    try {
      core.reset();
      core.setLogger(({ type, message }) => {
        if (type === "stderr" && message) {
          logs.push(message);
          if (logs.length > 40) logs.shift();
        }
      });
      core.setProgress(({ progress, time }) => {
        if (typeof onProgress === "function") {
          const pct = Number.isFinite(progress) ? Math.max(0, Math.min(1, progress)) : 0;
          onProgress({ progress: pct, timeUs: Number.isFinite(time) ? time : 0 });
        }
      });

      const inputBytes = new Uint8Array(await fileOrBlob.arrayBuffer());
      core.FS.writeFile(inName, inputBytes);

      const exitCode = core.exec(
        "-hide_banner",
        "-loglevel",
        "error",
        "-i",
        inName,
        "-map",
        "0:v:0",
        "-map",
        `0:a:${prevAudioIdx}?`,
        "-c:v",
        "copy",
        "-c:a",
        "aac",
        "-ac",
        "2",
        "-b:a",
        "192k",
        "-movflags",
        "+faststart",
        outName,
      );

      if (exitCode !== 0) {
        const detail = logs.slice(-5).join(" ").trim();
        throw new Error(
          detail
            ? `In-browser remux failed (code ${exitCode}): ${detail}`
            : `In-browser remux failed (exit code ${exitCode}).`,
        );
      }

      const outView = core.FS.readFile(outName);
      // Copy out of Emscripten heap before unlinking so the File buffer stays independent.
      const outBytes = new Uint8Array(outView.byteLength);
      outBytes.set(outView);

      if (typeof onProgress === "function") {
        onProgress({ progress: 1, timeUs: 0 });
      }
      return new File([outBytes], outFileName, { type: "video/mp4" });
    } finally {
      core.setLogger(() => {});
      core.setProgress(() => {});
      safeUnlink(core, inName);
      safeUnlink(core, outName);
    }
  };

  const next = remuxQueue.then(run, run);
  remuxQueue = next.catch(() => {});
  return next;
}
