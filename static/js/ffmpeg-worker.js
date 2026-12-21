// Module Web Worker hosting single-threaded FFmpeg WASM (/static/wasm/ffmpeg/ffmpeg-core.{js,wasm}).
// Uses custom Emscripten virtual filesystems from ./ffmpeg-vfs.js so multi-GB videos stream on demand.

import { safeUnlink, toMp4FileName, withMountedInput } from "./ffmpeg-vfs.js";

const CORE_BASE_URL = "/static/wasm/ffmpeg/";
const CORE_JS_URL = `${CORE_BASE_URL}ffmpeg-core.js`;
const CORE_WASM_URL = `${CORE_BASE_URL}ffmpeg-core.wasm`;
const DURATION_RE = /Duration:\s*(\d+):(\d{2}):(\d{2}(?:\.\d+)?)/;

let coreInstance = null;
let coreLoadPromise = null;

// --- FFmpeg core lazy loader (Module Worker safe) ---

async function loadCore() {
  if (coreInstance) return coreInstance;
  if (!coreLoadPromise) {
    coreLoadPromise = (async () => {
      const mod = await import(CORE_JS_URL);
      const createFFmpegCore = mod?.default;
      if (typeof createFFmpegCore !== "function") {
        throw new Error("Embedded ffmpeg-core.js did not export createFFmpegCore.");
      }
      const locateFile = (path) => `${CORE_BASE_URL}${path}`;
      try {
        const instance = await createFFmpegCore({ locateFile });
        coreInstance = instance;
        return instance;
      } catch (firstErr) {
        // In Module Workers, Emscripten's ENVIRONMENT_IS_WORKER is false (no importScripts),
        // so its non-streaming fallback needs explicit wasmBinary if instantiateStreaming failed.
        const res = await fetch(CORE_WASM_URL, { credentials: "same-origin" });
        if (!res.ok) throw firstErr;
        const wasmBinary = new Uint8Array(await res.arrayBuffer());
        const instance = await createFFmpegCore({ locateFile, wasmBinary });
        coreInstance = instance;
        return instance;
      }
    })().catch((err) => {
      coreLoadPromise = null;
      throw err;
    });
  }
  return coreLoadPromise;
}

// --- FFmpeg execution helpers ---

export function parseFfmpegDurationSec(logs) {
  const lines = Array.isArray(logs) ? logs : [String(logs || "")];
  for (const line of lines) {
    const m = String(line || "").match(DURATION_RE);
    if (!m) continue;
    const total = Number(m[1]) * 3600 + Number(m[2]) * 60 + Number(m[3]);
    if (Number.isFinite(total) && total > 0) return total;
  }
  return 0;
}

function copyOutputFile(core, path) {
  try {
    const view = core.FS.readFile(path);
    if (!view || view.byteLength === 0) return null;
    const copy = new Uint8Array(view.byteLength);
    copy.set(view);
    return copy;
  } catch {
    return null;
  }
}

function uniqueTempPath(prefix, ext) {
  return `/${prefix}_${Date.now()}_${Math.random().toString(36).slice(2, 8)}${ext}`;
}

function buildSourceDescriptor(args) {
  if (args?.sourceKind === "url") {
    return { kind: "url", url: args.url, filename: args.filename || "" };
  }
  return { kind: "blob", blob: args?.blob, filename: args?.filename || args?.blob?.name || "" };
}

function attachStderrLogger(core, logs, { maxLogs = 80, onDuration = null } = {}) {
  core.setLogger(({ type, message }) => {
    if (type !== "stderr" || !message) return;
    if (onDuration) {
      const parsed = parseFfmpegDurationSec(message);
      if (parsed > 0) onDuration(parsed);
    }
    logs.push(message);
    if (logs.length > maxLogs) logs.shift();
  });
}

function resetCoreHandlers(core, outPath) {
  core.setLogger(() => {});
  core.setProgress(() => {});
  safeUnlink(core, outPath);
  core.reset();
}

// --- Worker operations ---

async function runRemux(id, args) {
  const blob = args?.blob;
  if (!blob || typeof blob !== "object" || typeof blob.slice !== "function") {
    throw new Error("No video file provided for client remuxing.");
  }
  const audioIndex =
    Number.isInteger(args?.audioIndex) && args.audioIndex >= 0 ? args.audioIndex : 0;
  const filename = args?.filename || blob.name || "video.mkv";
  const outFileName = toMp4FileName(filename);
  const outPath = uniqueTempPath("notflix_out", ".mp4");

  const core = await loadCore();
  const logs = [];

  try {
    return await withMountedInput(core, { kind: "blob", blob, filename }, (inPath) => {
      core.reset();
      attachStderrLogger(core, logs, { maxLogs: 60 });
      core.setProgress(({ progress, time }) => {
        const pct = Number.isFinite(progress) ? Math.max(0, Math.min(1, progress)) : 0;
        const timeUs = Number.isFinite(time) ? time : 0;
        self.postMessage({ id, type: "progress", progress: pct, timeUs });
      });

      const exitCode = core.exec(
        "-hide_banner", "-loglevel", "error",
        "-i", inPath,
        "-map", "0:v:0", "-map", `0:a:${audioIndex}?`,
        "-c:v", "copy",
        "-c:a", "aac", "-ac", "2", "-b:a", "192k",
        "-movflags", "+faststart",
        outPath,
      );

      if (exitCode !== 0) {
        const detail = logs.slice(-5).join(" ").trim();
        throw new Error(
          detail
            ? `In-browser remux failed (code ${exitCode}): ${detail}`
            : `In-browser remux failed (exit code ${exitCode}).`,
        );
      }

      const outBytes = copyOutputFile(core, outPath);
      if (!outBytes) {
        throw new Error("In-browser remux produced an empty MP4 output.");
      }
      return { result: { outBytes, outFileName }, transfer: [outBytes.buffer] };
    });
  } finally {
    resetCoreHandlers(core, outPath);
  }
}

async function runExtractAudioPcm8k(args) {
  const source = buildSourceDescriptor(args);
  const startSec = Number.isFinite(args?.startSec) && args.startSec > 0 ? args.startSec : 0;
  const durationSec =
    Number.isFinite(args?.durationSec) && args.durationSec > 0 ? args.durationSec : 480;
  const outPath = uniqueTempPath("notflix_pcm", ".pcm");

  const core = await loadCore();
  const logs = [];
  let liveDurationSec = 0;

  try {
    return await withMountedInput(core, source, (inPath) => {
      core.reset();
      attachStderrLogger(core, logs, {
        maxLogs: 80,
        onDuration: (d) => {
          if (!liveDurationSec) liveDurationSec = d;
        },
      });
      core.setProgress(() => {});

      const ffArgs = ["-hide_banner", "-loglevel", "info"];
      if (startSec > 0.5) ffArgs.push("-ss", startSec.toFixed(3));
      ffArgs.push(
        "-i", inPath,
        "-t", durationSec.toFixed(3),
        "-vn", "-sn", "-dn",
        "-ac", "1", "-ar", "8000", "-f", "s16le",
        outPath,
      );

      const exitCode = core.exec(...ffArgs);
      const parsedDur = liveDurationSec || parseFfmpegDurationSec(logs);
      const pcmI16Le = copyOutputFile(core, outPath);

      if (exitCode !== 0 || !pcmI16Le) {
        const detail = logs.slice(-6).join(" ").trim() || `FFmpeg exited with code ${exitCode}`;
        return { result: { pcmI16Le: null, durationSec: parsedDur, error: detail }, transfer: [] };
      }
      return { result: { pcmI16Le, durationSec: parsedDur }, transfer: [pcmI16Le.buffer] };
    });
  } finally {
    resetCoreHandlers(core, outPath);
  }
}

async function runExtractVisualRgb24(args) {
  const source = buildSourceDescriptor(args);
  const startSec = Number.isFinite(args?.startSec) && args.startSec > 0 ? args.startSec : 0;
  const durationSec =
    Number.isFinite(args?.durationSec) && args.durationSec > 0 ? args.durationSec : 480;
  const width = Math.max(2, Math.round(Number(args?.width) || 16));
  const height = Math.max(2, Math.round(Number(args?.height) || 12));
  const fps = Number.isFinite(args?.fps) && args.fps > 0 ? args.fps : 1;
  const minBytes = 10 * width * height * 3;
  const outPath = uniqueTempPath("notflix_rgb", ".raw");

  const core = await loadCore();
  const logs = [];
  let liveDurationSec = 0;

  try {
    return await withMountedInput(core, source, (inPath) => {
      const runPass = (keyframeOnly) => {
        safeUnlink(core, outPath);
        core.reset();
        attachStderrLogger(core, logs, {
          maxLogs: 80,
          onDuration: (d) => {
            if (!liveDurationSec) liveDurationSec = d;
          },
        });
        core.setProgress(() => {});

        const ffArgs = ["-hide_banner", "-loglevel", "info"];
        if (startSec > 0.5) ffArgs.push("-ss", startSec.toFixed(3));
        if (keyframeOnly) ffArgs.push("-skip_frame", "nokey");
        ffArgs.push(
          "-i", inPath,
          "-t", durationSec.toFixed(3),
          "-an", "-sn", "-dn",
          "-vf", `fps=${fps},scale=${width}:${height}:flags=fast_bilinear`,
          "-pix_fmt", "rgb24", "-f", "rawvideo",
          outPath,
        );
        const exitCode = core.exec(...ffArgs);
        return { exitCode, bytes: copyOutputFile(core, outPath) };
      };

      let best = runPass(true);
      if (!best.bytes || best.bytes.byteLength < minBytes) {
        const fullPass = runPass(false);
        if (fullPass.bytes && (!best.bytes || fullPass.bytes.byteLength >= best.bytes.byteLength)) {
          best = fullPass;
        }
      }

      const parsedDur = liveDurationSec || parseFfmpegDurationSec(logs);
      const stepSec = 1 / fps;

      if (!best.bytes) {
        const detail = logs.slice(-6).join(" ").trim() || `FFmpeg exited with code ${best.exitCode}`;
        return {
          result: { rgb24: null, durationSec: parsedDur, stepSec, error: detail },
          transfer: [],
        };
      }
      return { result: { rgb24: best.bytes, durationSec: parsedDur, stepSec }, transfer: [best.bytes.buffer] };
    });
  } finally {
    resetCoreHandlers(core, outPath);
  }
}

// --- Message dispatcher ---

if (typeof self !== "undefined") {
  self.onmessage = async (event) => {
    const { id, op, args } = event.data || {};
    try {
      let outcome;
      switch (op) {
        case "preload":
          await loadCore();
          outcome = { result: { loaded: true }, transfer: [] };
          break;
        case "remux":
          outcome = await runRemux(id, args);
          break;
        case "extractAudioPcm8k":
          outcome = await runExtractAudioPcm8k(args);
          break;
        case "extractVisualRgb24":
          outcome = await runExtractVisualRgb24(args);
          break;
        default:
          throw new Error(`Unknown ffmpeg-worker op: ${String(op)}`);
      }
      self.postMessage({ id, ok: true, result: outcome.result }, outcome.transfer || []);
    } catch (err) {
      self.postMessage({ id, ok: false, error: err?.message || String(err) });
    }
  };
}
