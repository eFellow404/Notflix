// Client-side zero-knowledge E2EE upload pipeline decomposed into clear stages.

import { api, encodePath } from "./utils.js";
import { state } from "./state.js";
import {
  bytesToB64Url,
  encryptJsonWithKey,
  generateItemKey,
  randomUuid,
  setVaultItemKey,
  wrapItemKeyForUsers,
} from "./crypto.js";
import {
  convertSubtitleFileToVtt,
  extractVideoMetadataAndThumbnail,
  fetchPosterInBrowser,
  generateStoryboardSprite,
  inspectVideoHeader,
  orderSelectedFiles,
  runBrowserIntroDetection,
} from "./client-media.js";
import { remuxVideoToAacMp4 } from "./client-remux.js";
import {
  formatEpisodeDisplayCode,
  guessImageMimeType,
  guessVideoMimeType,
  matchSubtitlesToVideos,
  pickLocalPoster,
  splitParentAndName,
  stripExtension,
} from "./upload-files.js";
import {
  createSpeedTracker,
  ensureNotAborted,
  uploadEncryptedBlob,
} from "./upload-transport.js";

const META_AAD = "notflix-meta-v1";
const vttEncoder = new TextEncoder();

// Stage 1: Order selected video files via WASM and match subtitle files.
async function orderAndMatchMedia(videoItems, subtitleItems, isTv) {
  const videoByRel = new Map(videoItems.map((it) => [it.relativePath, it]));
  let orderedMeta = [];
  try {
    const wasmOrder = await orderSelectedFiles(
      videoItems.map((it) => ({
        relative_path: it.relativePath,
        file_size: it.file.size,
      })),
    );
    if (Array.isArray(wasmOrder) && wasmOrder.length > 0) {
      orderedMeta = wasmOrder.filter((m) => videoByRel.has(m.relative_path));
    }
  } catch {
    orderedMeta = [];
  }
  if (orderedMeta.length === 0) {
    orderedMeta = videoItems.map((it) => ({
      relative_path: it.relativePath,
      filename: splitParentAndName(it.relativePath).name,
      title: stripExtension(splitParentAndName(it.relativePath).name).replace(/[._]+/g, " ").trim(),
      season: isTv ? 1 : null,
      episode_number: null,
      disc: null,
      is_extra: false,
    }));
  }
  return {
    videoByRel,
    orderedMeta,
    matchedSubsByVideo: matchSubtitlesToVideos(orderedMeta, subtitleItems),
  };
}

// Stage 2: Probe headers, optionally remux audio to AAC, capture thumbnails & convert subtitles.
async function prepareEpisodesForUpload({
  orderedMeta,
  videoByRel,
  matchedSubsByVideo,
  isTv,
  remuxEnabled,
  signal,
  isCancelled,
  onStage,
}) {
  const preparedEpisodes = [];
  for (let i = 0; i < orderedMeta.length; i++) {
    ensureNotAborted(signal, isCancelled);
    const info = orderedMeta[i];
    const srcItem = videoByRel.get(info.relative_path);
    const originalFile = srcItem.file;
    const baseName = info.filename || splitParentAndName(info.relative_path).name;
    const epId = randomUuid();

    onStage(
      `Inspecting ${i + 1} of ${orderedMeta.length}: ${baseName}`,
      "Checking codecs & chapters",
      Math.round((i / Math.max(orderedMeta.length, 1)) * 10),
    );

    const probed = await inspectVideoHeader(originalFile);
    let playableFile = originalFile;
    let finalFilename = baseName;

    if (probed.needsRemuxHint && remuxEnabled) {
      onStage(
        `Remuxing audio to AAC (${i + 1}/${orderedMeta.length}): ${baseName}`,
        "Loading ffmpeg.wasm…",
        Math.round((i / Math.max(orderedMeta.length, 1)) * 10),
      );
      playableFile = await remuxVideoToAacMp4(originalFile, {
        audioIndex: 0,
        onProgress: ({ progress }) => {
          if (!signal.aborted) {
            onStage(
              `Remuxing audio to AAC (${i + 1}/${orderedMeta.length}): ${baseName}`,
              `${Math.round(progress * 100)}% remuxed`,
              Math.round(progress * 10),
            );
          }
        },
      });
      finalFilename = playableFile.name || `${stripExtension(baseName)}.mp4`;
    }

    const meta = await extractVideoMetadataAndThumbnail(playableFile, {
      captureThumbnail: true,
    });

    const subEntries = [];
    const rawSubs = matchedSubsByVideo.get(info.relative_path) || [];
    for (let sIdx = 0; sIdx < rawSubs.length; sIdx++) {
      ensureNotAborted(signal, isCancelled);
      const subItem = rawSubs[sIdx];
      try {
        const converted = await convertSubtitleFileToVtt(
          subItem.file,
          info.relative_path,
          subItem.relativePath,
        );
        subEntries.push({
          index: sIdx,
          label: converted.label || subItem.file.name,
          lang: converted.lang || "und",
          format: "vtt",
          vttText: converted.vttText,
        });
      } catch {
        // Skip unreadable subtitle cleanly
      }
    }

    const seasonVal = isTv ? (info.season ?? 1) : null;
    const epNumVal = isTv ? (info.episode_number ?? i + 1) : null;
    preparedEpisodes.push({
      id: epId,
      playableFile,
      filename: finalFilename,
      relativePath: info.relative_path,
      mimeType: guessVideoMimeType(playableFile, finalFilename),
      title: info.title || stripExtension(finalFilename).replace(/[._]+/g, " ").trim(),
      season: seasonVal,
      episodeNumber: epNumVal,
      disc: info.disc ?? null,
      isExtra: Boolean(info.is_extra),
      displayCode: formatEpisodeDisplayCode(
        { ...info, season: seasonVal, episode_number: epNumVal },
        !isTv,
      ),
      durationSec: Number.isFinite(meta.durationSec) ? meta.durationSec : 0,
      fileSize: playableFile.size,
      chapters: probed.chapters || [],
      thumbnailBlob: meta.thumbnailBlob || null,
      storyboard: null,
      subtitles: subEntries,
      introStartSec: null,
      introEndSec: null,
      introConfidence: null,
      introSource: null,
      outroStartSec: null,
      outroSource: null,
    });
  }
  return preparedEpisodes;
}

// Stage 3: Best-effort browser intro/outro detection for multi-episode TV uploads.
async function detectIntrosForEpisodes({
  preparedEpisodes,
  detectIntrosEnabled,
  isTv,
  signal,
  isCancelled,
  onStage,
}) {
  if (!detectIntrosEnabled || !isTv || preparedEpisodes.length < 2) return;
  ensureNotAborted(signal, isCancelled);
  onStage("Detecting intros (chapters/audio/visual)…", "Starting…", 10);
  try {
    const introResults = await runBrowserIntroDetection(
      preparedEpisodes.map((ep) => ({
        id: ep.id,
        season: ep.season ?? 1,
        durationSec: ep.durationSec,
        fileOrUrl: ep.playableFile,
        chapters: ep.chapters,
        subtitleVtts: ep.subtitles.map((s) => s.vttText).filter(Boolean),
      })),
      {
        onProgress: ({ stage, current, total }) => {
          if (!signal.aborted) {
            onStage(
              "Detecting intros (chapters/audio/visual)…",
              `${stage} ${current}/${total}`,
              10,
            );
          }
        },
      },
    );
    for (const ep of preparedEpisodes) {
      const hit = introResults.get(ep.id);
      if (!hit) continue;
      ep.introStartSec = hit.intro_start_sec ?? null;
      ep.introEndSec = hit.intro_end_sec ?? null;
      ep.introConfidence = hit.intro_confidence ?? null;
      ep.introSource = hit.intro_source ?? null;
      ep.outroStartSec = hit.outro_start_sec ?? null;
      ep.outroSource = hit.outro_source ?? null;
    }
  } catch {
    // Intro detection is best-effort and must not block upload
  }
}

// Stage 4: Best-effort client-side storyboard sprite generation.
async function generateStoryboardsForEpisodes({
  preparedEpisodes,
  storyboardsEnabled,
  signal,
  isCancelled,
  onStage,
}) {
  if (!storyboardsEnabled) return;
  for (let i = 0; i < preparedEpisodes.length; i++) {
    ensureNotAborted(signal, isCancelled);
    const ep = preparedEpisodes[i];
    if (ep.durationSec <= 0) continue;
    onStage(
      `Generating storyboard ${i + 1} of ${preparedEpisodes.length}: ${ep.filename}`,
      "Client-side preview",
      12,
    );
    try {
      ep.storyboard = await generateStoryboardSprite(ep.playableFile, ep.durationSec, {
        onProgress: ({ current, total }) => {
          if (!signal.aborted) {
            onStage(
              `Generating storyboard ${i + 1} of ${preparedEpisodes.length}: ${ep.filename}`,
              `Frame ${current}/${total}`,
              12,
            );
          }
        },
      });
    } catch {
      ep.storyboard = null;
    }
  }
}

// Stage 5: Resolve show poster (local image -> browser TVMaze lookup -> first episode thumbnail).
async function resolveShowPosterBlob({
  posterItems,
  preparedEpisodes,
  effectiveTitle,
  isExisting,
  existingMeta,
  fetchPosterEnabled,
  signal,
  isCancelled,
  onStage,
}) {
  ensureNotAborted(signal, isCancelled);
  let posterBlob = null;
  let posterMime = null;
  const localPoster = pickLocalPoster(posterItems);
  if (localPoster) {
    posterBlob = localPoster.file;
    posterMime = guessImageMimeType(localPoster.file, localPoster.relativePath);
  } else if ((!isExisting || !existingMeta?.poster_blob_id) && fetchPosterEnabled) {
    onStage(`Fetching cover art for "${effectiveTitle}"…`, "TVMaze lookup", 14);
    const fetched = await fetchPosterInBrowser(effectiveTitle);
    if (fetched) {
      posterBlob = fetched;
      posterMime = guessImageMimeType(fetched, "poster.jpg");
    }
  }
  if (!posterBlob && (!isExisting || !existingMeta?.poster_blob_id)) {
    const fallbackThumb = preparedEpisodes.find((ep) => ep.thumbnailBlob)?.thumbnailBlob || null;
    if (fallbackThumb) {
      posterBlob = fallbackThumb;
      posterMime = guessImageMimeType(fallbackThumb, "poster.jpg");
    }
  }
  return { posterBlob, posterMime };
}

// Stage 6: Encrypt & upload all blobs, wrap PQ keys, and commit the vault item.
async function uploadAndCommitVaultItem({
  preparedEpisodes,
  posterBlob,
  posterMime,
  itemKey,
  effectiveTitle,
  effectiveMediaType,
  visibility,
  isExisting,
  existingMeta,
  initialTargetShowId,
  signal,
  isCancelled,
  uploadedIds,
  onUploadId,
  onProgress,
  onStage,
}) {
  const targetItemId = isExisting ? initialTargetShowId : null;
  const totalPlainBytes =
    preparedEpisodes.reduce((sum, ep) => {
      const thumbSz = ep.thumbnailBlob?.size || 0;
      const sbSz = ep.storyboard?.spriteBlob?.size || 0;
      const subSz = ep.subtitles.reduce(
        (acc, s) => acc + vttEncoder.encode(s.vttText || "").byteLength,
        0,
      );
      return sum + ep.playableFile.size + thumbSz + sbSz + subSz;
    }, 0) + (posterBlob?.size || 0);

  let completedBytes = 0;
  const computeSpeed = createSpeedTracker();
  const report = (label, currentBytes) => {
    const total = Math.max(totalPlainBytes, currentBytes, 1);
    onProgress({
      label,
      uploadedBytes: currentBytes,
      totalBytes: total,
      speedBps: computeSpeed(currentBytes),
      idleStatus: "Encrypting & uploading…",
    });
  };

  let uploadedPosterBlobId = existingMeta?.poster_blob_id || null;
  let uploadedPosterMime = existingMeta?.poster_mime || null;
  let posterChanged = false;
  if (posterBlob) {
    report("Encrypting & uploading poster…", completedBytes);
    const posterUp = await uploadEncryptedBlob({
      fileOrBlob: posterBlob,
      itemKey,
      blobKind: "poster",
      itemId: targetItemId,
      signal,
      isCancelled,
      uploadedIds,
      onUploadId,
      onBytes: (b) => report("Encrypting & uploading poster…", completedBytes + b),
    });
    completedBytes += posterBlob.size;
    uploadedPosterBlobId = posterUp.blobId;
    uploadedPosterMime = posterMime || "image/jpeg";
    posterChanged = true;
  }

  const metadataEpisodes = [];
  for (let i = 0; i < preparedEpisodes.length; i++) {
    ensureNotAborted(signal, isCancelled);
    const ep = preparedEpisodes[i];
    const videoLabel =
      preparedEpisodes.length > 1
        ? `Encrypting ${i + 1} of ${preparedEpisodes.length}: ${ep.filename}`
        : `Encrypting: ${ep.filename}`;

    report(videoLabel, completedBytes);
    const videoUp = await uploadEncryptedBlob({
      fileOrBlob: ep.playableFile,
      itemKey,
      blobKind: "video",
      itemId: targetItemId,
      signal,
      isCancelled,
      useStreaming: true,
      uploadedIds,
      onUploadId,
      onBytes: (b) => report(videoLabel, completedBytes + b),
    });
    completedBytes += ep.playableFile.size;

    let thumbBlobId = null;
    if (ep.thumbnailBlob) {
      const tUp = await uploadEncryptedBlob({
        fileOrBlob: ep.thumbnailBlob,
        itemKey,
        blobKind: "thumbnail",
        itemId: targetItemId,
        signal,
        isCancelled,
        uploadedIds,
        onUploadId,
      });
      completedBytes += ep.thumbnailBlob.size;
      thumbBlobId = tUp.blobId;
    }

    let storyboardBlobId = null;
    let storyboardMeta = null;
    if (ep.storyboard?.spriteBlob) {
      const sbUp = await uploadEncryptedBlob({
        fileOrBlob: ep.storyboard.spriteBlob,
        itemKey,
        blobKind: "storyboard",
        itemId: targetItemId,
        signal,
        isCancelled,
        uploadedIds,
        onUploadId,
      });
      completedBytes += ep.storyboard.spriteBlob.size;
      storyboardBlobId = sbUp.blobId;
      storyboardMeta = ep.storyboard.meta || null;
    }

    const uploadedSubs = [];
    for (const sub of ep.subtitles) {
      const vttBlob = new Blob([sub.vttText], { type: "text/vtt" });
      const sUp = await uploadEncryptedBlob({
        fileOrBlob: vttBlob,
        itemKey,
        blobKind: "subtitle",
        itemId: targetItemId,
        signal,
        isCancelled,
        uploadedIds,
        onUploadId,
      });
      completedBytes += vttBlob.size;
      uploadedSubs.push({
        index: sub.index,
        blob_id: sUp.blobId,
        label: sub.label,
        lang: sub.lang,
        format: "vtt",
      });
    }

    metadataEpisodes.push({
      id: ep.id,
      blob_id: videoUp.blobId,
      mime_type: ep.mimeType,
      filename: ep.filename,
      relative_path: ep.relativePath,
      title: ep.title,
      season: ep.season,
      episode_number: ep.episodeNumber,
      disc: ep.disc,
      is_extra: ep.isExtra,
      display_code: ep.displayCode,
      duration_sec: ep.durationSec,
      file_size: ep.fileSize,
      thumb_blob_id: thumbBlobId,
      storyboard_blob_id: storyboardBlobId,
      storyboard_meta: storyboardMeta,
      subtitles: uploadedSubs,
      intro_start_sec: ep.introStartSec,
      intro_end_sec: ep.introEndSec,
      intro_confidence: ep.introConfidence,
      intro_source: ep.introSource,
      outro_start_sec: ep.outroStartSec,
      outro_source: ep.outroSource,
    });
  }

  ensureNotAborted(signal, isCancelled);
  onStage("Wrapping post-quantum keys & saving vault item…", "Finalizing", 99);
  const metadata = {
    version: 1,
    name: effectiveTitle,
    media_type: effectiveMediaType,
    manual_order: Boolean(existingMeta?.manual_order),
    poster_blob_id: uploadedPosterBlobId,
    poster_mime: uploadedPosterMime,
    episodes: isExisting
      ? [...(existingMeta?.episodes || []), ...metadataEpisodes]
      : metadataEpisodes,
  };
  const encryptedMetaB64 = bytesToB64Url(await encryptJsonWithKey(itemKey.raw, metadata, META_AAD));

  if (isExisting) {
    const patchBody = {
      encrypted_metadata: encryptedMetaB64,
      add_upload_ids: uploadedIds,
    };
    if (posterChanged && uploadedPosterBlobId) {
      patchBody.poster_blob_id = uploadedPosterBlobId;
    }
    await api(`/api/vault/items/${encodePath(initialTargetShowId)}`, {
      method: "PATCH",
      body: JSON.stringify(patchBody),
      signal,
    });
    return;
  }

  const keysRes = await api("/api/vault/users/keys", { signal });
  const allUsers = Array.isArray(keysRes?.users) ? keysRes.users : [];
  const recipients =
    visibility === "shared"
      ? allUsers
      : allUsers.filter((u) => u.user_id === state.currentUser?.id);
  if (recipients.length === 0) {
    throw new Error("Could not find your post-quantum public key to wrap this item.");
  }
  const wrappedKeys = await wrapItemKeyForUsers(itemKey.raw, recipients);
  const createRes = await api("/api/vault/items", {
    method: "POST",
    body: JSON.stringify({
      visibility,
      encrypted_metadata: encryptedMetaB64,
      poster_blob_id: uploadedPosterBlobId || undefined,
      upload_ids: uploadedIds,
      keys: wrappedKeys,
    }),
    signal,
  });
  if (createRes?.item?.id) {
    setVaultItemKey(createRes.item.id, itemKey);
  }
}

export async function executeE2eeUploadPipeline({
  videoItems,
  subtitleItems,
  posterItems,
  isTv,
  isExisting,
  title,
  mediaType,
  visibility,
  initialTargetShowId,
  existingVaultItem,
  existingShowSummary,
  existingKey,
  options,
  signal,
  isCancelled,
  uploadedIds,
  onUploadId,
  onProgress,
  onStage,
}) {
  onStage("Ordering files & preparing subtitles…", "Local WASM", 0);
  const { videoByRel, orderedMeta, matchedSubsByVideo } = await orderAndMatchMedia(
    videoItems,
    subtitleItems,
    isTv,
  );

  const preparedEpisodes = await prepareEpisodesForUpload({
    orderedMeta,
    videoByRel,
    matchedSubsByVideo,
    isTv,
    remuxEnabled: options.remuxEnabled,
    signal,
    isCancelled,
    onStage,
  });

  await detectIntrosForEpisodes({
    preparedEpisodes,
    detectIntrosEnabled: options.detectIntrosEnabled,
    isTv,
    signal,
    isCancelled,
    onStage,
  });

  await generateStoryboardsForEpisodes({
    preparedEpisodes,
    storyboardsEnabled: options.storyboardsEnabled,
    signal,
    isCancelled,
    onStage,
  });

  const existingMeta = existingVaultItem?.metadata || null;
  const effectiveTitle = isExisting
    ? existingMeta?.name || existingShowSummary?.name || title || "Show"
    : title;
  const effectiveMediaType = isExisting ? existingMeta?.media_type || "tv" : mediaType;

  const { posterBlob, posterMime } = await resolveShowPosterBlob({
    posterItems,
    preparedEpisodes,
    effectiveTitle,
    isExisting,
    existingMeta,
    fetchPosterEnabled: options.fetchPosterEnabled,
    signal,
    isCancelled,
    onStage,
  });

  const itemKey = isExisting ? existingKey : await generateItemKey();
  await uploadAndCommitVaultItem({
    preparedEpisodes,
    posterBlob,
    posterMime,
    itemKey,
    effectiveTitle,
    effectiveMediaType,
    visibility,
    isExisting,
    existingMeta,
    initialTargetShowId,
    signal,
    isCancelled,
    uploadedIds,
    onUploadId,
    onProgress,
    onStage,
  });

  return { uploadedCount: preparedEpisodes.length, effectiveTitle };
}
