// Module Web Worker hosting Notflix's post-quantum crypto and media intelligence WASM module.

let wasmModPromise = null;

function asUint8Array(value) {
  if (value instanceof Uint8Array) return value;
  if (value instanceof ArrayBuffer) return new Uint8Array(value);
  if (ArrayBuffer.isView(value)) {
    return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
  }
  throw new TypeError("Expected Uint8Array or ArrayBuffer");
}

function parseJsonResult(raw, op) {
  if (raw === null || raw === undefined) return null;
  if (typeof raw !== "string") return raw;
  try {
    return JSON.parse(raw);
  } catch (err) {
    throw new Error(`Invalid JSON returned by WASM op "${op}": ${err.message}`);
  }
}

async function ensureWasm() {
  if (!wasmModPromise) {
    wasmModPromise = (async () => {
      const mod = await import("/static/wasm/notflix_wasm.js");
      if (typeof mod.default === "function") {
        await mod.default();
      }
      return mod;
    })().catch((err) => {
      wasmModPromise = null;
      throw err;
    });
  }
  return wasmModPromise;
}

async function dispatch(op, args = {}) {
  const wasm = await ensureWasm();
  switch (op) {
    case "deriveKeys": {
      const { password, saltB64, mCost, tCost, pCost } = args;
      return parseJsonResult(
        wasm.derive_password_keys(password, saltB64, mCost, tCost, pCost),
        op,
      );
    }
    case "generateIdentity":
      return parseJsonResult(wasm.generate_identity_keypair(), op);
    case "encapsulate":
      return parseJsonResult(wasm.hybrid_encapsulate(args.recipientPubB64), op);
    case "decapsulate":
      return wasm.hybrid_decapsulate(args.privateBundleB64, args.kemCiphertextB64);
    case "orderPaths":
      return parseJsonResult(wasm.order_episode_paths(JSON.stringify(args.entries)), op);
    case "srtToVtt":
      return wasm.convert_srt_to_vtt_bytes(asUint8Array(args.bytes));
    case "parseSubtitleMeta":
      return parseJsonResult(
        wasm.parse_subtitle_meta(args.videoRelPath, args.subRelPath),
        op,
      );
    case "extractChapters":
      return parseJsonResult(
        wasm.extract_chapters_from_bytes(asUint8Array(args.bytes), args.ext),
        op,
      );
    case "inspectAudioCodecs":
      return parseJsonResult(
        wasm.inspect_audio_codecs_from_bytes(asUint8Array(args.bytes), args.ext),
        op,
      );
    case "analyzeAudioPcm":
      return parseJsonResult(
        wasm.analyze_audio_pcm_8khz(
          args.episodeId,
          asUint8Array(args.pcmI16Le),
          args.durationSec,
          args.offsetSec,
        ),
        op,
      );
    case "analyzeVisualRgb24":
      return parseJsonResult(
        wasm.analyze_visual_rgb24(
          args.episodeId,
          asUint8Array(args.rgb24),
          args.stepSec,
          args.durationSec,
          args.offsetSec,
        ),
        op,
      );
    case "detectSeasonIntros":
      return parseJsonResult(
        wasm.detect_season_intros_and_outros(JSON.stringify(args.features)),
        op,
      );
    case "buildPosterQueries":
      return parseJsonResult(wasm.build_poster_search_queries(args.rawTitle), op);
    case "pickTvmazePoster": {
      const jsonStr =
        typeof args.tvmazeJson === "string"
          ? args.tvmazeJson
          : JSON.stringify(args.tvmazeJson);
      return parseJsonResult(wasm.pick_best_tvmaze_poster(jsonStr, args.rawTitle), op);
    }
    default:
      throw new Error(`Unknown WASM worker op: ${op}`);
  }
}

self.onmessage = async (event) => {
  const { id, op, args } = event.data || {};
  try {
    const result = await dispatch(op, args);
    self.postMessage({ id, ok: true, result });
  } catch (err) {
    self.postMessage({
      id,
      ok: false,
      error: err?.message || String(err),
    });
  }
};
