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
import { createVaultEpisodeMetadata, createVaultShowMetadata } from "./types.js";
import {
  formatEpisodeDisplayCode,
  guessImageMimeType,
  guessVideoMimeType,
  matchSubtitlesToVideos,
  pickLocalPoster,
  splitParentAndName,
  stripExtension,
} from "./upload-files.js";
import { createSpeedTracker, ensureNotAborted, uploadEncryptedBlob } from "./upload-transport.js";

const META_AAD = "notflix-meta-v1";
const vttEncoder = new TextEncoder();

// Stage 1: Order selected video files via WASM and match subtitle files.
async function orderAndMatchMedia(videoItems, subtitleItems, isTv) {
  const videoByRel = new Map(videoItems.map((it) => [it.relativePath, it]));
  let orderedMeta = [];
  try {
    const wasmOrder = await orderSelectedFiles(
      videoItems.map((it) => ({ relative_path: it.relativePath, file_size: it.file.size })),
    );
    if (Array.isArray(wasmOrder) && wasmOrder.length > 0) {
      orderedMeta = wasmOrder.filter((m) => videoByRel.has(m.relative_path));
    }
  } catch {
    orderedMeta = [];
  }
  if (orderedMeta.length === 0) {
    orderedMeta = videoItems.map((it) => {
      const name = splitParentAndName(it.relativePath).name;
      return {
        relative_path: it.relativePath,
        filename: name,
        title: stripExtension(name).replace(/[._]+/g, " ").trim(),
        season: isTv ? 1 : null,
        episode_number: null,
        disc: null,
        is_extra: false,
      };
    });
  }
  return {
    videoByRel,
    orderedMeta,
    matchedSubsByVideo: matchSubtitlesToVideos(orderedMeta, subtitleItems),
  };
}

async function convertMatchedSubtitles(rawSubs, videoRelPath, signal, isCancelled) {
  const subEntries = [];
  for (let sIdx = 0; sIdx < rawSubs.length; sIdx++) {
    ensureNotAborted(signal, isCancelled);
    const subItem = rawSubs[sIdx];
    try {
      const converted = await convertSubtitleFileToVtt(subItem.file, videoRelPath, subItem.relativePath);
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
  return subEntries;
}

// Stage 2: Probe headers, optionally remux audio to AAC, capture thumbnails & convert subtitles.
async function prepareEpisodesForUpload(ctx, { orderedMeta, videoByRel, matchedSubsByVideo }) {
  const { isTv, options, signal, isCancelled, onStage } = ctx;
  const preparedEpisodes = [];
  const total = Math.max(orderedMeta.length, 1);

  for (let i = 0; i < orderedMeta.length; i++) {
    ensureNotAborted(signal, isCancelled);
    const info = orderedMeta[i];
    const originalFile = videoByRel.get(info.relative_path).file;
    const baseName = info.filename || splitParentAndName(info.relative_path).name;
    const pct = Math.round((i / total) * 10);

    onStage(`Inspecting ${i + 1} of ${orderedMeta.length}: ${baseName}`, "Checking codecs & chapters", pct);
    const probed = await inspectVideoHeader(originalFile, { filename: baseName });
    let playableFile = originalFile;
    let finalFilename = baseName;

    if (probed.needsRemuxHint && options.remuxEnabled) {
      const remuxLabel = `Remuxing audio to AAC (${i + 1}/${orderedMeta.length}): ${baseName}`;
      onStage(remuxLabel, "Loading ffmpeg.wasm…", pct);
      playableFile = await remuxVideoToAacMp4(originalFile, {
        audioIndex: 0,
        onProgress: ({ progress }) => {
          if (!signal.aborted) {
            onStage(remuxLabel, `${Math.round(progress * 100)}% remuxed`, Math.round(progress * 10));
          }
        },
      });
      finalFilename = playableFile.name || `${stripExtension(baseName)}.mp4`;
    }

    const meta = await extractVideoMetadataAndThumbnail(playableFile, { captureThumbnail: true });
    const subEntries = await convertMatchedSubtitles(
      matchedSubsByVideo.get(info.relative_path) || [],
      info.relative_path,
      signal,
      isCancelled,
    );

    const seasonVal = isTv ? (info.season ?? 1) : null;
    const epNumVal = isTv ? (info.episode_number ?? i + 1) : null;
    preparedEpisodes.push({
      id: randomUuid(),
      playableFile,
      filename: finalFilename,
      relativePath: info.relative_path,
      mimeType: guessVideoMimeType(playableFile, finalFilename),
      title: info.title || stripExtension(finalFilename).replace(/[._]+/g, " ").trim(),
      season: seasonVal,
      episodeNumber: epNumVal,
      disc: info.disc ?? null,
      isExtra: Boolean(info.is_extra),
      displayCode: formatEpisodeDisplayCode({ ...info, season: seasonVal, episode_number: epNumVal }, !isTv),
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
async function detectIntrosForEpisodes(ctx, preparedEpisodes) {
  const { options, isTv, signal, isCancelled, onStage } = ctx;
  if (!options.detectIntrosEnabled || !isTv || preparedEpisodes.length < 2) return false;
  ensureNotAborted(signal, isCancelled);
  onStage("Detecting intros (chapters/audio/visual)…", "Starting…", 10);
  try {
    const introResults = await runBrowserIntroDetection(
      preparedEpisodes.map((ep) => ({
        id: ep.id,
        filename: ep.filename,
        season: ep.season ?? 1,
        durationSec: ep.durationSec,
        fileOrUrl: ep.playableFile,
        chapters: ep.chapters,
        subtitleVtts: ep.subtitles.map((s) => s.vttText).filter(Boolean),
      })),
      {
        onProgress: ({ stage, current, total }) => {
          if (!signal.aborted) {
            onStage("Detecting intros (chapters/audio/visual)…", `${stage} ${current}/${total}`, 10);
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
    return true;
  } catch (err) {
    // Intro detection is best-effort and must not block upload
    console.warn("[notflix-upload] Intro detection failed:", err);
    return false;
  }
}

// Stage 4: Best-effort client-side storyboard sprite generation.
async function generateStoryboardsForEpisodes(ctx, preparedEpisodes) {
  const { options, signal, isCancelled, onStage } = ctx;
  if (!options.storyboardsEnabled) return;
  for (let i = 0; i < preparedEpisodes.length; i++) {
    ensureNotAborted(signal, isCancelled);
    const ep = preparedEpisodes[i];
    if (ep.durationSec <= 0) continue;
    const label = `Generating storyboard ${i + 1} of ${preparedEpisodes.length}: ${ep.filename}`;
    onStage(label, "Client-side preview", 12);
    try {
      ep.storyboard = await generateStoryboardSprite(ep.playableFile, ep.durationSec, {
        onProgress: ({ current, total }) => {
          if (!signal.aborted) onStage(label, `Frame ${current}/${total}`, 12);
        },
      });
    } catch {
      ep.storyboard = null;
    }
  }
}

// Stage 5: Resolve show poster (local image -> browser TVMaze lookup -> first episode thumbnail).
async function resolveShowPosterBlob(ctx, preparedEpisodes, effectiveTitle, existingMeta) {
  const { posterItems, isExisting, options, signal, isCancelled, onStage } = ctx;
  ensureNotAborted(signal, isCancelled);
  let posterBlob = null;
  let posterMime = null;
  const needsNewPoster = !isExisting || !existingMeta?.poster_blob_id;
  const localPoster = pickLocalPoster(posterItems);

  if (localPoster) {
    posterBlob = localPoster.file;
    posterMime = guessImageMimeType(localPoster.file, localPoster.relativePath);
  } else if (needsNewPoster && options.fetchPosterEnabled) {
    onStage(`Fetching cover art for "${effectiveTitle}"…`, "TVMaze lookup", 14);
    const fetched = await fetchPosterInBrowser(effectiveTitle);
    if (fetched) {
      posterBlob = fetched;
      posterMime = guessImageMimeType(fetched, "poster.jpg");
    }
  }
  if (!posterBlob && needsNewPoster) {
    const fallbackThumb = preparedEpisodes.find((ep) => ep.thumbnailBlob)?.thumbnailBlob || null;
    if (fallbackThumb) {
      posterBlob = fallbackThumb;
      posterMime = guessImageMimeType(fallbackThumb, "poster.jpg");
    }
  }
  return { posterBlob, posterMime };
}

function estimateTotalPlainBytes(preparedEpisodes, posterBlob) {
  return (
    preparedEpisodes.reduce((sum, ep) => {
      const subSz = ep.subtitles.reduce((acc, s) => acc + vttEncoder.encode(s.vttText || "").byteLength, 0);
      return sum + ep.playableFile.size + (ep.thumbnailBlob?.size || 0) + (ep.storyboard?.spriteBlob?.size || 0) + subSz;
    }, 0) + (posterBlob?.size || 0)
  );
}

async function uploadEpisodeAssets(ep, index, total, { uploadAsset, progress }) {
  const videoLabel =
    total > 1 ? `Encrypting ${index + 1} of ${total}: ${ep.filename}` : `Encrypting: ${ep.filename}`;
  progress.report(videoLabel, 0);
  const videoUp = await uploadAsset(ep.playableFile, "video", {
    useStreaming: true,
    onBytes: (b) => progress.report(videoLabel, b),
  });
  progress.advance(ep.playableFile.size);

  let thumbBlobId = null;
  if (ep.thumbnailBlob) {
    thumbBlobId = (await uploadAsset(ep.thumbnailBlob, "thumbnail")).blobId;
    progress.advance(ep.thumbnailBlob.size);
  }

  let storyboardBlobId = null;
  let storyboardMeta = null;
  if (ep.storyboard?.spriteBlob) {
    storyboardBlobId = (await uploadAsset(ep.storyboard.spriteBlob, "storyboard")).blobId;
    storyboardMeta = ep.storyboard.meta || null;
    progress.advance(ep.storyboard.spriteBlob.size);
  }

  const uploadedSubs = [];
  for (const sub of ep.subtitles) {
    const vttBlob = new Blob([sub.vttText], { type: "text/vtt" });
    const sUp = await uploadAsset(vttBlob, "subtitle");
    progress.advance(vttBlob.size);
    uploadedSubs.push({ index: sub.index, blob_id: sUp.blobId, label: sub.label, lang: sub.lang, format: "vtt" });
  }

  return createVaultEpisodeMetadata({
    ...ep,
    blob_id: videoUp.blobId,
    thumb_blob_id: thumbBlobId,
    storyboard_blob_id: storyboardBlobId,
    storyboard_meta: storyboardMeta,
    subtitles: uploadedSubs,
  });
}

// Stage 6: Encrypt & upload all blobs, wrap PQ keys, and commit the vault item.
async function uploadAndCommitVaultItem(ctx, payload) {
  const { visibility, isExisting, initialTargetShowId, signal, isCancelled, uploadedIds, onUploadId, onProgress, onStage } = ctx;
  const { preparedEpisodes, posterBlob, posterMime, itemKey, effectiveTitle, effectiveMediaType, existingMeta, introDetectionRan } = payload;

  const targetItemId = isExisting ? initialTargetShowId : null;
  const totalPlainBytes = estimateTotalPlainBytes(preparedEpisodes, posterBlob);
  let completedBytes = 0;
  const computeSpeed = createSpeedTracker();
  const progress = {
    report(label, deltaBytes = 0) {
      const currentBytes = completedBytes + deltaBytes;
      onProgress({
        label,
        uploadedBytes: currentBytes,
        totalBytes: Math.max(totalPlainBytes, currentBytes, 1),
        speedBps: computeSpeed(currentBytes),
        idleStatus: "Encrypting & uploading…",
      });
    },
    advance(bytes) { completedBytes += bytes; },
  };
  const uploadAsset = (fileOrBlob, blobKind, extra = {}) =>
    uploadEncryptedBlob({ fileOrBlob, itemKey, blobKind, itemId: targetItemId, signal, isCancelled, uploadedIds, onUploadId, ...extra });

  let uploadedPosterBlobId = existingMeta?.poster_blob_id || null;
  let uploadedPosterMime = existingMeta?.poster_mime || null;
  let posterChanged = false;
  if (posterBlob) {
    progress.report("Encrypting & uploading poster…", 0);
    const posterUp = await uploadAsset(posterBlob, "poster", {
      onBytes: (b) => progress.report("Encrypting & uploading poster…", b),
    });
    progress.advance(posterBlob.size);
    uploadedPosterBlobId = posterUp.blobId;
    uploadedPosterMime = posterMime || "image/jpeg";
    posterChanged = true;
  }

  const metadataEpisodes = [];
  for (let i = 0; i < preparedEpisodes.length; i++) {
    ensureNotAborted(signal, isCancelled);
    metadataEpisodes.push(await uploadEpisodeAssets(preparedEpisodes[i], i, preparedEpisodes.length, { uploadAsset, progress }));
  }

  ensureNotAborted(signal, isCancelled);
  onStage("Wrapping post-quantum keys & saving vault item…", "Finalizing", 99);
  const metadata = createVaultShowMetadata({
    version: 1,
    name: effectiveTitle,
    media_type: effectiveMediaType,
    manual_order: Boolean(existingMeta?.manual_order),
    intro_scanned_at: isExisting ? null : introDetectionRan ? new Date().toISOString() : null,
    poster_blob_id: uploadedPosterBlobId,
    poster_mime: uploadedPosterMime,
    episodes: isExisting ? [...(existingMeta?.episodes || []), ...metadataEpisodes] : metadataEpisodes,
  });
  const encryptedMetaB64 = bytesToB64Url(await encryptJsonWithKey(itemKey.raw, metadata, META_AAD));

  if (isExisting) {
    const patchBody = { encrypted_metadata: encryptedMetaB64, add_upload_ids: uploadedIds };
    if (posterChanged && uploadedPosterBlobId) patchBody.poster_blob_id = uploadedPosterBlobId;
    await api(`/api/vault/items/${encodePath(initialTargetShowId)}`, { method: "PATCH", body: JSON.stringify(patchBody), signal });
    return;
  }

  const keysRes = await api("/api/vault/users/keys", { signal });
  const allUsers = Array.isArray(keysRes?.users) ? keysRes.users : [];
  const recipients = visibility === "shared" ? allUsers : allUsers.filter((u) => u.user_id === state.currentUser?.id);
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
  if (createRes?.item?.id) setVaultItemKey(createRes.item.id, itemKey);
}

export async function executeE2eeUploadPipeline(ctx) {
  const { videoItems, subtitleItems, isTv, isExisting, title, mediaType, existingVaultItem, existingShowSummary, existingKey, onStage } = ctx;

  onStage("Ordering files & preparing subtitles…", "Local WASM", 0);
  const ordered = await orderAndMatchMedia(videoItems, subtitleItems, isTv);
  const preparedEpisodes = await prepareEpisodesForUpload(ctx, ordered);
  const introDetectionRan = await detectIntrosForEpisodes(ctx, preparedEpisodes);
  await generateStoryboardsForEpisodes(ctx, preparedEpisodes);

  const existingMeta = existingVaultItem?.metadata || null;
  const effectiveTitle = isExisting ? existingMeta?.name || existingShowSummary?.name || title || "Show" : title;
  const effectiveMediaType = isExisting ? existingMeta?.media_type || "tv" : mediaType;
  const { posterBlob, posterMime } = await resolveShowPosterBlob(ctx, preparedEpisodes, effectiveTitle, existingMeta);

  const itemKey = isExisting ? existingKey : await generateItemKey();
  await uploadAndCommitVaultItem(ctx, {
    preparedEpisodes,
    posterBlob,
    posterMime,
    itemKey,
    effectiveTitle,
    effectiveMediaType,
    existingMeta,
    introDetectionRan,
  });
  return { uploadedCount: preparedEpisodes.length, effectiveTitle };
}
