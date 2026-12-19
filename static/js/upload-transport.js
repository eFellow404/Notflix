// Chunked HTTP upload transport with retries, streaming NFV1 uploads, speed tracking, and cleanup.

import { api, encodePath, notifyUnauthorized, parseErrorResponse } from "./utils.js";
import {
  DEFAULT_NFV1_CHUNK_SIZE,
  bytesToB64Url,
  encryptBlobNfv1,
  encryptFileChunkIterator,
  randomUuid,
} from "./crypto.js";

export const DEFAULT_CHUNK_SIZE = 4 * 1024 * 1024;
export const MAX_VAULT_UPLOAD_CHUNK_BYTES = 8 * 1024 * 1024;
const RETRY_BACKOFF_MS = [500, 1500, 3000];

export const abortError = () => new DOMException("Aborted", "AbortError");

export function formatEta(seconds) {
  if (!Number.isFinite(seconds) || seconds < 1) return "almost done";
  const s = Math.ceil(seconds);
  if (s < 60) return `~${s}s left`;
  const m = Math.floor(s / 60);
  if (m < 60) return `~${m}m ${s % 60}s left`;
  return `~${Math.floor(m / 60)}h ${m % 60}m left`;
}

export function createSpeedTracker() {
  const samples = [{ t: performance.now(), b: 0 }];
  return (currentBytes) => {
    const now = performance.now();
    samples.push({ t: now, b: currentBytes });
    const cutoff = now - 5000;
    while (samples.length > 2 && samples[0].t < cutoff) samples.shift();
    const dtSec = (now - samples[0].t) / 1000;
    const db = currentBytes - samples[0].b;
    return dtSec > 0.15 && db > 0 ? db / dtSec : 0;
  };
}

export function ensureNotAborted(signal, isCancelled = null) {
  if (signal?.aborted || (isCancelled && isCancelled())) {
    throw abortError();
  }
}

function sleep(ms, signal) {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) {
      reject(abortError());
      return;
    }
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    const onAbort = () => {
      clearTimeout(timer);
      reject(abortError());
    };
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

export async function sendChunkWithRetry(uploadId, offset, blob, signal, basePath = "/api/uploads") {
  let lastErr = null;
  for (let attempt = 0; attempt <= RETRY_BACKOFF_MS.length; attempt++) {
    if (signal?.aborted) throw abortError();
    try {
      const res = await fetch(
        `${basePath}/${encodePath(uploadId)}/chunk?offset=${encodeURIComponent(String(offset))}`,
        {
          method: "PUT",
          credentials: "same-origin",
          headers: { "Content-Type": "application/octet-stream" },
          body: blob,
          signal,
        },
      );

      if (res.status === 401) {
        notifyUnauthorized(`${basePath}/${uploadId}/chunk`);
        const err = new Error("Session expired. Please sign in again.");
        err.status = 401;
        err.noRetry = true;
        throw err;
      }

      if (!res.ok) {
        const err = new Error(await parseErrorResponse(res, `Chunk upload failed (${res.status})`));
        err.status = res.status;
        if (res.status >= 400 && res.status < 500 && res.status !== 408 && res.status !== 429) {
          err.noRetry = true;
        }
        throw err;
      }

      return await res.json().catch(() => ({ received_bytes: offset + blob.size }));
    } catch (err) {
      if (err.name === "AbortError" || err.noRetry) throw err;
      lastErr = err;
      if (attempt < RETRY_BACKOFF_MS.length) {
        await sleep(RETRY_BACKOFF_MS[attempt], signal);
      }
    }
  }
  throw lastErr || new Error("Chunk upload failed after retries.");
}

export async function uploadBlobChunks({
  uploadId,
  blob,
  chunkSize = DEFAULT_CHUNK_SIZE,
  initialOffset = 0,
  basePath = "/api/uploads",
  signal,
  isCancelled = null,
  onBytes = () => {},
}) {
  let offset = Number(initialOffset || 0);
  while (offset < blob.size) {
    ensureNotAborted(signal, isCancelled);
    const end = Math.min(offset + chunkSize, blob.size);
    const chunkRes = await sendChunkWithRetry(
      uploadId,
      offset,
      blob.slice(offset, end),
      signal,
      basePath,
    );
    const nextOffset = Number(chunkRes?.received_bytes);
    offset = Number.isFinite(nextOffset) && nextOffset > offset ? nextOffset : end;
    onBytes(Math.min(offset, blob.size));
  }
  return offset;
}

export async function cleanupVaultUploads(uploadIds) {
  for (const id of uploadIds || []) {
    try {
      await api(`/api/vault/uploads/${encodePath(id)}`, {
        method: "DELETE",
        skipAuthRedirect: true,
      });
    } catch {
      // Best-effort cleanup on server
    }
  }
}

async function initVaultBlobUpload({
  blobKind,
  itemId,
  totalCipher,
  plainSize,
  headerBytes,
  signal,
}) {
  const initRes = await api("/api/vault/uploads/init", {
    method: "POST",
    body: JSON.stringify({
      blob_kind: blobKind,
      item_id: itemId || undefined,
      total_cipher_bytes: totalCipher,
      plain_size: plainSize,
      chunk_size: DEFAULT_NFV1_CHUNK_SIZE,
      header_bytes: bytesToB64Url(headerBytes),
    }),
    signal,
  });
  const srvChunk = Number(initRes.upload_chunk_size);
  const uploadChunkSize =
    Number.isFinite(srvChunk) && srvChunk > 0
      ? Math.min(srvChunk, MAX_VAULT_UPLOAD_CHUNK_BYTES)
      : DEFAULT_CHUNK_SIZE;
  return {
    uploadId: initRes.upload_id,
    serverBlobId: initRes.blob_id,
    initialOffset: Number(initRes.offset || 0),
    uploadChunkSize,
  };
}

async function uploadEncryptedBlobStreaming({
  fileOrBlob,
  itemKey,
  encBlobId,
  blobKind,
  itemId,
  plainSize,
  signal,
  isCancelled,
  uploadedIds,
  onUploadId,
  onBytes,
}) {
  let uploadId = null;
  let serverBlobId = null;
  let uploadChunkSize = DEFAULT_CHUNK_SIZE;
  let pendingParts = [];
  let pendingBytes = 0;
  let batchOffset = 0;
  let totalCipher = 0;

  const flushBatch = async () => {
    if (!pendingBytes) return;
    ensureNotAborted(signal, isCancelled);
    const batchBlob = new Blob(pendingParts, { type: "application/octet-stream" });
    pendingParts = [];
    pendingBytes = 0;
    const chunkRes = await sendChunkWithRetry(
      uploadId,
      batchOffset,
      batchBlob,
      signal,
      "/api/vault/uploads",
    );
    const nextOffset = Number(chunkRes?.received_bytes);
    batchOffset =
      Number.isFinite(nextOffset) && nextOffset > batchOffset
        ? nextOffset
        : batchOffset + batchBlob.size;
    onBytes(Math.min(batchOffset, totalCipher));
  };

  for await (const piece of encryptFileChunkIterator(
    fileOrBlob,
    itemKey,
    encBlobId,
    DEFAULT_NFV1_CHUNK_SIZE,
  )) {
    ensureNotAborted(signal, isCancelled);
    if (piece.isHeader) {
      totalCipher = piece.totalCipher;
      const session = await initVaultBlobUpload({
        blobKind,
        itemId,
        totalCipher,
        plainSize,
        headerBytes: piece.headerBytes,
        signal,
      });
      uploadId = session.uploadId;
      serverBlobId = session.serverBlobId;
      uploadChunkSize = session.uploadChunkSize;
      onUploadId?.(uploadId);
      uploadedIds?.push(uploadId);
    }

    if (pendingBytes > 0 && pendingBytes + piece.bytes.byteLength > uploadChunkSize) {
      await flushBatch();
    }
    pendingParts.push(piece.bytes);
    pendingBytes += piece.bytes.byteLength;
  }

  await flushBatch();

  const completeRes = await api(`/api/vault/uploads/${encodePath(uploadId)}/complete`, {
    method: "POST",
    body: "{}",
    signal,
  });
  onUploadId?.(null);
  return {
    uploadId,
    blobId: completeRes.blob_id || serverBlobId,
    cipherSize: totalCipher,
  };
}

export async function uploadEncryptedBlob({
  fileOrBlob,
  itemKey,
  blobKind,
  itemId = null,
  signal,
  isCancelled = null,
  useStreaming = false,
  uploadedIds = [],
  onUploadId = null,
  onBytes = () => {},
}) {
  ensureNotAborted(signal, isCancelled);
  const encBlobId = randomUuid();
  const plainSize = fileOrBlob.size;

  if (useStreaming) {
    return uploadEncryptedBlobStreaming({
      fileOrBlob,
      itemKey,
      encBlobId,
      blobKind,
      itemId,
      plainSize,
      signal,
      isCancelled,
      uploadedIds,
      onUploadId,
      onBytes,
    });
  }

  const { headerBytes, encryptedBlob, cipherSize } = await encryptBlobNfv1(
    fileOrBlob,
    itemKey,
    encBlobId,
  );
  ensureNotAborted(signal, isCancelled);

  const session = await initVaultBlobUpload({
    blobKind,
    itemId,
    totalCipher: cipherSize,
    plainSize,
    headerBytes,
    signal,
  });
  onUploadId?.(session.uploadId);
  uploadedIds.push(session.uploadId);

  await uploadBlobChunks({
    uploadId: session.uploadId,
    blob: encryptedBlob,
    chunkSize: session.uploadChunkSize,
    initialOffset: session.initialOffset,
    basePath: "/api/vault/uploads",
    signal,
    isCancelled,
    onBytes,
  });

  const completeRes = await api(`/api/vault/uploads/${encodePath(session.uploadId)}/complete`, {
    method: "POST",
    body: "{}",
    signal,
  });
  onUploadId?.(null);

  return {
    uploadId: session.uploadId,
    blobId: completeRes.blob_id || session.serverBlobId,
    cipherSize,
  };
}
