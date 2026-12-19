// NFV1 chunked AEAD format, AES-256-GCM/HKDF primitives, and streaming decryption.

import {
  assertSubtle,
  blobIdBytesToUuid,
  isCryptoKey,
  textDecoder,
  textEncoder,
  uuidToBytes,
} from "./crypto-wasm.js";

export const NFV1_MAGIC = "NFV1";
const NFV1_MAGIC_BYTES = new Uint8Array([0x4e, 0x46, 0x56, 0x31]);
export const NFV1_VERSION = 1;
export const NFV1_HEADER_SIZE = 64;
export const NFV1_TAG_SIZE = 16;
export const DEFAULT_NFV1_CHUNK_SIZE = 1024 * 1024; // 1 MiB chunks for fast random seeking

const NONCE_LEN = 12;
const INFO_BLOB = "notflix-blob-v1";

// ---------------------------------------------------------------------------
// NFV1 header, nonce & AAD encoding
// ---------------------------------------------------------------------------

export function computeNfv1CipherSize(plainSize, chunkSize = DEFAULT_NFV1_CHUNK_SIZE) {
  const plain = Number(plainSize);
  const chunk = Number(chunkSize);
  if (!Number.isFinite(plain) || plain < 0) {
    throw new RangeError("plainSize must be a non-negative number");
  }
  if (!Number.isInteger(chunk) || chunk <= 0) {
    throw new RangeError("chunkSize must be a positive integer");
  }
  if (plain === 0) return NFV1_HEADER_SIZE;
  const chunkCount = Math.ceil(plain / chunk);
  return NFV1_HEADER_SIZE + plain + chunkCount * NFV1_TAG_SIZE;
}

export function encodeNfv1Header({
  chunkSize = DEFAULT_NFV1_CHUNK_SIZE,
  plainSize,
  baseNonce,
  blobIdBytes,
}) {
  if (!Number.isInteger(chunkSize) || chunkSize <= 0 || chunkSize > 0xffffffff) {
    throw new RangeError("Invalid NFV1 chunkSize");
  }
  if (!Number.isInteger(plainSize) || plainSize < 0) {
    throw new RangeError("Invalid NFV1 plainSize");
  }
  const nonceView = baseNonce instanceof Uint8Array ? baseNonce : new Uint8Array(baseNonce);
  const idView = blobIdBytes instanceof Uint8Array ? blobIdBytes : new Uint8Array(blobIdBytes);
  if (nonceView.length !== NONCE_LEN) {
    throw new RangeError("NFV1 baseNonce must be 12 bytes");
  }
  if (idView.length !== 16) {
    throw new RangeError("NFV1 blobIdBytes must be 16 bytes");
  }

  const header = new Uint8Array(NFV1_HEADER_SIZE);
  const view = new DataView(header.buffer);
  header.set(NFV1_MAGIC_BYTES, 0);
  header[4] = NFV1_VERSION;
  header[5] = 0;
  view.setUint32(8, chunkSize, true);
  view.setBigUint64(12, BigInt(plainSize), true);
  header.set(nonceView, 20);
  header.set(idView, 32);
  return header;
}

export function decodeNfv1Header(bytes) {
  const buf = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
  if (buf.length < NFV1_HEADER_SIZE) {
    throw new Error("NFV1 header too short");
  }
  for (let i = 0; i < 4; i++) {
    if (buf[i] !== NFV1_MAGIC_BYTES[i]) {
      throw new Error("Invalid NFV1 magic header");
    }
  }
  const version = buf[4];
  if (version !== NFV1_VERSION) {
    throw new Error(`Unsupported NFV1 version: ${version}`);
  }
  const view = new DataView(buf.buffer, buf.byteOffset, NFV1_HEADER_SIZE);
  const chunkSize = view.getUint32(8, true);
  const plainBig = view.getBigUint64(12, true);
  if (chunkSize <= 0) {
    throw new Error("Invalid NFV1 chunk size in header");
  }
  if (plainBig > BigInt(Number.MAX_SAFE_INTEGER)) {
    throw new Error("NFV1 plainSize exceeds safe JS integer range");
  }
  const plainSize = Number(plainBig);
  const baseNonce = buf.slice(20, 32);
  const blobIdBytes = buf.slice(32, 48);
  const chunkCount = plainSize === 0 ? 0 : Math.ceil(plainSize / chunkSize);
  const cipherSize = computeNfv1CipherSize(plainSize, chunkSize);
  return { version, chunkSize, plainSize, baseNonce, blobIdBytes, chunkCount, cipherSize };
}

export async function resolveNfv1SaltUuid(cipherBlob, header = null) {
  if (header?.blobIdBytes) {
    return blobIdBytesToUuid(header.blobIdBytes);
  }
  const headerBuf = new Uint8Array(await cipherBlob.slice(0, NFV1_HEADER_SIZE).arrayBuffer());
  const decoded = decodeNfv1Header(headerBuf);
  return blobIdBytesToUuid(decoded.blobIdBytes);
}

export function chunkNonce(baseNonce, chunkIndex) {
  const base = baseNonce instanceof Uint8Array ? baseNonce : new Uint8Array(baseNonce);
  if (base.length !== NONCE_LEN) {
    throw new RangeError("baseNonce must be 12 bytes");
  }
  const nonce = base.slice();
  const idxBuf = new ArrayBuffer(8);
  new DataView(idxBuf).setBigUint64(0, BigInt(chunkIndex), false);
  const idxBytes = new Uint8Array(idxBuf);
  for (let i = 0; i < 8; i++) {
    nonce[4 + i] ^= idxBytes[i];
  }
  return nonce;
}

export function chunkAad(blobIdBytes, chunkIndex, isFinal) {
  const id = blobIdBytes instanceof Uint8Array ? blobIdBytes : new Uint8Array(blobIdBytes);
  if (id.length !== 16) {
    throw new RangeError("blobIdBytes must be 16 bytes");
  }
  const aad = new Uint8Array(29);
  aad.set(NFV1_MAGIC_BYTES, 0);
  aad.set(id, 4);
  new DataView(aad.buffer).setBigUint64(20, BigInt(chunkIndex), true);
  aad[28] = isFinal ? 1 : 0;
  return aad;
}

// ---------------------------------------------------------------------------
// AES-256-GCM & HKDF primitives
// ---------------------------------------------------------------------------

export async function importAesGcmKey(
  rawBytes,
  extractable = false,
  usages = ["encrypt", "decrypt"],
) {
  const subtle = assertSubtle();
  const bytes = rawBytes instanceof Uint8Array ? rawBytes : new Uint8Array(rawBytes);
  if (bytes.length !== 32) {
    throw new RangeError("AES-256-GCM key must be 32 bytes");
  }
  return subtle.importKey("raw", bytes, { name: "AES-GCM", length: 256 }, extractable, usages);
}

export async function importMasterKey(rawBytes) {
  return importAesGcmKey(rawBytes, false, ["encrypt", "decrypt"]);
}

export async function importHkdfKey(rawBytes) {
  const subtle = assertSubtle();
  const bytes = rawBytes instanceof Uint8Array ? rawBytes : new Uint8Array(rawBytes);
  if (bytes.length !== 32) {
    throw new RangeError("HKDF base key must be 32 bytes");
  }
  return subtle.importKey("raw", bytes, { name: "HKDF" }, false, ["deriveKey", "deriveBits"]);
}

export async function deriveAesKeyViaHkdf(hkdfKeyOrRaw, saltBytes, infoStr, usages = ["encrypt", "decrypt"]) {
  const subtle = assertSubtle();
  const baseKey = isCryptoKey(hkdfKeyOrRaw) ? hkdfKeyOrRaw : await importHkdfKey(hkdfKeyOrRaw);
  return subtle.deriveKey(
    {
      name: "HKDF",
      hash: "SHA-512",
      salt: saltBytes instanceof Uint8Array ? saltBytes : new Uint8Array(saltBytes || 0),
      info: textEncoder.encode(infoStr),
    },
    baseKey,
    { name: "AES-GCM", length: 256 },
    false,
    usages,
  );
}

async function resolveAesGcmKey(keyOrBytes, usage) {
  if (isCryptoKey(keyOrBytes)) {
    if (keyOrBytes.algorithm?.name !== "AES-GCM") {
      throw new Error(`Expected AES-GCM CryptoKey, got ${keyOrBytes.algorithm?.name}`);
    }
    return keyOrBytes;
  }
  const raw = keyOrBytes instanceof Uint8Array ? keyOrBytes : new Uint8Array(keyOrBytes);
  return importAesGcmKey(raw, false, [usage]);
}

export async function encryptBytesWithKey(keyOrBytes, plainBytes, aadStr = "") {
  const subtle = assertSubtle();
  const key = await resolveAesGcmKey(keyOrBytes, "encrypt");
  const plain = plainBytes instanceof Uint8Array ? plainBytes : new Uint8Array(plainBytes);
  const nonce = new Uint8Array(NONCE_LEN);
  globalThis.crypto.getRandomValues(nonce);
  const params = { name: "AES-GCM", iv: nonce };
  if (aadStr) params.additionalData = textEncoder.encode(aadStr);
  const ctBuf = await subtle.encrypt(params, key, plain);
  const out = new Uint8Array(NONCE_LEN + ctBuf.byteLength);
  out.set(nonce, 0);
  out.set(new Uint8Array(ctBuf), NONCE_LEN);
  return out;
}

export async function decryptBytesWithKey(keyOrBytes, payloadBytes, aadStr = "") {
  const subtle = assertSubtle();
  const key = await resolveAesGcmKey(keyOrBytes, "decrypt");
  const payload = payloadBytes instanceof Uint8Array ? payloadBytes : new Uint8Array(payloadBytes);
  if (payload.length < NONCE_LEN + NFV1_TAG_SIZE) {
    throw new Error("Encrypted payload too short");
  }
  const nonce = payload.subarray(0, NONCE_LEN);
  const ct = payload.subarray(NONCE_LEN);
  const params = { name: "AES-GCM", iv: nonce };
  if (aadStr) params.additionalData = textEncoder.encode(aadStr);
  const ptBuf = await subtle.decrypt(params, key, ct);
  return new Uint8Array(ptBuf);
}

export async function encryptJsonWithKey(keyOrBytes, obj, aadStr = "") {
  const plainBytes = textEncoder.encode(JSON.stringify(obj));
  return encryptBytesWithKey(keyOrBytes, plainBytes, aadStr);
}

export async function decryptJsonWithKey(keyOrBytes, payloadBytes, aadStr = "") {
  const plainBytes = await decryptBytesWithKey(keyOrBytes, payloadBytes, aadStr);
  return JSON.parse(textDecoder.decode(plainBytes));
}

// ---------------------------------------------------------------------------
// Blob key derivation & NFV1 encryption/decryption
// ---------------------------------------------------------------------------

export async function deriveBlobKey(itemKeyCryptoOrRaw, blobIdStr) {
  const saltBytes = uuidToBytes(blobIdStr);
  if (isCryptoKey(itemKeyCryptoOrRaw)) {
    if (itemKeyCryptoOrRaw.algorithm?.name !== "HKDF") {
      throw new Error(
        `deriveBlobKey requires an HKDF CryptoKey or raw bytes, got ${itemKeyCryptoOrRaw.algorithm?.name}`,
      );
    }
    return deriveAesKeyViaHkdf(itemKeyCryptoOrRaw, saltBytes, INFO_BLOB, ["encrypt", "decrypt"]);
  }
  if (itemKeyCryptoOrRaw instanceof Uint8Array) {
    return deriveAesKeyViaHkdf(itemKeyCryptoOrRaw, saltBytes, INFO_BLOB, ["encrypt", "decrypt"]);
  }
  if (itemKeyCryptoOrRaw && typeof itemKeyCryptoOrRaw === "object") {
    const hkdfKey = itemKeyCryptoOrRaw.hkdfKey || itemKeyCryptoOrRaw.cryptoKey;
    if (isCryptoKey(hkdfKey) && hkdfKey.algorithm?.name === "HKDF") {
      return deriveAesKeyViaHkdf(hkdfKey, saltBytes, INFO_BLOB, ["encrypt", "decrypt"]);
    }
    const raw = itemKeyCryptoOrRaw.raw || itemKeyCryptoOrRaw.rawBytes;
    if (raw instanceof Uint8Array) {
      return deriveAesKeyViaHkdf(raw, saltBytes, INFO_BLOB, ["encrypt", "decrypt"]);
    }
  }
  throw new Error("Invalid item key provided to deriveBlobKey");
}

async function encryptNfv1ChunkBytes(blobKey, header, chunkIndex, plainBytes) {
  const subtle = assertSubtle();
  const isFinal = chunkIndex === header.chunkCount - 1;
  const ctBuf = await subtle.encrypt(
    {
      name: "AES-GCM",
      iv: chunkNonce(header.baseNonce, chunkIndex),
      additionalData: chunkAad(header.blobIdBytes, chunkIndex, isFinal),
    },
    blobKey,
    plainBytes,
  );
  return new Uint8Array(ctBuf);
}

export async function encryptBlobNfv1(
  fileOrBlob,
  itemKeyEntry,
  blobIdStr,
  { chunkSize = DEFAULT_NFV1_CHUNK_SIZE, onProgress } = {},
) {
  const blob = fileOrBlob instanceof Blob ? fileOrBlob : new Blob([fileOrBlob]);
  const plainSize = blob.size;
  const baseNonce = new Uint8Array(NONCE_LEN);
  globalThis.crypto.getRandomValues(baseNonce);
  const blobIdBytes = uuidToBytes(blobIdStr);
  const headerBytes = encodeNfv1Header({ chunkSize, plainSize, baseNonce, blobIdBytes });
  const header = decodeNfv1Header(headerBytes);
  const blobKey = await deriveBlobKey(itemKeyEntry, blobIdStr);

  const parts = [headerBytes];
  for (let i = 0; i < header.chunkCount; i++) {
    const start = i * chunkSize;
    const end = Math.min(start + chunkSize, plainSize);
    const plainChunk = new Uint8Array(await blob.slice(start, end).arrayBuffer());
    const cipherChunk = await encryptNfv1ChunkBytes(blobKey, header, i, plainChunk);
    parts.push(cipherChunk);
    if (onProgress) {
      onProgress({ loaded: end, total: plainSize, chunkIndex: i, chunkCount: header.chunkCount });
    }
  }

  return {
    headerBytes,
    header,
    encryptedBlob: new Blob(parts, { type: "application/octet-stream" }),
    cipherSize: header.cipherSize,
    plainSize,
  };
}

export async function* encryptFileChunkIterator(
  file,
  itemKeyEntry,
  blobIdStr,
  chunkSize = DEFAULT_NFV1_CHUNK_SIZE,
) {
  const plainSize = file.size;
  const baseNonce = new Uint8Array(NONCE_LEN);
  globalThis.crypto.getRandomValues(baseNonce);
  const blobIdBytes = uuidToBytes(blobIdStr);
  const headerBytes = encodeNfv1Header({ chunkSize, plainSize, baseNonce, blobIdBytes });
  const header = decodeNfv1Header(headerBytes);
  const blobKey = await deriveBlobKey(itemKeyEntry, blobIdStr);

  yield {
    offset: 0,
    bytes: headerBytes,
    plainBytesRead: 0,
    totalCipher: header.cipherSize,
    headerBytes,
    header,
    chunkIndex: -1,
    isHeader: true,
  };

  let offset = NFV1_HEADER_SIZE;
  for (let i = 0; i < header.chunkCount; i++) {
    const start = i * chunkSize;
    const end = Math.min(start + chunkSize, plainSize);
    const plainChunk = new Uint8Array(await file.slice(start, end).arrayBuffer());
    const cipherChunk = await encryptNfv1ChunkBytes(blobKey, header, i, plainChunk);
    yield {
      offset,
      bytes: cipherChunk,
      plainBytesRead: end,
      totalCipher: header.cipherSize,
      chunkIndex: i,
      isHeader: false,
    };
    offset += cipherChunk.byteLength;
  }
}

export async function decryptNfv1Chunk(blobKey, header, chunkIndex, chunkBytes) {
  const subtle = assertSubtle();
  const isFinal = chunkIndex === header.chunkCount - 1;
  const ptBuf = await subtle.decrypt(
    {
      name: "AES-GCM",
      iv: chunkNonce(header.baseNonce, chunkIndex),
      additionalData: chunkAad(header.blobIdBytes, chunkIndex, isFinal),
    },
    blobKey,
    chunkBytes instanceof Uint8Array ? chunkBytes : new Uint8Array(chunkBytes),
  );
  return new Uint8Array(ptBuf);
}

export async function decryptNfv1Blob(
  cipherArrayBufferOrBlob,
  itemKeyEntry,
  blobIdStr,
  mimeType = "application/octet-stream",
) {
  const isBlob = cipherArrayBufferOrBlob instanceof Blob;
  const totalLen = isBlob ? cipherArrayBufferOrBlob.size : cipherArrayBufferOrBlob.byteLength;
  if (totalLen < NFV1_HEADER_SIZE) {
    throw new Error("Encrypted NFV1 blob is too small");
  }

  const headerBuf = isBlob
    ? new Uint8Array(await cipherArrayBufferOrBlob.slice(0, NFV1_HEADER_SIZE).arrayBuffer())
    : cipherArrayBufferOrBlob instanceof Uint8Array
      ? cipherArrayBufferOrBlob.subarray(0, NFV1_HEADER_SIZE)
      : new Uint8Array(cipherArrayBufferOrBlob, 0, NFV1_HEADER_SIZE);

  const header = decodeNfv1Header(headerBuf);
  if (totalLen < header.cipherSize) {
    throw new Error(`Truncated NFV1 blob (got ${totalLen}, expected ${header.cipherSize})`);
  }

  const blobKey = await deriveBlobKey(itemKeyEntry, blobIdStr);
  const fullCipherBytes = isBlob
    ? null
    : cipherArrayBufferOrBlob instanceof Uint8Array
      ? cipherArrayBufferOrBlob
      : new Uint8Array(cipherArrayBufferOrBlob);

  const plainChunks = [];
  let offset = NFV1_HEADER_SIZE;
  for (let i = 0; i < header.chunkCount; i++) {
    const plainChunkLen =
      i === header.chunkCount - 1
        ? header.plainSize - i * header.chunkSize
        : header.chunkSize;
    const cipherChunkLen = plainChunkLen + NFV1_TAG_SIZE;
    const cipherSlice = isBlob
      ? new Uint8Array(
          await cipherArrayBufferOrBlob.slice(offset, offset + cipherChunkLen).arrayBuffer(),
        )
      : fullCipherBytes.subarray(offset, offset + cipherChunkLen);
    plainChunks.push(await decryptNfv1Chunk(blobKey, header, i, cipherSlice));
    offset += cipherChunkLen;
  }

  return new Blob(plainChunks, { type: mimeType });
}

function concatUint8(a, b) {
  if (a.length === 0) return b;
  if (b.length === 0) return a;
  const out = new Uint8Array(a.length + b.length);
  out.set(a, 0);
  out.set(b, a.length);
  return out;
}

function tryConsumeNfv1Header(streamState) {
  if (streamState.skippedHeader || streamState.pending.length < NFV1_HEADER_SIZE) {
    return false;
  }
  const headerSlice = streamState.pending.subarray(0, NFV1_HEADER_SIZE);
  streamState.header = streamState.header || decodeNfv1Header(headerSlice);
  streamState.pending = streamState.pending.slice(NFV1_HEADER_SIZE);
  streamState.loadedCipher += NFV1_HEADER_SIZE;
  streamState.skippedHeader = true;
  return true;
}

async function tryDecryptNextChunk(streamState, blobKey, onProgress) {
  const { header, chunkIndex } = streamState;
  const plainLen =
    chunkIndex === header.chunkCount - 1
      ? header.plainSize - chunkIndex * header.chunkSize
      : header.chunkSize;
  const cipherLen = plainLen + NFV1_TAG_SIZE;
  if (streamState.pending.length < cipherLen) {
    return null;
  }
  const cipherChunk = streamState.pending.subarray(0, cipherLen);
  streamState.pending = streamState.pending.slice(cipherLen);
  const plainChunk = await decryptNfv1Chunk(blobKey, header, chunkIndex, cipherChunk);
  streamState.chunkIndex += 1;
  streamState.loadedPlain += plainChunk.byteLength;
  streamState.loadedCipher += cipherLen;
  if (onProgress) {
    onProgress({
      loadedPlain: streamState.loadedPlain,
      totalPlain: header.plainSize,
      loadedCipher: streamState.loadedCipher,
      totalCipher: header.cipherSize,
    });
  }
  return plainChunk;
}

async function openCipherResponse(fetchUrlOrCache) {
  if (typeof fetchUrlOrCache === "string") {
    return fetch(fetchUrlOrCache, { credentials: "same-origin" });
  }
  if (typeof fetchUrlOrCache === "function") {
    return fetchUrlOrCache();
  }
  if (fetchUrlOrCache instanceof Response) {
    return fetchUrlOrCache;
  }
  throw new TypeError("Expected URL string, Response, or async factory returning a Response");
}

export async function decryptNfv1ToDownloadStream(
  fetchUrlOrCache,
  itemKeyEntry,
  blobIdStr,
  initialHeader = null,
  _mimeType = "application/octet-stream",
  onProgress = null,
) {
  const blobKey = await deriveBlobKey(itemKeyEntry, blobIdStr);
  const response = await openCipherResponse(fetchUrlOrCache);
  if (!response?.ok || !response.body) {
    throw new Error(`Failed to open encrypted stream (${response?.status ?? "no body"})`);
  }

  const reader = response.body.getReader();
  const streamState = {
    pending: new Uint8Array(0),
    header: initialHeader || null,
    skippedHeader: false,
    chunkIndex: 0,
    loadedPlain: 0,
    loadedCipher: 0,
  };

  return new ReadableStream({
    async pull(controller) {
      try {
        while (true) {
          if (!streamState.skippedHeader) {
            if (tryConsumeNfv1Header(streamState)) {
              if (streamState.header.chunkCount === 0) {
                controller.close();
                return;
              }
              continue;
            }
          } else if (streamState.chunkIndex >= streamState.header.chunkCount) {
            controller.close();
            return;
          } else {
            const plainChunk = await tryDecryptNextChunk(streamState, blobKey, onProgress);
            if (plainChunk) {
              controller.enqueue(plainChunk);
              if (streamState.chunkIndex >= streamState.header.chunkCount) {
                controller.close();
              }
              return;
            }
          }

          const { value, done } = await reader.read();
          if (done) {
            if (!streamState.skippedHeader || streamState.chunkIndex < streamState.header.chunkCount) {
              controller.error(new Error("Unexpected EOF while decrypting NFV1 stream"));
            } else {
              controller.close();
            }
            return;
          }
          if (value && value.byteLength > 0) {
            streamState.pending = concatUint8(streamState.pending, value);
          }
        }
      } catch (err) {
        controller.error(err);
        await reader.cancel().catch(() => {});
      }
    },
    async cancel(reason) {
      await reader.cancel(reason).catch(() => {});
    },
  });
}
