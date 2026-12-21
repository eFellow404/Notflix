// Resilient E2EE NFV1 range transport and direct file downloads (plaintext & E2EE).

import {
  MEDIA_CACHE_NAME,
  encodePath,
  showToast,
  triggerBrowserDownload,
} from "./utils.js";
import { state } from "./state.js";
import {
  b64UrlToBytes,
  blobIdBytesToUuid,
  decodeNfv1Header,
  decryptNfv1ToDownloadStream,
  getVaultItemKey,
  isVaultUnlocked,
} from "./crypto.js";
import { getVaultBlobMeta } from "./vault-api.js";
import {
  cacheKeyForMedia,
  getOrUnwrapKeyForOfflineRecord,
  idbGet,
  loadOfflineMediaBlob,
  savedRecords,
} from "./offline-store.js";

const RESILIENT_CHUNK_BYTES = 4 * 1024 * 1024;
const RETRY_BACKOFF_MS = [500, 1500, 3000];

function sleepWithSignal(ms, signal) {
  if (signal?.aborted) {
    return Promise.reject(new DOMException("Aborted", "AbortError"));
  }
  return new Promise((resolve, reject) => {
    const onAbort = () => {
      clearTimeout(timer);
      reject(new DOMException("Aborted", "AbortError"));
    };
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

async function fetchSingleWithRetry(url, signal) {
  let lastRes = null;
  let lastErr = null;
  for (let attempt = 0; attempt <= RETRY_BACKOFF_MS.length; attempt++) {
    if (signal?.aborted) throw new DOMException("Aborted", "AbortError");
    try {
      const res = await fetch(url, { credentials: "same-origin", signal });
      if (res.ok || res.status < 500 || res.status >= 600) {
        return res;
      }
      lastRes = res;
      if (attempt < RETRY_BACKOFF_MS.length) {
        res.body?.cancel().catch(() => {});
        await sleepWithSignal(RETRY_BACKOFF_MS[attempt], signal);
      }
    } catch (err) {
      if (err?.name === "AbortError" || signal?.aborted) throw err;
      lastErr = err;
      if (attempt < RETRY_BACKOFF_MS.length) {
        await sleepWithSignal(RETRY_BACKOFF_MS[attempt], signal);
      }
    }
  }
  if (lastRes) return lastRes;
  throw lastErr || new Error("Encrypted download failed");
}

export async function fetchResilientCipherResponse(blobId, totalCipherBytes, signal = null) {
  const url = `/api/vault/blobs/${encodePath(blobId)}/stream`;
  const expectedBytes = Number(totalCipherBytes || 0);

  if (!Number.isFinite(expectedBytes) || expectedBytes <= RESILIENT_CHUNK_BYTES) {
    return fetchSingleWithRetry(url, signal);
  }

  const streamAbort = new AbortController();
  const onExternalAbort = () => streamAbort.abort();
  if (signal) {
    if (signal.aborted) {
      streamAbort.abort();
    } else {
      signal.addEventListener("abort", onExternalAbort, { once: true });
    }
  }
  const cleanupSignal = () => {
    signal?.removeEventListener("abort", onExternalAbort);
  };

  let offset = 0;
  let fallbackReader = null;

  const pumpFallbackChunk = async (controller) => {
    while (true) {
      const { done, value } = await fallbackReader.read();
      if (done) {
        fallbackReader = null;
        cleanupSignal();
        controller.close();
        return;
      }
      if (value && value.byteLength > 0) {
        offset += value.byteLength;
        controller.enqueue(value);
        return;
      }
    }
  };

  const stream = new ReadableStream({
    async pull(controller) {
      try {
        if (streamAbort.signal.aborted) {
          cleanupSignal();
          controller.error(new DOMException("Aborted", "AbortError"));
          return;
        }

        if (fallbackReader) {
          await pumpFallbackChunk(controller);
          return;
        }

        if (offset >= expectedBytes) {
          cleanupSignal();
          controller.close();
          return;
        }

        const end = Math.min(offset + RESILIENT_CHUNK_BYTES - 1, expectedBytes - 1);
        let lastErr = null;
        for (let attempt = 0; attempt <= RETRY_BACKOFF_MS.length; attempt++) {
          if (streamAbort.signal.aborted) {
            throw new DOMException("Aborted", "AbortError");
          }
          try {
            const res = await fetch(url, {
              credentials: "same-origin",
              headers: { Range: `bytes=${offset}-${end}` },
              signal: streamAbort.signal,
            });

            if (res.status === 200 && offset === 0) {
              if (res.body && typeof res.body.getReader === "function") {
                fallbackReader = res.body.getReader();
                await pumpFallbackChunk(controller);
                return;
              }
              const fullBytes = new Uint8Array(await res.arrayBuffer());
              if (fullBytes.byteLength > 0) {
                offset += fullBytes.byteLength;
                controller.enqueue(fullBytes);
              }
              cleanupSignal();
              controller.close();
              return;
            }

            if (res.status === 206) {
              const chunkBytes = new Uint8Array(await res.arrayBuffer());
              if (chunkBytes.byteLength === 0) {
                throw new Error("Received empty range chunk");
              }
              offset += chunkBytes.byteLength;
              controller.enqueue(chunkBytes);
              if (offset >= expectedBytes) {
                cleanupSignal();
                controller.close();
              }
              return;
            }

            res.body?.cancel().catch(() => {});
            if (res.status >= 500 && res.status < 600) {
              lastErr = new Error(`Encrypted download failed (${res.status})`);
              if (attempt < RETRY_BACKOFF_MS.length) {
                await sleepWithSignal(RETRY_BACKOFF_MS[attempt], streamAbort.signal);
                continue;
              }
              throw lastErr;
            }
            const fatal = new Error(`Encrypted download failed (${res.status})`);
            fatal.nonRetryable = true;
            throw fatal;
          } catch (err) {
            if (fallbackReader) {
              fallbackReader.cancel(err).catch(() => {});
              fallbackReader = null;
            }
            if (err?.name === "AbortError" || streamAbort.signal.aborted || err?.nonRetryable) {
              throw err;
            }
            lastErr = err;
            if (attempt < RETRY_BACKOFF_MS.length) {
              await sleepWithSignal(RETRY_BACKOFF_MS[attempt], streamAbort.signal);
            }
          }
        }
        throw lastErr || new Error("Encrypted download failed");
      } catch (err) {
        cleanupSignal();
        if (fallbackReader) {
          fallbackReader.cancel(err).catch(() => {});
          fallbackReader = null;
        }
        controller.error(err);
      }
    },
    async cancel(reason) {
      cleanupSignal();
      streamAbort.abort();
      if (fallbackReader) {
        await fallbackReader.cancel(reason).catch(() => {});
        fallbackReader = null;
      }
    },
  });

  return new Response(stream, {
    status: 200,
    headers: {
      "Content-Type": "application/octet-stream",
      "Content-Length": String(expectedBytes),
    },
  });
}

/* ==================== DIRECT FILE DOWNLOAD ==================== */

async function openStoredOrRemoteCipherResponse(blobId, cipherSize) {
  if (typeof caches !== "undefined") {
    try {
      const cache = await caches.open(MEDIA_CACHE_NAME);
      const cached = await cache.match(cacheKeyForMedia(blobId));
      if (cached) return cached;
    } catch {
      // Fall through to IndexedDB / network
    }
  }
  const idbEntry = await idbGet("media", blobId).catch(() => null);
  if (idbEntry?.blob) {
    return new Response(idbEntry.blob, {
      status: 200,
      headers: {
        "Content-Type": "application/octet-stream",
        "Content-Length": String(idbEntry.blob.size),
      },
    });
  }
  return fetchResilientCipherResponse(blobId, cipherSize, null);
}

export async function downloadAndSaveE2eeFile(episode, saved) {
  if (!isVaultUnlocked()) {
    showToast("Unlock your vault before downloading this file.");
    return;
  }
  const itemId = saved?.vaultItemId || episode.show_id || state.activeShow?.id;
  const blobId = saved?.blobId || episode.blob_id;
  if (!itemId || !blobId) {
    showToast("Missing encrypted file metadata.");
    return;
  }

  const vaultBlobMeta = getVaultBlobMeta(itemId, blobId);
  const headerB64 = saved?.headerBytesB64 || vaultBlobMeta?.header_bytes;
  let header = null;
  if (headerB64) {
    try {
      header = decodeNfv1Header(b64UrlToBytes(headerB64));
    } catch {
      header = null;
    }
  }
  if (!header) {
    showToast("Missing NFV1 header metadata for decryption.");
    return;
  }

  const saltUuid = blobIdBytesToUuid(header.blobIdBytes);
  const mimeType = saved?.mimeType || episode.mime_type || "video/mp4";
  const vaultEpMeta = state.vaultItemsById
    .get(String(itemId))
    ?.metadata?.episodes?.find((e) => e.id === episode.id);
  const filename =
    episode.filename ||
    vaultEpMeta?.filename ||
    saved?.filename ||
    episode.title ||
    "video.mp4";

  // Keep showSaveFilePicker as the first await to preserve browser user-gesture activation.
  let fileHandle = null;
  if (typeof window.showSaveFilePicker === "function") {
    try {
      fileHandle = await window.showSaveFilePicker({ suggestedName: filename });
    } catch (pickerErr) {
      if (pickerErr?.name === "AbortError") {
        return;
      }
      fileHandle = null;
    }
  }

  showToast(`Decrypting & saving ${filename}…`);
  try {
    const keyEntry = saved
      ? await getOrUnwrapKeyForOfflineRecord(saved)
      : getVaultItemKey(itemId);
    if (!keyEntry) {
      showToast("Encryption key unavailable for this file.");
      return;
    }

    const stream = await decryptNfv1ToDownloadStream(
      () => openStoredOrRemoteCipherResponse(blobId, header.cipherSize),
      keyEntry,
      saltUuid,
      header,
      mimeType,
    );

    if (fileHandle) {
      const writable = await fileHandle.createWritable();
      await stream.pipeTo(writable);
      showToast(`Saved ${filename}`, "success");
      return;
    }

    const blob = await new Response(stream, {
      headers: { "Content-Type": mimeType },
    }).blob();
    const url = URL.createObjectURL(blob);
    triggerBrowserDownload(url, filename);
    setTimeout(() => URL.revokeObjectURL(url), 5000);
    showToast(`Downloaded ${filename}`, "success");
  } catch (err) {
    showToast(`Download failed: ${err.message}`);
  }
}

export async function triggerFileDownload(episode, { remux = false } = {}) {
  if (!episode?.id) return;
  const saved = savedRecords.get(episode.id);
  if (state.e2eeEnabled || saved?.isE2ee) {
    await downloadAndSaveE2eeFile(episode, saved);
    return;
  }
  if (state.offlineMode && saved) {
    const blob = await loadOfflineMediaBlob(saved);
    if (!blob) {
      showToast("Saved offline copy could not be read from device storage.");
      return;
    }
    const url = URL.createObjectURL(blob);
    triggerBrowserDownload(url, saved.filename || episode.filename || "video.mp4");
    setTimeout(() => URL.revokeObjectURL(url), 5000);
    return;
  }

  const suffix = remux ? "?remux=1" : "";
  const url = `/api/episodes/${encodePath(episode.id)}/download${suffix}`;
  triggerBrowserDownload(url, episode.filename || "");
  showToast(`Downloading ${episode.filename || episode.title || "video"}…`);
}
