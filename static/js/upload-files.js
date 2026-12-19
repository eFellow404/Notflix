// File selection, path normalization, drop traversal, MIME guessing, and subtitle matching.

const VIDEO_EXTS = new Set(
  ".mkv .mp4 .m4v .avi .mov .wmv .flv .webm .ts .m2ts .mts .mpg .mpeg .vob .ogv .3gp".split(" "),
);
const SUBTITLE_EXTS = new Set([".srt", ".vtt"]);
const POSTER_EXTS = new Set([".jpg", ".jpeg", ".png", ".webp"]);
const SUBTITLE_DIR_NAMES = new Set(["subs", "subtitles", "sub", "cc"]);
const POSTER_NAME_PRIORITY = ["poster", "folder", "cover", "show", "fanart", "backdrop"];

export function classifyFile(name) {
  const idx = name.lastIndexOf(".");
  const ext = idx >= 0 ? name.slice(idx).toLowerCase() : "";
  if (VIDEO_EXTS.has(ext)) return "video";
  if (SUBTITLE_EXTS.has(ext)) return "subtitle";
  if (POSTER_EXTS.has(ext)) return "poster";
  return null;
}

export function isHiddenOrIgnoredPath(relPath) {
  const parts = String(relPath || "")
    .replace(/\\/g, "/")
    .split("/")
    .filter(Boolean);
  return parts.some((part) => part.startsWith(".") || part === "__MACOSX");
}

export function stripExtension(filename) {
  const idx = filename.lastIndexOf(".");
  return idx > 0 ? filename.slice(0, idx) : filename;
}

export function splitParentAndName(relPath) {
  const norm = String(relPath || "").replace(/\\/g, "/");
  const idx = norm.lastIndexOf("/");
  if (idx < 0) return { parent: "", name: norm };
  return { parent: norm.slice(0, idx), name: norm.slice(idx + 1) };
}

export function normalizeSelectedFiles(rawEntries) {
  const valid = [];
  let skipped = 0;

  for (const entry of rawEntries) {
    const file = entry.file ?? entry;
    const rawPath = String(entry.rawPath || file.webkitRelativePath || file.name)
      .replace(/\\/g, "/")
      .replace(/^\/+/, "");
    const kind = !rawPath || isHiddenOrIgnoredPath(rawPath) ? null : classifyFile(file.name);
    if (!kind) {
      skipped += 1;
      continue;
    }
    valid.push({ file, rawPath, kind });
  }

  let detectedRootFolder = "";
  if (valid.length > 0 && valid.every((v) => v.rawPath.includes("/"))) {
    const firstRoot = valid[0].rawPath.split("/")[0];
    if (firstRoot && valid.every((v) => v.rawPath.startsWith(`${firstRoot}/`))) {
      detectedRootFolder = firstRoot;
    }
  }

  const byPath = new Map();
  for (const v of valid) {
    const relativePath = detectedRootFolder
      ? v.rawPath.slice(detectedRootFolder.length + 1)
      : v.rawPath;
    byPath.set(relativePath, { file: v.file, kind: v.kind, relativePath });
  }

  const items = Array.from(byPath.values());
  let suggestedTitle = detectedRootFolder;
  if (!suggestedTitle && items.length > 0) {
    const firstVideo = items.find((n) => n.kind === "video") || items[0];
    suggestedTitle = stripExtension(firstVideo.file.name).replace(/[._]+/g, " ").trim();
  }

  return { items, skipped, suggestedTitle };
}

function readAllDirectoryEntries(dirReader) {
  return new Promise((resolve, reject) => {
    const all = [];
    const readBatch = () => {
      dirReader.readEntries((entries) => {
        if (!entries.length) {
          resolve(all);
        } else {
          all.push(...entries);
          readBatch();
        }
      }, reject);
    };
    readBatch();
  });
}

async function traverseEntry(entry, prefix = "") {
  if (!entry) return [];
  if (entry.isFile) {
    return new Promise((resolve) => {
      entry.file(
        (file) => resolve([{ file, rawPath: prefix ? `${prefix}/${file.name}` : file.name }]),
        () => resolve([]),
      );
    });
  }
  if (entry.isDirectory) {
    const nextPrefix = prefix ? `${prefix}/${entry.name}` : entry.name;
    try {
      const children = await readAllDirectoryEntries(entry.createReader());
      const nested = [];
      for (const child of children) {
        nested.push(...(await traverseEntry(child, nextPrefix)));
      }
      return nested;
    } catch {
      return [];
    }
  }
  return [];
}

export async function extractDroppedEntries(dataTransfer) {
  const items = dataTransfer?.items;
  if (items?.length && typeof items[0].webkitGetAsEntry === "function") {
    const entries = Array.from(items)
      .filter((it) => it.kind === "file")
      .map((it) => it.webkitGetAsEntry())
      .filter(Boolean);
    if (entries.length) {
      const results = [];
      for (const entry of entries) {
        results.push(...(await traverseEntry(entry)));
      }
      return results;
    }
  }
  return Array.from(dataTransfer?.files || []);
}

export function guessVideoMimeType(file, filename = "") {
  const raw = String(file?.type || "").trim();
  if (raw && raw.startsWith("video/")) return raw;
  const name = String(filename || file?.name || "").toLowerCase();
  if (name.endsWith(".mp4") || name.endsWith(".m4v")) return "video/mp4";
  if (name.endsWith(".webm")) return "video/webm";
  if (name.endsWith(".mov")) return "video/quicktime";
  if (name.endsWith(".mkv")) return "video/x-matroska";
  if (name.endsWith(".avi")) return "video/x-msvideo";
  if (name.endsWith(".ogv")) return "video/ogg";
  return "video/mp4";
}

export function guessImageMimeType(blob, filename = "") {
  const raw = String(blob?.type || "").trim();
  if (raw && raw.startsWith("image/")) return raw;
  const name = String(filename || blob?.name || "").toLowerCase();
  if (name.endsWith(".png")) return "image/png";
  if (name.endsWith(".webp")) return "image/webp";
  return "image/jpeg";
}

export function pickLocalPoster(posterItems) {
  if (!posterItems.length) return null;
  for (const preferred of POSTER_NAME_PRIORITY) {
    const hit = posterItems.find(
      (it) => stripExtension(splitParentAndName(it.relativePath).name).toLowerCase() === preferred,
    );
    if (hit) return hit;
  }
  return posterItems[0];
}

function subtitleMatchesVideoStem(subStemLower, videoStemLower) {
  if (!videoStemLower || !subStemLower) return false;
  if (subStemLower === videoStemLower) return true;
  if (!subStemLower.startsWith(videoStemLower)) return false;
  const ch = subStemLower.charAt(videoStemLower.length);
  return ch === "." || ch === "_" || ch === "-" || ch === " ";
}

export function matchSubtitlesToVideos(videoOrder, subtitleItems) {
  const byVideoRel = new Map();
  for (const v of videoOrder) byVideoRel.set(v.relative_path, []);
  if (!subtitleItems.length || !videoOrder.length) return byVideoRel;

  const videoInfo = videoOrder.map((v) => {
    const { parent, name } = splitParentAndName(v.relative_path);
    return {
      rel: v.relative_path,
      parentLower: parent.toLowerCase(),
      stemLower: stripExtension(name).toLowerCase(),
    };
  });

  const unmatched = [];
  for (const sub of subtitleItems) {
    const { parent, name } = splitParentAndName(sub.relativePath);
    const sParentLower = parent.toLowerCase();
    const sStemLower = stripExtension(name).toLowerCase();
    const { parent: sGrandParent, name: sImmediateDir } = splitParentAndName(sParentLower);
    const sImmediateLower = sImmediateDir.toLowerCase();
    const inSubDir = SUBTITLE_DIR_NAMES.has(sImmediateLower);
    const subParentForNested = splitParentAndName(sGrandParent).name.toLowerCase();

    let matched = null;
    for (const v of videoInfo) {
      if (sParentLower === v.parentLower && subtitleMatchesVideoStem(sStemLower, v.stemLower)) {
        matched = v;
        break;
      }
      if (
        inSubDir &&
        sGrandParent === v.parentLower &&
        subtitleMatchesVideoStem(sStemLower, v.stemLower)
      ) {
        matched = v;
        break;
      }
      if (sImmediateLower === v.stemLower && SUBTITLE_DIR_NAMES.has(subParentForNested)) {
        matched = v;
        break;
      }
    }

    if (matched) {
      byVideoRel.get(matched.rel).push(sub);
    } else {
      unmatched.push(sub);
    }
  }

  // Single-video convenience fallback (common for movies with e.g. English.srt)
  if (videoInfo.length === 1 && unmatched.length > 0) {
    const onlyRel = videoInfo[0].rel;
    for (const sub of unmatched) byVideoRel.get(onlyRel).push(sub);
  }

  return byVideoRel;
}

export function formatEpisodeDisplayCode(info, isMovie) {
  if (isMovie) return "";
  const season = info.season;
  const epNum = info.episode_number;
  const pad2 = (n) => String(n).padStart(2, "0");
  if (info.is_extra) {
    if (Number.isInteger(season) && Number.isInteger(epNum)) {
      return `S${pad2(season)}E${pad2(epNum)}`;
    }
    return "EXTRA";
  }
  if (Number.isInteger(season) && Number.isInteger(epNum)) {
    return `S${pad2(season)}E${pad2(epNum)}`;
  }
  if (Number.isInteger(epNum)) {
    return `Ep ${pad2(epNum)}`;
  }
  if (Number.isInteger(info.disc)) {
    return `D${info.disc}`;
  }
  return "";
}
