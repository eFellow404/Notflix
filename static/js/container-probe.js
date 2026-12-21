// Container header probe (MP4/MOV & MKV/WebM audio codecs + chapters) for Blob/File and Range URLs.
// Walks MP4 top-level boxes for tail-placed `moov` and parses MKV EBML SeekHeads for remote Tracks/Chapters.

import { wasmCall } from "./crypto.js";

const HEADER_SLICE_BYTES = 2 * 1024 * 1024; // 2 MiB initial container header probe
const MAX_MP4_MOOV_BYTES = 16 * 1024 * 1024; // 16 MiB cap for standalone MP4 moov box
const MAX_MP4_TOP_BOXES = 64;
const MAX_MKV_ELEMENT_BYTES = 4 * 1024 * 1024; // 4 MiB cap for MKV Chapters / Tracks element
const MAX_MKV_SEEKHEAD_BYTES = 1024 * 1024; // 1 MiB cap for secondary MKV SeekHead
const MAX_MKV_TOP_ELEMENTS = 512;

// Matroska / EBML constants (matching crates/notflix-core/src/chapters/{mkv,audio_codec}.rs)
const EBML_HEADER_ID = 0x1a45dfa3;
const EBML_SEGMENT_ID = 0x18538067;
const EBML_SEEKHEAD_ID = 0x114d9b74;
const EBML_CHAPTERS_ID = 0x1043a770;
const EBML_TRACKS_ID = 0x1654ae6b;
const EBML_CLUSTER_ID = 0x1f43b675;
const EBML_SEEK_ID = 0x4dbb;
const EBML_SEEK_TARGET_ID = 0x53ab;
const EBML_SEEK_POSITION_ID = 0x53ac;
const EBML_SEGMENT_UNKNOWN_HDR = new Uint8Array([
  0x18, 0x53, 0x80, 0x67, // Segment ID
  0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // Unknown Segment size (8-byte VINT)
]);

const safePositiveInt = (v) => {
  const n = Number(v || 0);
  return Number.isSafeInteger(n) && n > 0 ? n : 0;
};

// --- Extension sniffing, metadata normalization & random-access byte reader ---

function extractExplicitExt(name) {
  const match = String(name || "").split(/[?#]/)[0].match(/\.([a-z0-9]{1,8})$/i);
  return match ? match[1].toLowerCase() : "";
}

export function sniffContainerExt(headBytes) {
  if (
    headBytes?.length >= 4 &&
    headBytes[0] === 0x1a && headBytes[1] === 0x45 &&
    headBytes[2] === 0xdf && headBytes[3] === 0xa3
  ) {
    return "mkv";
  }
  if (
    headBytes?.length >= 8 &&
    headBytes[4] === 0x66 && headBytes[5] === 0x74 &&
    headBytes[6] === 0x79 && headBytes[7] === 0x70
  ) {
    return "mp4";
  }
  return "mp4";
}

export function extractExt(name, headBytes = null) {
  const explicit = extractExplicitExt(name);
  if (explicit) return explicit;
  return headBytes && headBytes.length > 0 ? sniffContainerExt(headBytes) : "mp4";
}

export function normalizeAudioTracks(raw) {
  if (Array.isArray(raw)) return raw;
  if (Array.isArray(raw?.tracks)) return raw.tracks;
  if (Array.isArray(raw?.audio_tracks)) return raw.audio_tracks;
  return [];
}

export function normalizeChapters(raw) {
  if (Array.isArray(raw)) return raw;
  if (Array.isArray(raw?.chapters)) return raw.chapters;
  return [];
}

function parseContentRangeTotal(headerValue) {
  const m = String(headerValue || "").match(/^bytes\s+\d+-\d+\/(\d+)$/i);
  return m ? safePositiveInt(m[1]) : 0;
}

function clampSlice(size, start, end) {
  const s = Math.max(0, Math.min(size, Math.floor(start)));
  const e = Math.max(s, Math.min(size, Math.floor(end)));
  return [s, e];
}

async function probeRemoteSize(url) {
  try {
    const headRes = await fetch(url, { method: "HEAD", credentials: "same-origin" });
    if (headRes.ok) {
      const cl = safePositiveInt(headRes.headers.get("content-length"));
      if (cl > 0) return cl;
    }
  } catch {
    // fall through to 1-byte Range probe
  }

  try {
    const res = await fetch(url, {
      method: "GET",
      headers: { Range: "bytes=0-0" },
      credentials: "same-origin",
    });
    if (res.status === 206) return parseContentRangeTotal(res.headers.get("content-range"));
    if (res.ok) return safePositiveInt(res.headers.get("content-length"));
  } catch {
    return 0;
  }
  return 0;
}

export async function createByteReader(fileOrUrl) {
  if (
    fileOrUrl && typeof fileOrUrl === "object" &&
    typeof fileOrUrl.slice === "function" && typeof fileOrUrl.arrayBuffer === "function"
  ) {
    const size = Number(fileOrUrl.size) || 0;
    return {
      size,
      async readSlice(start, end) {
        const [s, e] = clampSlice(size, start, end);
        return e > s ? new Uint8Array(await fileOrUrl.slice(s, e).arrayBuffer()) : new Uint8Array(0);
      },
    };
  }

  if (typeof fileOrUrl !== "string" || !fileOrUrl.trim()) return null;
  const url = fileOrUrl.trim();
  const size = await probeRemoteSize(url);
  if (size <= 0) return null;

  return {
    size,
    async readSlice(start, end) {
      const [s, e] = clampSlice(size, start, end);
      if (e <= s) return new Uint8Array(0);
      const res = await fetch(url, {
        method: "GET",
        headers: { Range: `bytes=${s}-${e - 1}` },
        credentials: "same-origin",
      });
      if (res.status === 206) return new Uint8Array(await res.arrayBuffer());
      if (res.status === 200 && s === 0) {
        const full = new Uint8Array(await res.arrayBuffer());
        return full.byteLength > e - s ? full.slice(0, e - s) : full;
      }
      return new Uint8Array(0);
    },
  };
}

// --- MP4 top-level box walker (locates tail-placed `moov` cleanly) ---

export async function findMp4MoovBox(reader, headBytes = null) {
  const totalSize = reader.size;
  let pos = 0;

  for (let i = 0; i < MAX_MP4_TOP_BOXES && pos + 8 <= totalSize; i++) {
    const hdrEnd = Math.min(totalSize, pos + 16);
    const hdr =
      headBytes && hdrEnd <= headBytes.byteLength
        ? headBytes.subarray(pos, hdrEnd)
        : await reader.readSlice(pos, hdrEnd);
    if (hdr.byteLength < 8) break;

    const view = new DataView(hdr.buffer, hdr.byteOffset, hdr.byteLength);
    const rawSize = view.getUint32(0, false);
    const boxType = String.fromCharCode(hdr[4], hdr[5], hdr[6], hdr[7]);

    let boxSize = rawSize;
    let hdrLen = 8;
    if (rawSize === 1) {
      if (hdr.byteLength < 16) break;
      const extSize = view.getBigUint64(8, false);
      if (extSize > BigInt(Number.MAX_SAFE_INTEGER)) break;
      boxSize = Number(extSize);
      hdrLen = 16;
    } else if (rawSize === 0) {
      boxSize = totalSize - pos;
    }

    if (boxSize < hdrLen || pos + boxSize > totalSize) break;
    if (boxType === "moov") return { start: pos, end: pos + boxSize };
    pos += boxSize;
  }
  return null;
}

export async function extractRemoteMp4Moov(reader, headBytes) {
  const moov = await findMp4MoovBox(reader, headBytes);
  if (!moov || moov.end <= headBytes.byteLength || moov.end - moov.start > MAX_MP4_MOOV_BYTES) {
    return null;
  }
  const bytes = await reader.readSlice(moov.start, moov.end);
  return bytes.byteLength > 0 ? bytes : null;
}

// --- MKV / WebM EBML SeekHead parser + minimal valid MKV container wrapper ---

function readEbmlVint(bytes, pos, keepMarker) {
  if (pos >= bytes.byteLength || bytes[pos] === 0) {
    return { value: null, nextPos: pos, valid: false };
  }
  const first = bytes[pos];
  let length = 1;
  let mask = 0x80;
  while ((first & mask) === 0 && length < 8) {
    mask >>= 1;
    length++;
  }
  if (pos + length > bytes.byteLength) return { value: null, nextPos: pos, valid: false };

  let val = BigInt(keepMarker ? first : first & (mask - 1));
  for (let i = 1; i < length; i++) val = (val << 8n) | BigInt(bytes[pos + i]);
  if (!keepMarker && val === (1n << BigInt(7 * length)) - 1n) {
    return { value: null, nextPos: pos + length, valid: true };
  }
  if (val > BigInt(Number.MAX_SAFE_INTEGER)) {
    return { value: null, nextPos: pos + length, valid: false };
  }
  return { value: Number(val), nextPos: pos + length, valid: true };
}

function readEbmlHeader(bytes, pos, allowUnknownSize = false) {
  const eid = readEbmlVint(bytes, pos, true);
  if (!eid.valid || eid.value === null) return null;
  const sz = readEbmlVint(bytes, eid.nextPos, false);
  if (!sz.valid || (!allowUnknownSize && sz.value === null)) return null;
  return { id: eid.value, size: sz.value, dataStart: sz.nextPos };
}

function beBytesToNumber(bytes) {
  if (!bytes || bytes.byteLength === 0 || bytes.byteLength > 8) return null;
  let val = 0n;
  for (let i = 0; i < bytes.byteLength; i++) val = (val << 8n) | BigInt(bytes[i]);
  return val <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(val) : null;
}

function parseSeekHeadBlob(seekBlob, segDataStart, offsets) {
  let pos = 0;
  while (pos < seekBlob.byteLength) {
    const hdr = readEbmlHeader(seekBlob, pos);
    if (!hdr) break;
    const dataEnd = hdr.dataStart + hdr.size;
    if (dataEnd > seekBlob.byteLength) break;

    if (hdr.id === EBML_SEEK_ID) {
      let targetId = null;
      let targetPos = null;
      let fpos = hdr.dataStart;
      while (fpos < dataEnd) {
        const fhdr = readEbmlHeader(seekBlob, fpos);
        if (!fhdr || fhdr.dataStart + fhdr.size > dataEnd) break;
        const fieldBytes = seekBlob.subarray(fhdr.dataStart, fhdr.dataStart + fhdr.size);
        if (fhdr.id === EBML_SEEK_TARGET_ID) targetId = beBytesToNumber(fieldBytes);
        else if (fhdr.id === EBML_SEEK_POSITION_ID) targetPos = beBytesToNumber(fieldBytes);
        fpos = fhdr.dataStart + fhdr.size;
      }
      if (targetId !== null && targetPos !== null) {
        const absOffset = segDataStart + targetPos;
        if (targetId === EBML_CHAPTERS_ID && offsets.chaptersOffset === null) {
          offsets.chaptersOffset = absOffset;
        } else if (targetId === EBML_TRACKS_ID && offsets.tracksOffset === null) {
          offsets.tracksOffset = absOffset;
        } else if (targetId === EBML_SEEKHEAD_ID && offsets.secondarySeekHeadOffset === null) {
          offsets.secondarySeekHeadOffset = absOffset;
        }
      }
    }
    pos = dataEnd;
  }
}

export function parseMkvSeekHeadOffsets(headBytes) {
  if (!headBytes || headBytes.byteLength < 12 || sniffContainerExt(headBytes) !== "mkv") {
    return null;
  }
  const ebml = readEbmlHeader(headBytes, 0);
  if (!ebml || ebml.id !== EBML_HEADER_ID) return null;
  const ebmlHeaderEnd = ebml.dataStart + ebml.size;
  if (ebmlHeaderEnd > headBytes.byteLength) return null;

  const seg = readEbmlHeader(headBytes, ebmlHeaderEnd, true);
  if (!seg || seg.id !== EBML_SEGMENT_ID) return null;

  const segDataStart = seg.dataStart;
  const offsets = {
    ebmlHeaderBytes: headBytes.subarray(0, ebmlHeaderEnd),
    segDataStart,
    chaptersOffset: null,
    tracksOffset: null,
    secondarySeekHeadOffset: null,
  };

  let pos = segDataStart;
  for (let i = 0; i < MAX_MKV_TOP_ELEMENTS && pos < headBytes.byteLength; i++) {
    const hdr = readEbmlHeader(headBytes, pos);
    if (!hdr) break;
    const dataEnd = hdr.dataStart + hdr.size;
    if (hdr.id === EBML_SEEKHEAD_ID && dataEnd <= headBytes.byteLength) {
      parseSeekHeadBlob(headBytes.subarray(hdr.dataStart, dataEnd), segDataStart, offsets);
    } else if (hdr.id === EBML_CLUSTER_ID) {
      break;
    }
    if (dataEnd > headBytes.byteLength) break;
    pos = dataEnd;
  }
  return offsets;
}

export function wrapMkvElement(ebmlHeaderBytes, elementBytes) {
  const out = new Uint8Array(
    ebmlHeaderBytes.byteLength + EBML_SEGMENT_UNKNOWN_HDR.byteLength + elementBytes.byteLength,
  );
  out.set(ebmlHeaderBytes, 0);
  out.set(EBML_SEGMENT_UNKNOWN_HDR, ebmlHeaderBytes.byteLength);
  out.set(elementBytes, ebmlHeaderBytes.byteLength + EBML_SEGMENT_UNKNOWN_HDR.byteLength);
  return out;
}

async function readMkvElementAt(reader, offset, expectedId, maxPayloadBytes) {
  if (offset === null || offset < 0 || offset >= reader.size) return null;
  const probe = await reader.readSlice(offset, Math.min(reader.size, offset + 16));
  if (probe.byteLength < 2) return null;
  const hdr = readEbmlHeader(probe, 0);
  if (!hdr || hdr.id !== expectedId || hdr.size > maxPayloadBytes) return null;

  const totalLen = hdr.dataStart + hdr.size;
  if (offset + totalLen > reader.size) return null;
  const elemBytes = await reader.readSlice(offset, offset + totalLen);
  return elemBytes.byteLength === totalLen ? { elemBytes, headerLen: hdr.dataStart } : null;
}

export async function extractRemoteMkvSections(reader, headBytes, { needAudio, needChapters }) {
  const headEnd = headBytes.byteLength;
  const parsed = parseMkvSeekHeadOffsets(headBytes);
  if (!parsed) return { audioMkv: null, chaptersMkv: null };

  const inRemoteRange = (off) => off !== null && off >= headEnd && off < reader.size;
  const stillMissing =
    (needChapters && parsed.chaptersOffset === null) || (needAudio && parsed.tracksOffset === null);

  if (stillMissing && inRemoteRange(parsed.secondarySeekHeadOffset)) {
    const sec = await readMkvElementAt(
      reader, parsed.secondarySeekHeadOffset, EBML_SEEKHEAD_ID, MAX_MKV_SEEKHEAD_BYTES,
    );
    if (sec) parseSeekHeadBlob(sec.elemBytes.subarray(sec.headerLen), parsed.segDataStart, parsed);
  }

  const fetchWrapped = async (offset, expectedId) => {
    if (!inRemoteRange(offset)) return null;
    const el = await readMkvElementAt(reader, offset, expectedId, MAX_MKV_ELEMENT_BYTES);
    return el ? wrapMkvElement(parsed.ebmlHeaderBytes, el.elemBytes) : null;
  };

  return {
    audioMkv: needAudio ? await fetchWrapped(parsed.tracksOffset, EBML_TRACKS_ID) : null,
    chaptersMkv: needChapters ? await fetchWrapped(parsed.chaptersOffset, EBML_CHAPTERS_ID) : null,
  };
}

// --- Public header inspection entry point ---

async function fillMissingFromBytes(ext, audioBytes, chapterBytes, state) {
  const probe = (op, bytes, normalize, key) =>
    wasmCall(op, { bytes, ext })
      .then((r) => {
        const list = normalize(r);
        if (list.length > 0) state[key] = list;
      })
      .catch(() => {});

  const tasks = [];
  if (audioBytes && state.audioTracks.length === 0) {
    tasks.push(probe("inspectAudioCodecs", audioBytes, normalizeAudioTracks, "audioTracks"));
  }
  if (chapterBytes && state.chapters.length === 0) {
    tasks.push(probe("extractChapters", chapterBytes, normalizeChapters, "chapters"));
  }
  await Promise.all(tasks);
}

export async function inspectVideoHeader(fileOrUrl, { filename = "" } = {}) {
  const reader = await createByteReader(fileOrUrl);
  if (!reader || reader.size <= 0) {
    return { audioTracks: [], needsRemuxHint: false, chapters: [] };
  }

  const headEnd = Math.min(HEADER_SLICE_BYTES, reader.size);
  const headBytes = await reader.readSlice(0, headEnd);
  if (headBytes.byteLength === 0) {
    return { audioTracks: [], needsRemuxHint: false, chapters: [] };
  }

  const nameHint =
    filename || (typeof fileOrUrl === "object" ? fileOrUrl?.name || "" : String(fileOrUrl || ""));
  const ext = extractExt(nameHint, headBytes);

  const [rawAudio, rawChapters] = await Promise.all([
    wasmCall("inspectAudioCodecs", { bytes: headBytes, ext }).catch(() => []),
    wasmCall("extractChapters", { bytes: headBytes, ext }).catch(() => []),
  ]);

  const state = {
    audioTracks: normalizeAudioTracks(rawAudio),
    chapters: normalizeChapters(rawChapters),
  };

  if (reader.size > headEnd && (state.audioTracks.length === 0 || state.chapters.length === 0)) {
    if (ext === "mp4" || ext === "m4v" || ext === "mov") {
      const moovBytes = await extractRemoteMp4Moov(reader, headBytes).catch(() => null);
      if (moovBytes) await fillMissingFromBytes(ext, moovBytes, moovBytes, state);
    } else if (ext === "mkv" || ext === "webm") {
      const { audioMkv, chaptersMkv } = await extractRemoteMkvSections(reader, headBytes, {
        needAudio: state.audioTracks.length === 0,
        needChapters: state.chapters.length === 0,
      }).catch(() => ({ audioMkv: null, chaptersMkv: null }));
      await fillMissingFromBytes(ext, audioMkv, chaptersMkv, state);
    }
  }

  const needsRemuxHint = state.audioTracks.some(
    (t) => t && (t.browser_compatible === false || t.needs_remux === true),
  );
  return { audioTracks: state.audioTracks, needsRemuxHint, chapters: state.chapters };
}
