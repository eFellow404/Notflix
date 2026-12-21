// Browser-side intro & outro detection (chapters, 8 kHz audio FFT/Chroma, visual fallback).
// Runs entirely in the client via wasm-worker.js, ffmpeg-worker, WebAudio, <video>, and <canvas>.

import { wasmCall } from "./crypto.js";
import { inspectVideoHeader, seekVideoTo, withOffscreenVideo } from "./client-media-video.js";
import { extractAudioPcm8kViaFfmpeg, extractVisualRgb24ViaFfmpeg } from "./client-remux.js";

const AUDIO_SCAN_MAX_SEC = 480; // opening 8 minutes
const OUTRO_SCAN_MAX_SEC = 240; // final 4 minutes
const MIN_OUTRO_EPISODE_SEC = 300; // only scan tail audio for episodes >= 5 min
const AUDIO_TARGET_RATE = 8000;
const VISUAL_SCAN_MAX_SEC = 480;
const VISUAL_W = 16;
const VISUAL_H = 12;
const VISUAL_STEP_SEC = 1.0;
const MAX_WEBAUDIO_FALLBACK_BYTES = 200 * 1024 * 1024;
const OUTRO_REF_SAMPLE_THRESHOLD = 6;
const OUTRO_REF_SAMPLE_COUNT = 5;

const INTRO_CHAPTER_RE =
  /(?:^|[\s\-_:/(\[])(?:intro(?:duction)?|opening(?:\s+(?:credits?|titles?|theme|sequence))?|main\s+titles?|title\s+sequence|theme\s+song|op(?:\s*\d+)?)(?:$|[\s\-_:/)\]])/i;
const OUTRO_CHAPTER_RE =
  /(?:^|[\s\-_:/(\[])(?:(?:end|closing)[\s\-_]+(?:credits?|titles?|theme)|credits?|ending(?:[\s\-_]+(?:credits?|titles?|theme|sequence))?|closing(?:[\s\-_]+(?:credits?|titles?|theme|sequence))?|outro|ed(?:\s*\d+)?|next[\s\-_]+(?:time|episode)|preview|epilogue)(?:$|[\s\-_:/)\]])/i;

const round2 = (n) => Math.round(n * 100) / 100;
const isPosNum = (v) => Number.isFinite(v) && v > 0;
const toTransferableBytes = (u8) => {
  if (!(u8 instanceof Uint8Array)) return new Uint8Array(u8);
  return u8.byteOffset === 0 && u8.byteLength === u8.buffer.byteLength ? u8 : u8.slice();
};

const makeEmptyFeature = (overrides = {}) => ({
  episode_id: "", season: 1, duration_sec: 0, chapter_intro: null, chapter_outro: null,
  audio_fp: null, rms_envelope: null, rms_step_sec: null,
  visual_fp: null, tail_audio_fp: null, tail_visual_fp: null, subtitle_vtts: [], ...overrides,
});

const makeEmptyResult = (probedChapters = null) => ({
  intro_start_sec: null, intro_end_sec: null, intro_confidence: null,
  intro_source: null, outro_start_sec: null, outro_source: null, probed_chapters: probedChapters,
});

function maybeSetDuration(feature, candidate) {
  if (!feature.duration_sec && isPosNum(candidate)) feature.duration_sec = candidate;
}

async function analyzeAudioPcmSafe(episodeId, pcmI16Le, durationSec, offsetSec, label) {
  try {
    const pcmBytes = toTransferableBytes(pcmI16Le);
    const res = await wasmCall("analyzeAudioPcm", { episodeId, pcmI16Le: pcmBytes, durationSec, offsetSec }, [pcmBytes.buffer]);
    return res && typeof res === "object" ? res : null;
  } catch (err) {
    console.warn(`[notflix-intros] ${label} for ${episodeId}:`, err);
    return null;
  }
}

async function runWasmSeasonDetect(features, label) {
  try {
    return normalizeIntroResultMap(await wasmCall("detectSeasonIntros", { features }));
  } catch (err) {
    console.warn(`[notflix-intros] ${label}:`, err);
    return new Map();
  }
}

// --- Normalization & chapter classification (exported for unit tests) ---

export function normalizeIntroResultMap(rawResult) {
  const map = new Map();
  if (!rawResult) return map;
  const entries = Array.isArray(rawResult)
    ? rawResult
    : Array.isArray(rawResult.results)
      ? rawResult.results
      : Array.isArray(rawResult.episodes)
        ? rawResult.episodes
        : Object.entries(rawResult).map(([episode_id, val]) => ({
            episode_id, ...(val && typeof val === "object" ? val : {}),
          }));
  for (const item of entries) {
    const id = item?.episode_id ?? item?.id;
    if (!id) continue;
    map.set(String(id), {
      intro_start_sec: item.intro_start_sec ?? item.intro?.start_sec ?? null,
      intro_end_sec: item.intro_end_sec ?? item.intro?.end_sec ?? null,
      intro_confidence: item.intro_confidence ?? item.intro?.confidence ?? null,
      intro_source: item.intro_source ?? item.intro?.source ?? null,
      outro_start_sec: item.outro_start_sec ?? item.outro?.start_sec ?? null,
      outro_source: item.outro_source ?? item.outro?.source ?? null,
      probed_chapters: null,
    });
  }
  return map;
}

export function pickChapterSpans(chapters, durationSec) {
  let chapter_intro = null;
  let chapter_outro = null;
  if (!Array.isArray(chapters) || chapters.length === 0) return { chapter_intro, chapter_outro };

  const dur = Number(durationSec) || 0;
  for (let i = 0; i < chapters.length; i++) {
    const ch = chapters[i];
    const title = String(ch?.title || "").trim();
    const start = Number(ch?.start_sec);
    if (!title || !Number.isFinite(start) || start < 0) continue;

    const rawEnd = ch?.end_sec != null ? Number(ch.end_sec) : null;
    const nextStart = i + 1 < chapters.length ? Number(chapters[i + 1]?.start_sec) : null;
    const end =
      rawEnd !== null && Number.isFinite(rawEnd) && rawEnd > start ? rawEnd
        : nextStart !== null && Number.isFinite(nextStart) && nextStart > start ? nextStart
          : dur > start ? dur : null;

    if (!chapter_intro && INTRO_CHAPTER_RE.test(title) && end !== null) {
      const len = end - start;
      if (len >= 12 && len <= 180 && start <= 600 && (dur <= 0 || start <= dur * 0.45)) {
        chapter_intro = { start_sec: round2(start), end_sec: round2(end), confidence: 0.96, source: "chapters" };
      }
    }
    const lower = title.toLowerCase();
    if (
      !chapter_outro && OUTRO_CHAPTER_RE.test(title) &&
      !lower.includes("opening") && !lower.includes("intro") && !lower.includes("cold open") &&
      start > 30 && (dur <= 0 || (start >= dur * 0.55 && start < dur - 2))
    ) {
      const outroEnd = end !== null && end > start ? end : dur > start ? dur : start + 60;
      chapter_outro = { start_sec: round2(start), end_sec: round2(outroEnd), confidence: 0.95, source: "chapters" };
    }
  }
  return { chapter_intro, chapter_outro };
}

// --- Media signal extractors (WebAudio fallback & visual RGB24 sampling) ---

async function extractOpeningAudioViaWebAudio(fileOrBlob, maxSec = AUDIO_SCAN_MAX_SEC) {
  if (!(fileOrBlob instanceof Blob) || fileOrBlob.size > MAX_WEBAUDIO_FALLBACK_BYTES) return null;
  const AudioCtx = globalThis.AudioContext || globalThis.webkitAudioContext;
  const OfflineCtx = globalThis.OfflineAudioContext || globalThis.webkitOfflineAudioContext;
  if (!AudioCtx || !OfflineCtx) return null;

  const ctx = new AudioCtx();
  try {
    const decoded = await ctx.decodeAudioData(await fileOrBlob.arrayBuffer());
    const scanSec = Math.min(decoded.duration, maxSec);
    const frameCount = Math.floor(scanSec * AUDIO_TARGET_RATE);
    if (frameCount <= 0) return null;

    const offline = new OfflineCtx(1, frameCount, AUDIO_TARGET_RATE);
    const source = offline.createBufferSource();
    source.buffer = decoded;
    source.connect(offline.destination);
    source.start(0, 0, scanSec);

    const samples = (await offline.startRendering()).getChannelData(0);
    const pcm = new Int16Array(samples.length);
    for (let i = 0; i < samples.length; i++) {
      const s = Math.max(-1, Math.min(1, samples[i]));
      pcm[i] = s < 0 ? Math.round(s * 0x8000) : Math.round(s * 0x7fff);
    }
    return { pcmI16Le: new Uint8Array(pcm.buffer), durationSec: decoded.duration };
  } catch (err) {
    console.warn("[notflix-intros] WebAudio fallback decode failed:", err);
    return null;
  } finally {
    await ctx.close().catch(() => {});
  }
}

async function extractAudioPcm8k(ep, { startSec, durationSec, allowWebAudio, label }) {
  let audio = null;
  try {
    audio = await extractAudioPcm8kViaFfmpeg(ep.fileOrUrl, {
      filename: ep.filename || "", startSec, durationSec,
    });
  } catch (err) {
    console.warn(`[notflix-intros] ${label} for ${ep.id}:`, err);
  }
  if (!audio && allowWebAudio && ep.fileOrUrl instanceof Blob && ep.fileOrUrl.size <= MAX_WEBAUDIO_FALLBACK_BYTES) {
    audio = await extractOpeningAudioViaWebAudio(ep.fileOrUrl, durationSec);
  }
  return audio?.pcmI16Le?.byteLength ? audio : null;
}

async function sampleOpeningVisualRgb24(ep, durationSec, maxSec = VISUAL_SCAN_MAX_SEC) {
  if (!ep?.fileOrUrl) return null;
  const limit = isPosNum(durationSec) ? Math.min(durationSec, maxSec) : maxSec;
  if (Math.floor(limit / VISUAL_STEP_SEC) < 10) return null;
  const frameBytes = VISUAL_W * VISUAL_H * 3;

  try {
    const videoResult = await withOffscreenVideo(ep.fileOrUrl, { preload: "auto" }, async (video) => {
      if (video.videoWidth <= 0 || video.videoHeight <= 0) return null;
      const actualDur = isPosNum(video.duration) ? video.duration : durationSec || limit;
      const count = Math.floor(Math.min(actualDur, maxSec) / VISUAL_STEP_SEC);
      if (count < 10) return null;

      const canvas = Object.assign(document.createElement("canvas"), { width: VISUAL_W, height: VISUAL_H });
      const ctx = canvas.getContext("2d", { willReadFrequently: true });
      if (!ctx) return null;

      const rgb = new Uint8Array(count * frameBytes);
      let goodFrames = 0, failedFrames = 0, firstSeekErr = null;
      for (let i = 0; i < count; i++) {
        const frameStart = i * frameBytes;
        try {
          await seekVideoTo(video, i * VISUAL_STEP_SEC);
          ctx.drawImage(video, 0, 0, VISUAL_W, VISUAL_H);
          const rgba = ctx.getImageData(0, 0, VISUAL_W, VISUAL_H).data;
          for (let p = 0, out = frameStart; p < rgba.length; p += 4) {
            rgb[out++] = rgba[p]; rgb[out++] = rgba[p + 1]; rgb[out++] = rgba[p + 2];
          }
          goodFrames += 1;
        } catch (err) {
          failedFrames += 1;
          if (!firstSeekErr) firstSeekErr = err;
          if (i > 0) rgb.copyWithin(frameStart, frameStart - frameBytes, frameStart);
          if (goodFrames === 0 && failedFrames >= 5) break; // bail early to FFmpeg fallback
        }
      }
      if (failedFrames > 0) {
        console.warn(`[notflix-intros] Offscreen visual sampling had ${failedFrames}/${count} frame error(s) for ${ep.id}:`, firstSeekErr);
      }
      return goodFrames >= 10 ? { rgb24: rgb, durationSec: actualDur, stepSec: VISUAL_STEP_SEC } : null;
    });
    if (videoResult) return videoResult;
  } catch (err) {
    console.warn(`[notflix-intros] Offscreen <video> visual sampling failed for ${ep.id}:`, err);
  }

  try {
    const ffRes = await extractVisualRgb24ViaFfmpeg(ep.fileOrUrl, {
      filename: ep.filename || "", startSec: 0, durationSec: limit, width: VISUAL_W, height: VISUAL_H, fps: 1,
    });
    if (ffRes?.rgb24 && ffRes.rgb24.byteLength >= 10 * frameBytes) {
      return {
        rgb24: ffRes.rgb24,
        durationSec: isPosNum(ffRes.durationSec) ? ffRes.durationSec : durationSec || limit,
        stepSec: isPosNum(ffRes.stepSec) ? ffRes.stepSec : VISUAL_STEP_SEC,
      };
    }
  } catch (err) {
    console.warn(`[notflix-intros] FFmpeg visual fallback failed for ${ep.id}:`, err);
  }
  return null;
}

// --- Pipeline stages: chapters -> opening/tail audio -> visual fallback ---

async function collectChapterFeatures(list, onProgress) {
  const total = list.length;
  const featureById = new Map();
  const bySeason = new Map();
  const probedChaptersById = new Map();

  for (let i = 0; i < total; i++) {
    const ep = list[i];
    const id = String(ep.id);
    const season = ep.season ?? 1;
    let chapters = Array.isArray(ep.chapters) ? ep.chapters : null;
    if (!chapters && ep.fileOrUrl) {
      try {
        const probed = await inspectVideoHeader(ep.fileOrUrl, { filename: ep.filename || "" });
        chapters = Array.isArray(probed?.chapters) ? probed.chapters : [];
        probedChaptersById.set(id, chapters);
      } catch (err) {
        console.warn(`[notflix-intros] Chapter probe failed for ${id}:`, err);
        chapters = [];
      }
    }
    const dur = Number(ep.durationSec) || 0;
    const { chapter_intro, chapter_outro } = pickChapterSpans(chapters || [], dur);
    featureById.set(id, makeEmptyFeature({
      episode_id: id, season, duration_sec: dur, chapter_intro, chapter_outro,
      subtitle_vtts: Array.isArray(ep.subtitleVtts) ? ep.subtitleVtts : [],
    }));
    if (!bySeason.has(season)) bySeason.set(season, []);
    bySeason.get(season).push(ep);
    onProgress?.({ stage: "chapters", current: i + 1, total, episodeId: id });
  }
  return { featureById, bySeason, probedChaptersById };
}

async function runOutroAudioFingerprinting(bySeason, featureById, onProgress) {
  const seasonBatches = [];
  let outroTotal = 0;
  for (const eps of bySeason.values()) {
    const eligible = eps.filter((ep) => {
      const f = featureById.get(String(ep.id));
      return f && !f.chapter_outro && f.duration_sec >= MIN_OUTRO_EPISODE_SEC && ep.fileOrUrl;
    });
    if (eligible.length >= 2) { seasonBatches.push(eligible); outroTotal += eligible.length; }
  }
  if (outroTotal === 0) return;

  let outroDone = 0;
  const scanBatch = async (eps) => {
    for (const ep of eps) {
      const feature = featureById.get(String(ep.id));
      const dur = feature.duration_sec;
      const tailStart = Math.max(0, dur - OUTRO_SCAN_MAX_SEC);
      const audio = await extractAudioPcm8k(ep, {
        startSec: tailStart, durationSec: OUTRO_SCAN_MAX_SEC,
        allowWebAudio: false, label: "Tail outro audio extraction failed",
      });
      if (audio) {
        const analysis = await analyzeAudioPcmSafe(feature.episode_id, audio.pcmI16Le, dur, tailStart, "Tail outro audio analysis failed");
        feature.tail_audio_fp = analysis?.fingerprint || null;
      }
      outroDone += 1;
      onProgress?.({ stage: "outro", current: outroDone, total: outroTotal, episodeId: feature.episode_id });
    }
  };

  for (const eligible of seasonBatches) {
    if (eligible.length <= OUTRO_REF_SAMPLE_THRESHOLD) { await scanBatch(eligible); continue; }
    const sampleEps = eligible.slice(0, OUTRO_REF_SAMPLE_COUNT);
    await scanBatch(sampleEps);
    const sampleFeatures = sampleEps
      .map((ep) => featureById.get(String(ep.id)))
      .filter((f) => f?.tail_audio_fp)
      .map((f) => makeEmptyFeature({
        episode_id: f.episode_id, season: f.season, duration_sec: f.duration_sec,
        tail_audio_fp: f.tail_audio_fp, subtitle_vtts: f.subtitle_vtts,
      }));
    const sampleMap = sampleFeatures.length >= 2
      ? await runWasmSeasonDetect(sampleFeatures, "Outro reference sample detection failed")
      : new Map();
    if (!Array.from(sampleMap.values()).some((e) => e.outro_start_sec != null)) {
      outroTotal = Math.max(outroDone, outroTotal - (eligible.length - sampleEps.length));
      continue;
    }
    await scanBatch(eligible.slice(OUTRO_REF_SAMPLE_COUNT));
  }
}

async function runAudioFingerprinting(list, featureById, bySeason, { enableOutroAudio = true, onProgress = null } = {}) {
  const total = list.length;
  for (let i = 0; i < total; i++) {
    const ep = list[i];
    const feature = featureById.get(String(ep.id));
    if (!feature.chapter_intro && ep.fileOrUrl) {
      const audio = await extractAudioPcm8k(ep, {
        startSec: 0, durationSec: AUDIO_SCAN_MAX_SEC,
        allowWebAudio: true, label: "FFmpeg opening audio extraction failed",
      });
      if (audio) {
        maybeSetDuration(feature, audio.durationSec);
        const analysis = await analyzeAudioPcmSafe(feature.episode_id, audio.pcmI16Le, feature.duration_sec, 0, "WASM audio analysis failed");
        feature.audio_fp = analysis?.fingerprint || null;
        if (analysis) {
          feature.rms_envelope = Array.isArray(analysis.rms_envelope) ? analysis.rms_envelope : null;
          feature.rms_step_sec = Number.isFinite(analysis.rms_step_sec) ? analysis.rms_step_sec : null;
        }
      }
    }
    onProgress?.({ stage: "audio", current: i + 1, total, episodeId: feature.episode_id });
  }
  if (enableOutroAudio !== false) await runOutroAudioFingerprinting(bySeason, featureById, onProgress);
}

async function runVisualFallback(list, featureById, bySeason, resultMap, onProgress) {
  const missingSeasons = new Set();
  for (const [season, eps] of bySeason.entries()) {
    if (eps.length < 2) continue;
    const matched = eps.filter((ep) => {
      const r = resultMap.get(String(ep.id));
      return r && r.intro_start_sec !== null && r.intro_end_sec !== null;
    }).length;
    if (matched < Math.max(1, Math.floor(eps.length / 2))) missingSeasons.add(season);
  }
  const targets = list.filter((ep) => {
    const f = featureById.get(String(ep.id));
    return missingSeasons.has(ep.season ?? 1) && f && !f.chapter_intro && ep.fileOrUrl;
  });
  if (targets.length === 0) return resultMap;

  for (let i = 0; i < targets.length; i++) {
    const ep = targets[i];
    const feature = featureById.get(String(ep.id));
    const sampled = await sampleOpeningVisualRgb24(ep, feature.duration_sec);
    if (sampled?.rgb24) {
      maybeSetDuration(feature, sampled.durationSec);
      try {
        const rgbBytes = toTransferableBytes(sampled.rgb24);
        feature.visual_fp = await wasmCall("analyzeVisualRgb24", {
          episodeId: feature.episode_id, rgb24: rgbBytes,
          stepSec: sampled.stepSec || VISUAL_STEP_SEC, durationSec: feature.duration_sec, offsetSec: 0,
        }, [rgbBytes.buffer]);
      } catch (err) {
        console.warn(`[notflix-intros] WASM visual analysis failed for ${feature.episode_id}:`, err);
        feature.visual_fp = null;
      }
    }
    onProgress?.({ stage: "visual", current: i + 1, total: targets.length, episodeId: feature.episode_id });
  }
  return runWasmSeasonDetect(Array.from(featureById.values()), "WASM visual season detection failed");
}

// --- Public orchestrator ---

export async function runBrowserIntroDetection(
  episodes,
  { onProgress = null, enableAudio = true, enableOutroAudio = true, enableVisualFallback = true } = {},
) {
  const list = Array.isArray(episodes) ? episodes : [];
  if (list.length === 0) return new Map();

  const { featureById, bySeason, probedChaptersById } = await collectChapterFeatures(list, onProgress);
  if (enableAudio) {
    await runAudioFingerprinting(list, featureById, bySeason, { enableOutroAudio, onProgress });
  }
  let resultMap = await runWasmSeasonDetect(Array.from(featureById.values()), "WASM season intro detection failed");
  if (enableVisualFallback) {
    resultMap = await runVisualFallback(list, featureById, bySeason, resultMap, onProgress);
  }
  for (const ep of list) {
    const id = String(ep.id);
    if (!probedChaptersById.has(id)) continue;
    const probed = probedChaptersById.get(id);
    if (resultMap.has(id)) resultMap.get(id).probed_chapters = probed;
    else resultMap.set(id, makeEmptyResult(probed));
  }
  return resultMap;
}
