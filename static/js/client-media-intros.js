// Browser-side intro & outro detection (chapters, 8 kHz audio FFT/Chroma, visual fallback).
// Runs entirely in the client via wasm-worker.js, WebAudio, <video>, and <canvas>.

import { wasmCall } from "./crypto.js";
import { inspectVideoHeader, seekVideoTo, withOffscreenVideo } from "./client-media-video.js";

const MAX_AUDIO_DECODE_FILE_BYTES = 500 * 1024 * 1024; // 500 MiB AudioContext safety cap
const AUDIO_SCAN_MAX_SEC = 480; // opening 8 minutes
const AUDIO_TARGET_RATE = 8000;
const VISUAL_SCAN_MAX_SEC = 300; // opening 5 minutes
const VISUAL_W = 16;
const VISUAL_H = 12;
const VISUAL_STEP_SEC = 1.0;

const INTRO_CHAPTER_RE =
  /(?:^|[\s\-_:/(\[])(?:intro(?:duction)?|opening(?:\s+(?:credits?|titles?|theme|sequence))?|main\s+titles?|title\s+sequence|theme\s+song|op(?:\s*\d+)?)(?:$|[\s\-_:/)\]])/i;
const OUTRO_CHAPTER_RE =
  /(?:^|[\s\-_:/(\[])(?:(?:end|closing)[\s\-_]+(?:credits?|titles?|theme)|credits?|ending(?:[\s\-_]+(?:credits?|titles?|theme|sequence))?|closing(?:[\s\-_]+(?:credits?|titles?|theme|sequence))?|outro|ed(?:\s*\d+)?|next[\s\-_]+(?:time|episode)|preview|epilogue)(?:$|[\s\-_:/)\]])/i;

async function extractOpeningAudioPcm8k(fileOrBlob, maxSec = AUDIO_SCAN_MAX_SEC) {
  if (!(fileOrBlob instanceof Blob) || fileOrBlob.size > MAX_AUDIO_DECODE_FILE_BYTES) {
    return null;
  }
  const AudioCtx = globalThis.AudioContext || globalThis.webkitAudioContext;
  const OfflineCtx = globalThis.OfflineAudioContext || globalThis.webkitOfflineAudioContext;
  if (!AudioCtx || !OfflineCtx) return null;

  const ctx = new AudioCtx();
  try {
    const rawBuf = await fileOrBlob.arrayBuffer();
    const decoded = await ctx.decodeAudioData(rawBuf);
    const scanSec = Math.min(decoded.duration, maxSec);
    const frameCount = Math.floor(scanSec * AUDIO_TARGET_RATE);
    if (frameCount <= 0) return null;

    const offline = new OfflineCtx(1, frameCount, AUDIO_TARGET_RATE);
    const source = offline.createBufferSource();
    source.buffer = decoded;
    source.connect(offline.destination);
    source.start(0, 0, scanSec);

    const rendered = await offline.startRendering();
    const samples = rendered.getChannelData(0);
    const pcm = new Int16Array(samples.length);
    for (let i = 0; i < samples.length; i++) {
      const s = Math.max(-1, Math.min(1, samples[i]));
      pcm[i] = s < 0 ? Math.round(s * 0x8000) : Math.round(s * 0x7fff);
    }
    return {
      pcmI16Le: new Uint8Array(pcm.buffer),
      durationSec: decoded.duration,
    };
  } catch {
    return null;
  } finally {
    await ctx.close().catch(() => {});
  }
}

async function sampleOpeningVisualRgb24(fileOrUrl, durationSec, maxSec = VISUAL_SCAN_MAX_SEC) {
  if (!fileOrUrl) return null;
  const limit =
    Number.isFinite(durationSec) && durationSec > 0 ? Math.min(durationSec, maxSec) : maxSec;
  if (Math.floor(limit / VISUAL_STEP_SEC) < 10) return null;

  try {
    return await withOffscreenVideo(fileOrUrl, { preload: "auto" }, async (video) => {
      if (video.videoWidth <= 0 || video.videoHeight <= 0) return null;

      const actualDur =
        Number.isFinite(video.duration) && video.duration > 0 ? video.duration : durationSec || limit;
      const actualCount = Math.floor(Math.min(actualDur, maxSec) / VISUAL_STEP_SEC);
      if (actualCount < 10) return null;

      const canvas = document.createElement("canvas");
      canvas.width = VISUAL_W;
      canvas.height = VISUAL_H;
      const ctx = canvas.getContext("2d", { willReadFrequently: true });
      if (!ctx) return null;

      const rgb = new Uint8Array(actualCount * VISUAL_W * VISUAL_H * 3);
      let writeOffset = 0;

      for (let i = 0; i < actualCount; i++) {
        await seekVideoTo(video, i * VISUAL_STEP_SEC);
        ctx.drawImage(video, 0, 0, VISUAL_W, VISUAL_H);
        const rgba = ctx.getImageData(0, 0, VISUAL_W, VISUAL_H).data;
        for (let p = 0; p < rgba.length; p += 4) {
          rgb[writeOffset++] = rgba[p];
          rgb[writeOffset++] = rgba[p + 1];
          rgb[writeOffset++] = rgba[p + 2];
        }
      }

      return { rgb24: rgb, durationSec: actualDur };
    });
  } catch {
    return null;
  }
}

function normalizeIntroResultMap(rawResult) {
  const map = new Map();
  if (!rawResult) return map;

  const entries = Array.isArray(rawResult)
    ? rawResult
    : Array.isArray(rawResult.results)
      ? rawResult.results
      : Array.isArray(rawResult.episodes)
        ? rawResult.episodes
        : Object.entries(rawResult).map(([episode_id, val]) => ({
            episode_id,
            ...(val && typeof val === "object" ? val : {}),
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
    });
  }
  return map;
}

function pickChapterSpans(chapters, durationSec) {
  let chapter_intro = null;
  let chapter_outro = null;
  if (!Array.isArray(chapters) || chapters.length === 0) {
    return { chapter_intro, chapter_outro };
  }
  const dur = Number(durationSec) || 0;
  for (let i = 0; i < chapters.length; i++) {
    const ch = chapters[i];
    const title = String(ch?.title || "").trim();
    const start = Number(ch?.start_sec);
    if (!title || !Number.isFinite(start) || start < 0) continue;
    const rawEnd = ch?.end_sec !== null && ch?.end_sec !== undefined ? Number(ch.end_sec) : null;
    const nextStart = i + 1 < chapters.length ? Number(chapters[i + 1]?.start_sec) : null;
    const end =
      rawEnd !== null && Number.isFinite(rawEnd) && rawEnd > start
        ? rawEnd
        : nextStart !== null && Number.isFinite(nextStart) && nextStart > start
          ? nextStart
          : dur > start
            ? dur
            : null;
    if (!chapter_intro && INTRO_CHAPTER_RE.test(title) && end !== null) {
      const len = end - start;
      if (len >= 12 && len <= 180 && start <= 600 && (dur <= 0 || start <= dur * 0.45)) {
        chapter_intro = {
          start_sec: Math.round(start * 100) / 100,
          end_sec: Math.round(end * 100) / 100,
          confidence: 0.96,
          source: "chapters",
        };
      }
    }
    const lower = title.toLowerCase();
    if (
      !chapter_outro &&
      OUTRO_CHAPTER_RE.test(title) &&
      !lower.includes("opening") &&
      !lower.includes("intro") &&
      !lower.includes("cold open")
    ) {
      if (start > 30 && (dur <= 0 || (start >= dur * 0.55 && start < dur - 2))) {
        chapter_outro = {
          start_sec: Math.round(start * 100) / 100,
          end_sec: Math.round((end !== null && end > start ? end : dur > start ? dur : start + 60) * 100) / 100,
          confidence: 0.95,
          source: "chapters",
        };
      }
    }
  }
  return { chapter_intro, chapter_outro };
}

async function collectChapterFeatures(list, onProgress) {
  const total = list.length;
  const featureById = new Map();
  const bySeason = new Map();

  for (let i = 0; i < total; i++) {
    const ep = list[i];
    const season = ep.season ?? 1;
    let chapters = Array.isArray(ep.chapters) ? ep.chapters : null;
    if (!chapters && ep.fileOrUrl instanceof Blob) {
      const probed = await inspectVideoHeader(ep.fileOrUrl).catch(() => ({ chapters: [] }));
      chapters = probed.chapters || [];
    }
    const dur = Number(ep.durationSec) || 0;
    const { chapter_intro, chapter_outro } = pickChapterSpans(chapters || [], dur);
    const feature = {
      episode_id: String(ep.id),
      season,
      duration_sec: dur,
      chapter_intro,
      chapter_outro,
      audio_fp: null,
      rms_envelope: null,
      rms_step_sec: null,
      visual_fp: null,
      tail_audio_fp: null,
      tail_visual_fp: null,
      subtitle_vtts: Array.isArray(ep.subtitleVtts) ? ep.subtitleVtts : [],
    };
    featureById.set(feature.episode_id, feature);
    if (!bySeason.has(season)) bySeason.set(season, []);
    bySeason.get(season).push(ep);
    onProgress?.({ stage: "chapters", current: i + 1, total, episodeId: feature.episode_id });
  }

  return { featureById, bySeason };
}

async function runAudioFingerprinting(list, featureById, onProgress) {
  const total = list.length;
  for (let i = 0; i < total; i++) {
    const ep = list[i];
    const feature = featureById.get(String(ep.id));
    if (
      !feature.chapter_intro &&
      ep.fileOrUrl instanceof Blob &&
      ep.fileOrUrl.size <= MAX_AUDIO_DECODE_FILE_BYTES
    ) {
      const audio = await extractOpeningAudioPcm8k(ep.fileOrUrl);
      if (audio) {
        if (!feature.duration_sec && audio.durationSec) {
          feature.duration_sec = audio.durationSec;
        }
        try {
          const analysis = await wasmCall(
            "analyzeAudioPcm",
            {
              episodeId: feature.episode_id,
              pcmI16Le: audio.pcmI16Le,
              durationSec: feature.duration_sec,
              offsetSec: 0,
            },
            [audio.pcmI16Le.buffer],
          );
          if (analysis && typeof analysis === "object") {
            feature.audio_fp = analysis.fingerprint || null;
            feature.rms_envelope = Array.isArray(analysis.rms_envelope)
              ? analysis.rms_envelope
              : null;
            feature.rms_step_sec = Number.isFinite(analysis.rms_step_sec)
              ? analysis.rms_step_sec
              : null;
          }
        } catch {
          feature.audio_fp = null;
        }
      }
    }
    onProgress?.({ stage: "audio", current: i + 1, total, episodeId: feature.episode_id });
  }
}

async function runVisualFallback(list, featureById, bySeason, resultMap, onProgress) {
  const missingSeasons = [];
  for (const [season, eps] of bySeason.entries()) {
    if (eps.length < 2) continue;
    const hasIntro = eps.some((ep) => {
      const r = resultMap.get(String(ep.id));
      return r && r.intro_start_sec !== null && r.intro_end_sec !== null;
    });
    if (!hasIntro) missingSeasons.push(season);
  }
  if (missingSeasons.length === 0) return resultMap;

  const targets = list.filter((ep) => missingSeasons.includes(ep.season ?? 1));
  for (let i = 0; i < targets.length; i++) {
    const ep = targets[i];
    const feature = featureById.get(String(ep.id));
    const sampled = await sampleOpeningVisualRgb24(ep.fileOrUrl, feature.duration_sec);
    if (sampled) {
      if (!feature.duration_sec && sampled.durationSec) {
        feature.duration_sec = sampled.durationSec;
      }
      try {
        feature.visual_fp = await wasmCall(
          "analyzeVisualRgb24",
          {
            episodeId: feature.episode_id,
            rgb24: sampled.rgb24,
            stepSec: VISUAL_STEP_SEC,
            durationSec: feature.duration_sec,
            offsetSec: 0,
          },
          [sampled.rgb24.buffer],
        );
      } catch {
        feature.visual_fp = null;
      }
    }
    onProgress?.({
      stage: "visual",
      current: i + 1,
      total: targets.length,
      episodeId: feature.episode_id,
    });
  }

  return normalizeIntroResultMap(
    await wasmCall("detectSeasonIntros", {
      features: Array.from(featureById.values()),
    }).catch(() => []),
  );
}

export async function runBrowserIntroDetection(
  episodes,
  { onProgress = null, enableAudio = true, enableVisualFallback = true } = {},
) {
  const list = Array.isArray(episodes) ? episodes : [];
  if (list.length === 0) return new Map();

  // Stage 1: chapters (reuse pre-extracted or slice container bytes).
  const { featureById, bySeason } = await collectChapterFeatures(list, onProgress);

  // Stage 2: opening 8-min 8 kHz mono audio fingerprinting via WebAudio + WASM.
  if (enableAudio) {
    await runAudioFingerprinting(list, featureById, onProgress);
  }

  // Stage 3: cross-episode matching + silence/subtitle refinement.
  let resultMap = normalizeIntroResultMap(
    await wasmCall("detectSeasonIntros", { features: Array.from(featureById.values()) }).catch(
      () => [],
    ),
  );

  // Stage 4: visual fallback for multi-episode seasons with no intro detected yet.
  if (enableVisualFallback) {
    resultMap = await runVisualFallback(list, featureById, bySeason, resultMap, onProgress);
  }

  return resultMap;
}
