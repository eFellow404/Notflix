// Episode media source attachment: network streaming, zero-knowledge E2EE SW streams,
// and offline cached playback with monotonic load-token cancellation & object URL cleanup.

import { encodePath, showToast } from "./utils.js";
import { state } from "./state.js";
import { loadEpisodeTracks, loadOfflineSubtitleTracks } from "./player-tracks.js";
import { isEpisodeOffline, resolveOfflinePlaybackSource } from "./offline.js";
import {
  clearHoverPreview,
  loadDirectStoryboard,
  resetPreviewForEpisode,
} from "./player-preview.js";
import {
  decryptVaultSubtitles,
  ensureSwKeyForBlob,
  fetchVaultBlobDecrypted,
  getVaultBlobMeta,
} from "./vault-api.js";

let episodeLoadToken = 0;

export function nextEpisodeLoadToken() {
  episodeLoadToken += 1;
  return episodeLoadToken;
}

export function invalidateEpisodeLoadToken() {
  episodeLoadToken += 1;
}

function isLoadStale(loadToken, epId) {
  return loadToken !== episodeLoadToken || state.currentEpisode?.id !== epId;
}

export function revokeActiveOfflineUrls() {
  if (state.activeOfflineObjectUrl) {
    URL.revokeObjectURL(state.activeOfflineObjectUrl);
    state.activeOfflineObjectUrl = null;
  }
}

function attachNetworkSource(video, canonical) {
  if (video) {
    video.pause();
    video.src = `/api/episodes/${encodePath(canonical.id)}/stream`;
    video.load();
  }
  loadEpisodeTracks(canonical.id, ++state.tracksRequestToken);
  resetPreviewForEpisode(canonical, canonical.duration_sec || 0);
}

function loadE2eeEpisodeAssets(itemId, canonical, loadToken, { loadSubs = true } = {}) {
  if (loadSubs && Array.isArray(canonical.subtitles) && canonical.subtitles.length > 0) {
    void (async () => {
      const decryptedSubs = await decryptVaultSubtitles(itemId, canonical.subtitles);
      if (isLoadStale(loadToken, canonical.id)) return;
      if (decryptedSubs.length > 0) loadOfflineSubtitleTracks(decryptedSubs);
    })();
  }

  resetPreviewForEpisode(canonical, canonical.duration_sec || 0);
  if (canonical.storyboard_blob_id && canonical.storyboard_meta) {
    void (async () => {
      try {
        const blob = await fetchVaultBlobDecrypted(
          itemId,
          canonical.storyboard_blob_id,
          "image/jpeg"
        );
        if (isLoadStale(loadToken, canonical.id)) return;
        const url = URL.createObjectURL(blob);
        loadDirectStoryboard(canonical.id, url, canonical.storyboard_meta);
      } catch {
        // Storyboard optional; fastSeek video preview still works
      }
    })();
  }
}

function attachE2eeSource(video, canonical, loadToken, onError) {
  const itemId = state.activeShow?.id;
  const blobId = canonical.blob_id;
  if (!itemId || !blobId || !video) {
    onError();
    return;
  }
  video.pause();
  clearHoverPreview();
  void (async () => {
    try {
      const blobMeta = getVaultBlobMeta(itemId, blobId);
      await ensureSwKeyForBlob(itemId, blobMeta, canonical.mime_type);
      if (isLoadStale(loadToken, canonical.id)) return;
      video.src = `/e2ee-media/${encodeURIComponent(blobId)}`;
      video.load();
      loadE2eeEpisodeAssets(itemId, canonical, loadToken, { loadSubs: true });
    } catch (err) {
      if (isLoadStale(loadToken, canonical.id)) return;
      showToast(`Could not decrypt stream: ${err.message}`);
      onError();
    }
  })();
}

function attachOfflineSource(video, canonical, loadToken, onError) {
  if (video) video.pause();
  clearHoverPreview();
  void (async () => {
    let offlineSrc = null;
    try {
      offlineSrc = await resolveOfflinePlaybackSource(canonical.id);
    } catch (err) {
      if (isLoadStale(loadToken, canonical.id)) return;
      if (!state.offlineMode) {
        if (state.e2eeEnabled) attachE2eeSource(video, canonical, loadToken, onError);
        else attachNetworkSource(video, canonical);
      } else {
        showToast(`Could not play offline copy: ${err?.message || "Playback error"}`);
        onError();
      }
      return;
    }
    if (isLoadStale(loadToken, canonical.id)) {
      if (offlineSrc?.isObjectUrl) URL.revokeObjectURL(offlineSrc.url);
      return;
    }
    if (offlineSrc && video) {
      state.activeOfflineObjectUrl = offlineSrc.isObjectUrl ? offlineSrc.url : null;
      video.src = offlineSrc.url;
      video.load();
      if (state.e2eeEnabled) {
        const hasOfflineSubs =
          Array.isArray(offlineSrc.subtitles) && offlineSrc.subtitles.length > 0;
        if (hasOfflineSubs) {
          loadOfflineSubtitleTracks(offlineSrc.subtitles);
        }
        loadE2eeEpisodeAssets(state.activeShow?.id, canonical, loadToken, {
          loadSubs: !hasOfflineSubs,
        });
      } else if (state.offlineMode) {
        loadOfflineSubtitleTracks(offlineSrc.subtitles);
      } else {
        loadEpisodeTracks(canonical.id, ++state.tracksRequestToken);
        resetPreviewForEpisode(canonical, canonical.duration_sec || 0);
      }
    } else if (!state.offlineMode) {
      if (state.e2eeEnabled) attachE2eeSource(video, canonical, loadToken, onError);
      else attachNetworkSource(video, canonical);
    } else {
      showToast("Could not play offline copy: saved media is unavailable.");
      onError();
    }
  })();
}

export function attachEpisodeMediaSource(video, canonical, loadToken, { onError } = {}) {
  const handleError = typeof onError === "function" ? onError : () => {};
  if (isEpisodeOffline(canonical.id)) {
    attachOfflineSource(video, canonical, loadToken, handleError);
  } else if (state.e2eeEnabled) {
    attachE2eeSource(video, canonical, loadToken, handleError);
  } else {
    attachNetworkSource(video, canonical);
  }
}
