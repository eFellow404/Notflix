// Unit & WASM integration tests for static/js/container-probe.js,
// static/js/client-media-video.js, static/js/client-media-intros.js,
// static/js/ffmpeg-vfs.js, static/js/ffmpeg-worker.js, and static/js/upload-files.js.

import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";

import { WASM_DIR, concatBytes, ensureWebCrypto } from "./helpers.mjs";

ensureWebCrypto();

// Load & initialize the real compiled Rust WASM binary synchronously in Node!
const wasmMod = await import("../../static/wasm/notflix_wasm.js");
const wasmBytes = fs.readFileSync(path.join(WASM_DIR, "notflix_wasm_bg.wasm"));
wasmMod.initSync({ module: wasmBytes });

// Install a lightweight Worker shim backed by the real WASM module so inspectVideoHeader
// can execute end-to-end via wasmCall() without spawning a browser Web Worker.
const origWorker = globalThis.Worker;
globalThis.Worker = class NodeWasmWorkerShim {
  constructor() {
    this.onmessage = null;
    this.onerror = null;
    this.onmessageerror = null;
  }
  postMessage({ id, op, args }) {
    queueMicrotask(() => {
      try {
        let raw;
        if (op === "extractChapters") {
          raw = wasmMod.extract_chapters_from_bytes(new Uint8Array(args.bytes), args.ext);
        } else if (op === "inspectAudioCodecs") {
          raw = wasmMod.inspect_audio_codecs_from_bytes(new Uint8Array(args.bytes), args.ext);
        } else {
          throw new Error(`Unsupported shim op: ${op}`);
        }
        const result = typeof raw === "string" ? JSON.parse(raw) : raw;
        this.onmessage?.({ data: { id, ok: true, result } });
      } catch (err) {
        this.onmessage?.({ data: { id, ok: false, error: err?.message || String(err) } });
      }
    });
  }
  terminate() {}
};

test.after(() => {
  if (origWorker === undefined) delete globalThis.Worker;
  else globalThis.Worker = origWorker;
});

const {
  extractExt,
  extractRemoteMkvSections,
  extractRemoteMp4Moov,
  findMp4MoovBox,
  inspectVideoHeader,
  parseMkvSeekHeadOffsets,
  sniffContainerExt,
  wrapMkvElement,
} = await import("../../static/js/container-probe.js");

const { seekVideoTo } = await import("../../static/js/client-media-video.js");
const { normalizeIntroResultMap, pickChapterSpans } = await import(
  "../../static/js/client-media-intros.js"
);
const {
  fileExtension,
  parseContentRangeTotal,
  sanitizeFilename,
  toMp4FileName,
} = await import("../../static/js/ffmpeg-vfs.js");
const { parseFfmpegDurationSec } = await import("../../static/js/ffmpeg-worker.js");
const {
  formatEpisodeDisplayCode,
  matchSubtitlesToVideos,
  normalizeSelectedFiles,
  pickLocalPoster,
} = await import("../../static/js/upload-files.js");

// ---------------------------------------------------------------------------
// Binary fixture builders (authentic MP4 ISOBMFF & Matroska EBML)
// ---------------------------------------------------------------------------

const encUtf8 = new TextEncoder();

function mp4Box(type, payload, { useZeroSize = false } = {}) {
  const total = 8 + payload.byteLength;
  const out = new Uint8Array(total);
  const view = new DataView(out.buffer);
  view.setUint32(0, useZeroSize ? 0 : total, false);
  out.set(encUtf8.encode(type), 4);
  out.set(payload, 8);
  return out;
}

function buildNeroChplBox(chapters) {
  const parts = [new Uint8Array([1, 0, 0, 0, 0, 0, 0, 0, chapters.length])];
  for (const ch of chapters) {
    const titleBytes = encUtf8.encode(ch.title);
    const entry = new Uint8Array(9 + titleBytes.byteLength);
    new DataView(entry.buffer).setBigUint64(0, BigInt(Math.round(ch.startSec * 10_000_000)), false);
    entry[8] = titleBytes.byteLength;
    entry.set(titleBytes, 9);
    parts.push(entry);
  }
  return mp4Box("chpl", concatBytes(...parts));
}

function buildMp4AudioTrak(fourcc) {
  // hdlr: 4B version/flags + 4B pre_defined + 4B handler_type ("soun")
  const hdlrPayload = new Uint8Array(12);
  hdlrPayload.set(encUtf8.encode("soun"), 8);
  const hdlr = mp4Box("hdlr", hdlrPayload);

  // stsd: 4B version/flags + 4B entry_count (1) + 16B sample entry [size=16, fourcc, 8B zeros]
  const sampleEntry = new Uint8Array(16);
  new DataView(sampleEntry.buffer).setUint32(0, 16, false);
  sampleEntry.set(encUtf8.encode(fourcc), 4);
  const stsdHeader = new Uint8Array(8);
  new DataView(stsdHeader.buffer).setUint32(4, 1, false);
  const stsd = mp4Box("stsd", concatBytes(stsdHeader, sampleEntry));

  const stbl = mp4Box("stbl", stsd);
  const minf = mp4Box("minf", stbl);
  const mdia = mp4Box("mdia", concatBytes(hdlr, minf));
  return mp4Box("trak", mdia);
}

function buildMp4Moov({ chapters, fourcc, useZeroSize = false }) {
  const udta = mp4Box("udta", buildNeroChplBox(chapters));
  const trak = buildMp4AudioTrak(fourcc);
  return mp4Box("moov", concatBytes(udta, trak), { useZeroSize });
}

function makeSparseReader(totalSize, segments) {
  return {
    size: totalSize,
    async readSlice(start, end) {
      const s = Math.max(0, Math.min(totalSize, Math.floor(start)));
      const e = Math.max(s, Math.min(totalSize, Math.floor(end)));
      const out = new Uint8Array(e - s);
      for (const seg of segments) {
        const segStart = seg.offset;
        const segEnd = seg.offset + seg.bytes.byteLength;
        const overlapStart = Math.max(s, segStart);
        const overlapEnd = Math.min(e, segEnd);
        if (overlapEnd > overlapStart) {
          out.set(
            seg.bytes.subarray(overlapStart - segStart, overlapEnd - segStart),
            overlapStart - s,
          );
        }
      }
      return out;
    },
  };
}

function ebmlVintSize(size) {
  if (size < 0x7f) return new Uint8Array([0x80 | size]);
  if (size < 0x3fff) return new Uint8Array([0x40 | (size >> 8), size & 0xff]);
  return new Uint8Array([
    0x20 | ((size >> 16) & 0x1f),
    (size >> 8) & 0xff,
    size & 0xff,
  ]);
}

function ebmlEl(idBytes, payload) {
  return concatBytes(new Uint8Array(idBytes), ebmlVintSize(payload.byteLength), payload);
}

function uintBeBytes(num) {
  if (num === 0) return new Uint8Array([0]);
  const bytes = [];
  let n = BigInt(num);
  while (n > 0n) {
    bytes.unshift(Number(n & 0xffn));
    n >>= 8n;
  }
  return new Uint8Array(bytes);
}

function buildMkvSeekEntry(targetIdBytes, relPos) {
  return ebmlEl(
    [0x4d, 0xbb],
    concatBytes(
      ebmlEl([0x53, 0xab], new Uint8Array(targetIdBytes)),
      ebmlEl([0x53, 0xac], uintBeBytes(relPos)),
    ),
  );
}

// ---------------------------------------------------------------------------
// container-probe.js + real notflix_wasm integration tests
// ---------------------------------------------------------------------------

test("container-probe + WASM: MP4 32-bit tail moov extracts Nero chpl chapters and ac-3 audio codec", async () => {
  const ftyp = mp4Box("ftyp", encUtf8.encode("isom\x00\x00\x02\x00isom"));
  const mdatSize = 3 * 1024 * 1024; // 3 MiB (> 2 MiB head slice)
  const mdatHdr = new Uint8Array(8);
  new DataView(mdatHdr.buffer).setUint32(0, mdatSize, false);
  mdatHdr.set(encUtf8.encode("mdat"), 4);

  const moov = buildMp4Moov({
    chapters: [
      { startSec: 0, title: "Cold Open" },
      { startSec: 30, title: "Opening Credits" },
      { startSec: 120, title: "Act One" },
    ],
    fourcc: "ac-3",
  });

  const moovOffset = ftyp.byteLength + mdatSize;
  const totalSize = moovOffset + moov.byteLength;
  const reader = makeSparseReader(totalSize, [
    { offset: 0, bytes: ftyp },
    { offset: ftyp.byteLength, bytes: mdatHdr },
    { offset: moovOffset, bytes: moov },
  ]);

  const headBytes = await reader.readSlice(0, 65536);
  const loc = await findMp4MoovBox(reader, headBytes);
  assert.deepEqual(loc, { start: moovOffset, end: totalSize });

  const extractedMoov = await extractRemoteMp4Moov(reader, headBytes);
  assert.ok(extractedMoov);
  assert.deepEqual(extractedMoov, moov);

  const chapters = JSON.parse(wasmMod.extract_chapters_from_bytes(extractedMoov, "mp4"));
  assert.equal(chapters.length, 3);
  assert.equal(chapters[1].title, "Opening Credits");
  assert.equal(chapters[1].start_sec, 30);

  const audioTracks = JSON.parse(wasmMod.inspect_audio_codecs_from_bytes(extractedMoov, "mp4"));
  assert.equal(audioTracks.length, 1);
  assert.equal(audioTracks[0].codec, "ac-3");
  assert.equal(audioTracks[0].browser_compatible, false);
});

test("container-probe + WASM: MP4 64-bit extended mdat (>4 GiB) + rawSize=0 tail moov", async () => {
  const ftyp = mp4Box("ftyp", encUtf8.encode("mp42\x00\x00\x00\x00mp42"));
  const mdatSize = 5 * 1024 * 1024 * 1024; // 5 GiB (> 4 GiB 32-bit boundary)
  const mdatHdr = new Uint8Array(16);
  const view = new DataView(mdatHdr.buffer);
  view.setUint32(0, 1, false); // rawSize=1 signals 64-bit extended size
  mdatHdr.set(encUtf8.encode("mdat"), 4);
  view.setBigUint64(8, BigInt(mdatSize), false);

  const moov = buildMp4Moov({
    chapters: [{ startSec: 15, title: "Theme Song" }],
    fourcc: "ac-3",
    useZeroSize: true, // rawSize=0 extends to EOF
  });

  const moovOffset = ftyp.byteLength + mdatSize;
  const totalSize = moovOffset + moov.byteLength;
  const reader = makeSparseReader(totalSize, [
    { offset: 0, bytes: ftyp },
    { offset: ftyp.byteLength, bytes: mdatHdr },
    { offset: moovOffset, bytes: moov },
  ]);

  const headBytes = await reader.readSlice(0, 1024);
  const loc = await findMp4MoovBox(reader, headBytes);
  assert.deepEqual(loc, { start: moovOffset, end: totalSize });

  const extractedMoov = await extractRemoteMp4Moov(reader, headBytes);
  assert.ok(extractedMoov);
  assert.equal(extractedMoov.byteLength, moov.byteLength);

  const chapters = JSON.parse(wasmMod.extract_chapters_from_bytes(extractedMoov, "mp4"));
  assert.equal(chapters.length, 1);
  assert.equal(chapters[0].title, "Theme Song");
  assert.equal(chapters[0].start_sec, 15);

  const audioTracks = JSON.parse(wasmMod.inspect_audio_codecs_from_bytes(extractedMoov, "mp4"));
  assert.equal(audioTracks[0].codec, "ac-3");
  assert.equal(audioTracks[0].browser_compatible, false);
});

test("container-probe + WASM: MKV primary + secondary SeekHead extracts tail Chapters and Tracks", async () => {
  const ebmlHeader = ebmlEl([0x1a, 0x45, 0xdf, 0xa3], new Uint8Array([0x42, 0x86, 0x81, 0x01]));
  const segHeader = new Uint8Array([
    0x18, 0x53, 0x80, 0x67, // Segment ID
    0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // Unknown size
  ]);
  const segDataStart = ebmlHeader.byteLength + segHeader.byteLength;

  // Tail positions relative to segDataStart (all beyond 2 MiB head slice)
  const secSeekRelPos = 3 * 1024 * 1024;
  const chaptersRelPos = secSeekRelPos + 1024;
  const tracksRelPos = chaptersRelPos + 1024;

  // Primary SeekHead points ONLY to secondary SeekHead
  const primarySeekHead = ebmlEl(
    [0x11, 0x4d, 0x9b, 0x74],
    buildMkvSeekEntry([0x11, 0x4d, 0x9b, 0x74], secSeekRelPos),
  );
  // Secondary SeekHead points to Chapters & Tracks
  const secondarySeekHead = ebmlEl(
    [0x11, 0x4d, 0x9b, 0x74],
    concatBytes(
      buildMkvSeekEntry([0x10, 0x43, 0xa7, 0x70], chaptersRelPos),
      buildMkvSeekEntry([0x16, 0x54, 0xae, 0x6b], tracksRelPos),
    ),
  );

  // Cluster marker right after primary SeekHead (stops head scan early)
  const clusterMarker = ebmlEl([0x1f, 0x43, 0xb6, 0x75], new Uint8Array([0x00]));

  // Chapters element with "Opening Theme" (20s -> 110s)
  const chapterAtom = ebmlEl(
    [0xb6],
    concatBytes(
      ebmlEl([0x91], uintBeBytes(20_000_000_000)),
      ebmlEl([0x92], uintBeBytes(110_000_000_000)),
      ebmlEl([0x80], ebmlEl([0x85], encUtf8.encode("Opening Theme"))),
    ),
  );
  const chaptersEl = ebmlEl([0x10, 0x43, 0xa7, 0x70], ebmlEl([0x45, 0xb9], chapterAtom));

  // Tracks element with A_DTS audio track
  const trackEntry = ebmlEl(
    [0xae],
    concatBytes(
      ebmlEl([0x83], new Uint8Array([2])), // TrackType = audio
      ebmlEl([0x86], encUtf8.encode("A_DTS")),
    ),
  );
  const tracksEl = ebmlEl([0x16, 0x54, 0xae, 0x6b], trackEntry);

  const headPrefix = concatBytes(ebmlHeader, segHeader, primarySeekHead, clusterMarker);
  const totalSize = segDataStart + tracksRelPos + tracksEl.byteLength;
  const reader = makeSparseReader(totalSize, [
    { offset: 0, bytes: headPrefix },
    { offset: segDataStart + secSeekRelPos, bytes: secondarySeekHead },
    { offset: segDataStart + chaptersRelPos, bytes: chaptersEl },
    { offset: segDataStart + tracksRelPos, bytes: tracksEl },
  ]);

  const headBytes = await reader.readSlice(0, 65536);
  const offsets = parseMkvSeekHeadOffsets(headBytes);
  assert.ok(offsets);
  assert.equal(offsets.secondarySeekHeadOffset, segDataStart + secSeekRelPos);
  assert.equal(offsets.chaptersOffset, null);
  assert.equal(offsets.tracksOffset, null);

  // Verify wrapMkvElement structure
  const wrapped = wrapMkvElement(offsets.ebmlHeaderBytes, chaptersEl);
  assert.equal(sniffContainerExt(wrapped), "mkv");

  // Follow secondary SeekHead and wrap remote Chapters & Tracks
  const { audioMkv, chaptersMkv } = await extractRemoteMkvSections(reader, headBytes, {
    needAudio: true,
    needChapters: true,
  });
  assert.ok(chaptersMkv);
  assert.ok(audioMkv);

  const chapters = JSON.parse(wasmMod.extract_chapters_from_bytes(chaptersMkv, "mkv"));
  assert.equal(chapters.length, 1);
  assert.equal(chapters[0].title, "Opening Theme");
  assert.equal(chapters[0].start_sec, 20);
  assert.equal(chapters[0].end_sec, 110);

  const audioTracks = JSON.parse(wasmMod.inspect_audio_codecs_from_bytes(audioMkv, "mkv"));
  assert.equal(audioTracks.length, 1);
  assert.equal(audioTracks[0].codec, "dts");
  assert.equal(audioTracks[0].browser_compatible, false);

  // Also test inspectVideoHeader end-to-end over mocked Range HTTP fetch
  const origFetch = globalThis.fetch;
  globalThis.fetch = async (_url, init = {}) => {
    if (init.method === "HEAD") {
      return new Response(null, {
        status: 200,
        headers: { "Content-Length": String(totalSize) },
      });
    }
    const m = String(init.headers?.Range || "").match(/^bytes=(\d+)-(\d+)$/);
    assert.ok(m);
    const s = Number(m[1]);
    const e = Number(m[2]);
    const slice = await reader.readSlice(s, e + 1);
    return new Response(slice, {
      status: 206,
      headers: { "Content-Range": `bytes ${s}-${e}/${totalSize}` },
    });
  };
  try {
    const report = await inspectVideoHeader("/e2ee-media/test-mkv", { filename: "ep01.mkv" });
    assert.equal(report.needsRemuxHint, true);
    assert.equal(report.audioTracks[0].codec, "dts");
    assert.equal(report.chapters[0].title, "Opening Theme");
  } finally {
    globalThis.fetch = origFetch;
  }
});

test("container-probe: sniffContainerExt & extractExt recognize MKV, WebM, MP4, AVI", () => {
  const mkvHead = new Uint8Array([0x1a, 0x45, 0xdf, 0xa3, 0x9f, 0x42, 0x86, 0x81]);
  const mp4Head = new Uint8Array([0x00, 0x00, 0x00, 0x18, 0x66, 0x74, 0x79, 0x70]);
  const aviHead = encUtf8.encode("RIFF\x00\x00\x00\x00AVI ");

  assert.equal(sniffContainerExt(mkvHead), "mkv");
  assert.equal(sniffContainerExt(mp4Head), "mp4");
  assert.equal(sniffContainerExt(aviHead), "mp4"); // fallback when unknown magic

  assert.equal(extractExt("clip.webm", mkvHead), "webm");
  assert.equal(extractExt("movie.avi", aviHead), "avi");
  assert.equal(extractExt("/e2ee-media/blob-uuid", mkvHead), "mkv");
  assert.equal(extractExt("/e2ee-media/blob-uuid", mp4Head), "mp4");
});

// ---------------------------------------------------------------------------
// client-media-video.js: seekVideoTo
// ---------------------------------------------------------------------------

function createMockVideo({ duration = 120, currentTime = 0, readyState = 0 } = {}) {
  const listeners = new Map();
  let _currentTime = currentTime;
  const setCalls = [];
  return {
    duration,
    readyState,
    setCalls,
    get currentTime() {
      return _currentTime;
    },
    set currentTime(val) {
      setCalls.push(val);
      _currentTime = val;
    },
    addEventListener(type, fn, opts) {
      if (!listeners.has(type)) listeners.set(type, new Set());
      const wrapped = opts?.once
        ? (...args) => {
            listeners.get(type)?.delete(wrapped);
            fn(...args);
          }
        : fn;
      wrapped._orig = fn;
      listeners.get(type).add(wrapped);
    },
    removeEventListener(type, fn) {
      const set = listeners.get(type);
      if (!set) return;
      for (const item of set) {
        if (item === fn || item._orig === fn) set.delete(item);
      }
    },
    emit(type) {
      for (const fn of Array.from(listeners.get(type) || [])) {
        fn();
      }
    },
  };
}

test("client-media-video: seekVideoTo handles targetSec=0 at readyState<2, immediate return at readyState>=2, and duration clamping", async () => {
  // 1. targetSec=0 at readyState < 2 waits for loadeddata without hanging on currentTime=0
  const v1 = createMockVideo({ duration: 60, currentTime: 0, readyState: 1 });
  const p1 = seekVideoTo(v1, 0);
  queueMicrotask(() => {
    v1.readyState = 2;
    v1.emit("loadeddata");
  });
  await p1;
  assert.deepEqual(v1.setCalls, [], "Should not assign currentTime when loadeddata satisfies readyState >= 2");

  // 2. readyState >= 2 within 0.05s returns immediately
  const v2 = createMockVideo({ duration: 60, currentTime: 10.02, readyState: 4 });
  await seekVideoTo(v2, 10.0);
  assert.deepEqual(v2.setCalls, []);

  // 3. Clamps beyond duration to duration - 0.05 and waits for seeked
  const v3 = createMockVideo({ duration: 60, currentTime: 5, readyState: 4 });
  const p3 = seekVideoTo(v3, 999);
  assert.equal(v3.currentTime, 59.95);
  v3.emit("seeked");
  await p3;
});

// ---------------------------------------------------------------------------
// client-media-intros.js: pickChapterSpans & normalizeIntroResultMap
// ---------------------------------------------------------------------------

test("client-media-intros: pickChapterSpans classifies intro & outro chapters and rejects out-of-bounds spans", () => {
  const { chapter_intro, chapter_outro } = pickChapterSpans(
    [
      { start_sec: 0, end_sec: 45, title: "Cold Open" },
      { start_sec: 45, end_sec: 135, title: "Opening Credits" },
      { start_sec: 135, end_sec: 2200, title: "Episode" },
      { start_sec: 2200, end_sec: 2380, title: "End Credits" },
    ],
    2400,
  );
  assert.equal(chapter_intro.start_sec, 45);
  assert.equal(chapter_intro.end_sec, 135);
  assert.equal(chapter_intro.source, "chapters");
  assert.equal(chapter_outro.start_sec, 2200);
  assert.equal(chapter_outro.end_sec, 2380);
  assert.equal(chapter_outro.source, "chapters");

  // Reject too-short intro (< 12s), too-late intro (> 45% dur), and too-early outro (< 55% dur)
  const rejected = pickChapterSpans(
    [
      { start_sec: 10, end_sec: 18, title: "Intro" }, // 8s < 12s
      { start_sec: 700, end_sec: 760, title: "OP 1" }, // > 600s
      { start_sec: 400, end_sec: 460, title: "Credits" }, // < 55% of 2400s
    ],
    2400,
  );
  assert.equal(rejected.chapter_intro, null);
  assert.equal(rejected.chapter_outro, null);

  // "Opening Credits" must never be misclassified as outro even late in a short clip
  const openingOnly = pickChapterSpans(
    [{ start_sec: 60, end_sec: 90, title: "Opening Credits" }],
    100,
  );
  assert.equal(openingOnly.chapter_outro, null);
});

test("client-media-intros: normalizeIntroResultMap handles array, {results}, {episodes}, and map shapes", () => {
  const fromArray = normalizeIntroResultMap([
    {
      episode_id: "e1",
      intro: { start_sec: 12, end_sec: 88, confidence: 0.9, source: "audio" },
      outro: { start_sec: 1300, source: "audio" },
    },
  ]);
  assert.equal(fromArray.get("e1").intro_start_sec, 12);
  assert.equal(fromArray.get("e1").intro_end_sec, 88);
  assert.equal(fromArray.get("e1").outro_start_sec, 1300);

  const fromResults = normalizeIntroResultMap({
    results: [{ id: "e2", intro_start_sec: 5, intro_end_sec: 65, intro_source: "chapters" }],
  });
  assert.equal(fromResults.get("e2").intro_start_sec, 5);
  assert.equal(fromResults.get("e2").intro_source, "chapters");

  const fromEpisodes = normalizeIntroResultMap({
    episodes: [{ episode_id: "e3", outro_start_sec: 2100, outro_source: "chapters" }],
  });
  assert.equal(fromEpisodes.get("e3").outro_start_sec, 2100);

  const fromMap = normalizeIntroResultMap({
    e4: { intro_start_sec: 20, intro_end_sec: 95, intro_confidence: 0.85, intro_source: "visual" },
  });
  assert.equal(fromMap.get("e4").intro_source, "visual");
  assert.equal(fromMap.get("e4").intro_confidence, 0.85);
});

// ---------------------------------------------------------------------------
// ffmpeg-vfs.js & ffmpeg-worker.js helpers
// ---------------------------------------------------------------------------

test("ffmpeg-vfs & ffmpeg-worker: pure parsing and filename helpers", () => {
  assert.equal(parseContentRangeTotal("bytes 0-0/123456789"), 123456789);
  assert.equal(parseContentRangeTotal("BYTES 10-20/4096"), 4096);
  assert.equal(parseContentRangeTotal("bytes */100"), 0);
  assert.equal(parseContentRangeTotal(""), 0);

  assert.equal(
    parseFfmpegDurationSec([
      "Input #0, matroska, from '/work/ep.mkv':",
      "  Duration: 01:02:03.50, start: 0.000000, bitrate: 4500 kb/s",
    ]),
    3723.5,
  );
  assert.equal(parseFfmpegDurationSec("Duration: N/A"), 0);

  assert.equal(fileExtension("Season 1/Episode 01.MKV?remux=1"), ".mkv");
  assert.equal(fileExtension("no_extension"), "");

  assert.equal(toMp4FileName("Season 1/Show.S01E01.mkv"), "Show.S01E01.mp4");
  assert.equal(toMp4FileName("rawfile"), "rawfile.mp4");

  assert.equal(sanitizeFilename("dir/My Show (2024).mkv"), "My_Show__2024_.mkv");
  assert.equal(sanitizeFilename("...hidden.mp4"), "hidden.mp4");
  assert.equal(sanitizeFilename("noext", ".mp4"), "input.mp4");
});

// ---------------------------------------------------------------------------
// upload-files.js
// ---------------------------------------------------------------------------

test("upload-files: normalizeSelectedFiles, matchSubtitlesToVideos, pickLocalPoster, formatEpisodeDisplayCode", () => {
  const mkFile = (name, webkitRelativePath = "") => ({ name, webkitRelativePath, size: 100 });

  const norm = normalizeSelectedFiles([
    mkFile("Show.S01E01.mkv", "Severance/Season 1/Show.S01E01.mkv"),
    mkFile("Show.S01E01.en.srt", "Severance/Season 1/Show.S01E01.en.srt"),
    mkFile("English.srt", "Severance/Season 1/Subs/Show.S01E01/English.srt"),
    mkFile("poster.jpg", "Severance/poster.jpg"),
    mkFile("fanart.jpg", "Severance/fanart.jpg"),
    mkFile(".DS_Store", "Severance/.DS_Store"),
    mkFile("Show.S01E01.mkv", "Severance/__MACOSX/Show.S01E01.mkv"),
    mkFile("readme.txt", "Severance/readme.txt"),
  ]);

  assert.equal(norm.suggestedTitle, "Severance");
  assert.equal(norm.skipped, 3);
  assert.equal(norm.items.length, 5);

  const posters = norm.items.filter((i) => i.kind === "poster");
  assert.equal(pickLocalPoster([posters[1], posters[0]]).relativePath, "poster.jpg");
  assert.equal(pickLocalPoster([]), null);

  const subs = norm.items.filter((i) => i.kind === "subtitle");
  const matched = matchSubtitlesToVideos(
    [{ relative_path: "Season 1/Show.S01E01.mkv" }, { relative_path: "Season 1/Show.S01E02.mkv" }],
    subs,
  );
  assert.equal(matched.get("Season 1/Show.S01E01.mkv").length, 2);
  assert.equal(matched.get("Season 1/Show.S01E02.mkv").length, 0);

  // Single-video movie fallback matches arbitrarily named subtitle
  const movieMatch = matchSubtitlesToVideos(
    [{ relative_path: "Arrival.2016.mp4" }],
    [{ relativePath: "English.srt", kind: "subtitle" }],
  );
  assert.equal(movieMatch.get("Arrival.2016.mp4").length, 1);

  assert.equal(formatEpisodeDisplayCode({ season: 1, episode_number: 2 }, true), "");
  assert.equal(formatEpisodeDisplayCode({ season: 1, episode_number: 2 }, false), "S01E02");
  assert.equal(formatEpisodeDisplayCode({ season: null, episode_number: 5 }, false), "Ep 05");
  assert.equal(formatEpisodeDisplayCode({ season: null, episode_number: null, disc: 2 }, false), "D2");
  assert.equal(
    formatEpisodeDisplayCode({ season: null, episode_number: null, is_extra: true }, false),
    "EXTRA",
  );
  assert.equal(
    formatEpisodeDisplayCode({ season: 0, episode_number: 1, is_extra: true }, false),
    "S00E01",
  );
});
