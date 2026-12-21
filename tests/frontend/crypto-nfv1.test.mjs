// Unit tests for static/js/crypto-wasm.js and static/js/crypto-nfv1.js.

import test from "node:test";
import assert from "node:assert/strict";

import { concatBytes, ensureWebCrypto, readStreamAll } from "./helpers.mjs";

ensureWebCrypto();

const {
  b64UrlToBytes,
  blobIdBytesToUuid,
  bytesToB64Url,
  randomUuid,
  uuidToBytes,
  zeroizeBytes,
} = await import("../../static/js/crypto-wasm.js");

const {
  NFV1_HEADER_SIZE,
  NFV1_TAG_SIZE,
  NFV1_VERSION,
  chunkAad,
  chunkNonce,
  computeNfv1CipherSize,
  decodeNfv1Header,
  decryptBytesWithKey,
  decryptJsonWithKey,
  decryptNfv1Blob,
  decryptNfv1ToDownloadStream,
  encodeNfv1Header,
  encryptBlobNfv1,
  encryptBytesWithKey,
  encryptFileChunkIterator,
  encryptJsonWithKey,
  importAesGcmKey,
  importHkdfKey,
} = await import("../../static/js/crypto-nfv1.js");

function makeKeyEntry() {
  const raw = new Uint8Array(32);
  globalThis.crypto.getRandomValues(raw);
  return { raw };
}

function makePatternBytes(length) {
  const out = new Uint8Array(length);
  for (let i = 0; i < length; i++) {
    out[i] = (i * 31 + (i >> 8)) & 0xff;
  }
  return out;
}

// ---------------------------------------------------------------------------
// crypto-wasm.js primitives
// ---------------------------------------------------------------------------

test("crypto-wasm: bytesToB64Url and b64UrlToBytes round-trip without padding", () => {
  const samples = [
    new Uint8Array(0),
    new Uint8Array([0]),
    new Uint8Array([0xfb, 0xff, 0xfe, 0x3f, 0x3e, 0x00, 0x01]),
    makePatternBytes(257),
    makePatternBytes(70000), // spans multiple 0x8000 slices
  ];

  for (const sample of samples) {
    const encoded = bytesToB64Url(sample);
    assert.equal(/[+/=]/.test(encoded), false, "Must be unpadded base64url");
    const decoded = b64UrlToBytes(`  ${encoded}  `);
    assert.deepEqual(decoded, sample);
  }

  assert.throws(() => b64UrlToBytes(12345), TypeError);
});

test("crypto-wasm: uuidToBytes and blobIdBytesToUuid round-trip and validate input", () => {
  const uuid = "550e8400-e29b-41d4-a716-446655440000";
  const bytes = uuidToBytes(uuid.toUpperCase());
  assert.equal(bytes.length, 16);
  assert.equal(bytes[0], 0x55);
  assert.equal(bytes[15], 0x00);
  assert.equal(blobIdBytesToUuid(bytes), uuid);

  const generated = randomUuid();
  assert.match(generated, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
  assert.equal(blobIdBytesToUuid(uuidToBytes(generated)), generated);

  assert.throws(() => uuidToBytes("not-a-uuid"), /Invalid UUID/);
  assert.throws(() => blobIdBytesToUuid(new Uint8Array(15)), RangeError);
});

test("crypto-wasm: zeroizeBytes zeroes buffer in place and ignores nullish values", () => {
  const secret = new Uint8Array([1, 2, 3, 255, 128]);
  zeroizeBytes(secret);
  assert.deepEqual(secret, new Uint8Array([0, 0, 0, 0, 0]));
  assert.doesNotThrow(() => zeroizeBytes(null));
  assert.doesNotThrow(() => zeroizeBytes(undefined));
});

// ---------------------------------------------------------------------------
// crypto-nfv1.js header, nonce, AAD & size calculation
// ---------------------------------------------------------------------------

test("crypto-nfv1: computeNfv1CipherSize handles 0, exact, partial, and invalid sizes", () => {
  assert.equal(computeNfv1CipherSize(0, 4096), NFV1_HEADER_SIZE);
  assert.equal(computeNfv1CipherSize(1, 4096), NFV1_HEADER_SIZE + 1 + NFV1_TAG_SIZE);
  assert.equal(computeNfv1CipherSize(4096, 4096), NFV1_HEADER_SIZE + 4096 + NFV1_TAG_SIZE);
  assert.equal(computeNfv1CipherSize(4097, 4096), NFV1_HEADER_SIZE + 4097 + 2 * NFV1_TAG_SIZE);
  assert.equal(computeNfv1CipherSize(10240, 4096), NFV1_HEADER_SIZE + 10240 + 3 * NFV1_TAG_SIZE);

  assert.throws(() => computeNfv1CipherSize(-1, 4096), RangeError);
  assert.throws(() => computeNfv1CipherSize(100, 0), RangeError);
  assert.throws(() => computeNfv1CipherSize(100, 1.5), RangeError);
});

test("crypto-nfv1: encodeNfv1Header / decodeNfv1Header round-trip and validation", () => {
  const baseNonce = new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
  const blobIdBytes = uuidToBytes("123e4567-e89b-12d3-a456-426614174000");

  const encoded = encodeNfv1Header({
    chunkSize: 4096,
    plainSize: 10240,
    baseNonce,
    blobIdBytes,
  });
  assert.equal(encoded.byteLength, NFV1_HEADER_SIZE);

  const decoded = decodeNfv1Header(encoded);
  assert.equal(decoded.version, NFV1_VERSION);
  assert.equal(decoded.chunkSize, 4096);
  assert.equal(decoded.plainSize, 10240);
  assert.equal(decoded.chunkCount, 3);
  assert.equal(decoded.cipherSize, computeNfv1CipherSize(10240, 4096));
  assert.deepEqual(decoded.baseNonce, baseNonce);
  assert.deepEqual(decoded.blobIdBytes, blobIdBytes);

  // Reject short buffer
  assert.throws(() => decodeNfv1Header(encoded.subarray(0, 63)), /too short/i);

  // Reject bad magic
  const badMagic = encoded.slice();
  badMagic[0] = 0x00;
  assert.throws(() => decodeNfv1Header(badMagic), /magic/i);

  // Reject bad version
  const badVer = encoded.slice();
  badVer[4] = 99;
  assert.throws(() => decodeNfv1Header(badVer), /version/i);

  // Reject invalid chunk size in header
  const zeroChunk = encoded.slice();
  new DataView(zeroChunk.buffer).setUint32(8, 0, true);
  assert.throws(() => decodeNfv1Header(zeroChunk), /chunk size/i);
});

test("crypto-nfv1: chunkNonce uniqueness across indices and chunkAad isFinal flag", () => {
  const baseNonce = new Uint8Array([0xaa, 0xbb, 0xcc, 0xdd, 0, 0, 0, 0, 0, 0, 0, 0]);
  const seen = new Set();
  const indices = [0, 1, 2, 3, 255, 256, 65535, 65536, 1_000_000];
  for (const idx of indices) {
    const n = chunkNonce(baseNonce, idx);
    assert.equal(n.length, 12);
    assert.deepEqual(n.subarray(0, 4), baseNonce.subarray(0, 4));
    const key = bytesToB64Url(n);
    assert.equal(seen.has(key), false, `Duplicate nonce at index ${idx}`);
    seen.add(key);
  }
  assert.deepEqual(chunkNonce(baseNonce, 0), baseNonce);

  const blobIdBytes = uuidToBytes("123e4567-e89b-12d3-a456-426614174000");
  const aadMid = chunkAad(blobIdBytes, 7, false);
  const aadEnd = chunkAad(blobIdBytes, 7, true);
  assert.equal(aadMid.length, 29);
  assert.equal(aadEnd.length, 29);
  assert.deepEqual(aadMid.subarray(0, 4), new Uint8Array([0x4e, 0x46, 0x56, 0x31]));
  assert.deepEqual(aadMid.subarray(4, 20), blobIdBytes);
  assert.equal(new DataView(aadMid.buffer).getBigUint64(20, true), 7n);
  assert.equal(aadMid[28], 0);
  assert.equal(aadEnd[28], 1);
  assert.notDeepEqual(aadMid, aadEnd);
});

// ---------------------------------------------------------------------------
// AES-256-GCM byte & JSON helpers
// ---------------------------------------------------------------------------

test("crypto-nfv1: encryptBytesWithKey / decryptBytesWithKey round-trip and AAD rejection", async () => {
  const rawKey = new Uint8Array(32);
  globalThis.crypto.getRandomValues(rawKey);
  const cryptoKey = await importAesGcmKey(rawKey);
  const plain = makePatternBytes(513);

  const ct = await encryptBytesWithKey(cryptoKey, plain, "notflix-meta-v1");
  assert.equal(ct.byteLength, 12 + plain.byteLength + NFV1_TAG_SIZE);

  const decrypted = await decryptBytesWithKey(rawKey, ct, "notflix-meta-v1");
  assert.deepEqual(decrypted, plain);

  await assert.rejects(() => decryptBytesWithKey(rawKey, ct, "wrong-aad"));
  await assert.rejects(() => decryptBytesWithKey(rawKey, ct.subarray(0, 10), "notflix-meta-v1"));
});

test("crypto-nfv1: encryptJsonWithKey / decryptJsonWithKey round-trip and AAD rejection", async () => {
  const rawKey = new Uint8Array(32);
  globalThis.crypto.getRandomValues(rawKey);
  const payload = { version: 1, name: "Severance", episodes: [{ id: "e1", season: 1 }] };

  const ct = await encryptJsonWithKey(rawKey, payload, "notflix-state-v1");
  const decoded = await decryptJsonWithKey(rawKey, ct, "notflix-state-v1");
  assert.deepEqual(decoded, payload);

  await assert.rejects(() => decryptJsonWithKey(rawKey, ct, "notflix-meta-v1"));
});

// ---------------------------------------------------------------------------
// Multi-chunk NFV1 blob & streaming round-trip + tamper/EOF rejection
// ---------------------------------------------------------------------------

test("crypto-nfv1: encryptBlobNfv1 -> decryptNfv1Blob multi-chunk (2.5 chunks) round-trip & tamper rejection", async () => {
  const itemKey = makeKeyEntry();
  const hkdfKey = await importHkdfKey(itemKey.raw);
  const blobId = randomUuid();
  const chunkSize = 4096;
  const plainBytes = makePatternBytes(Math.floor(chunkSize * 2.5)); // 10240 bytes -> 3 chunks

  const progressTicks = [];
  const enc = await encryptBlobNfv1(new Blob([plainBytes]), itemKey, blobId, {
    chunkSize,
    onProgress: (p) => progressTicks.push(p),
  });

  assert.equal(enc.header.chunkCount, 3);
  assert.equal(enc.plainSize, plainBytes.byteLength);
  assert.equal(enc.cipherSize, computeNfv1CipherSize(plainBytes.byteLength, chunkSize));
  assert.equal(enc.encryptedBlob.size, enc.cipherSize);
  assert.equal(progressTicks.length, 3);
  assert.equal(progressTicks[2].loaded, plainBytes.byteLength);

  // Decrypt from Blob using HKDF CryptoKey
  const decBlob = await decryptNfv1Blob(enc.encryptedBlob, hkdfKey, blobId, "video/mp4");
  assert.equal(decBlob.type, "video/mp4");
  const decBytes = new Uint8Array(await decBlob.arrayBuffer());
  assert.deepEqual(decBytes, plainBytes);

  // Tamper with a byte in chunk 1 ciphertext -> must fail authentication
  const cipherBytes = new Uint8Array(await enc.encryptedBlob.arrayBuffer());
  const tampered = cipherBytes.slice();
  tampered[NFV1_HEADER_SIZE + chunkSize + NFV1_TAG_SIZE + 10] ^= 0xff;
  await assert.rejects(() => decryptNfv1Blob(tampered, itemKey, blobId));

  // Wrong blobId -> derived key mismatches -> must fail
  await assert.rejects(() => decryptNfv1Blob(cipherBytes, itemKey, randomUuid()));

  // Truncated blob -> must fail
  await assert.rejects(
    () => decryptNfv1Blob(cipherBytes.subarray(0, cipherBytes.byteLength - 5), itemKey, blobId),
    /Truncated NFV1 blob/,
  );
});

test("crypto-nfv1: encryptFileChunkIterator -> decryptNfv1ToDownloadStream round-trip & unexpected EOF rejection", async () => {
  const itemKey = makeKeyEntry();
  const blobId = randomUuid();
  const chunkSize = 4096;
  const plainBytes = makePatternBytes(chunkSize * 2 + 1234); // 2.3 chunks
  const fakeFile = new Blob([plainBytes]);

  const yieldedParts = [];
  let headerFromIter = null;
  for await (const part of encryptFileChunkIterator(fakeFile, itemKey, blobId, chunkSize)) {
    if (part.isHeader) {
      headerFromIter = part.header;
      assert.equal(part.offset, 0);
      assert.equal(part.chunkIndex, -1);
    }
    yieldedParts.push(part.bytes);
  }
  assert.ok(headerFromIter);
  assert.equal(yieldedParts.length, 1 + 3); // header + 3 chunks

  const fullCipher = concatBytes(...yieldedParts);
  assert.equal(fullCipher.byteLength, headerFromIter.cipherSize);

  // Feed ciphertext in awkward 777-byte transport chunks to stress stream buffering
  const makeChunkedResponse = (bytes, step = 777) => {
    let pos = 0;
    const body = new ReadableStream({
      pull(controller) {
        if (pos >= bytes.byteLength) {
          controller.close();
          return;
        }
        const next = Math.min(pos + step, bytes.byteLength);
        controller.enqueue(bytes.subarray(pos, next));
        pos = next;
      },
    });
    return new Response(body, { status: 200 });
  };

  const progressUpdates = [];
  const plainStream = await decryptNfv1ToDownloadStream(
    () => Promise.resolve(makeChunkedResponse(fullCipher, 777)),
    itemKey,
    blobId,
    null,
    "video/mp4",
    (p) => progressUpdates.push(p),
  );
  const restored = await readStreamAll(plainStream);
  assert.deepEqual(restored, plainBytes);
  assert.equal(progressUpdates.length, 3);
  assert.equal(progressUpdates[2].loadedPlain, plainBytes.byteLength);

  // Unexpected EOF mid-chunk must error the output stream
  const truncatedCipher = fullCipher.subarray(0, fullCipher.byteLength - 50);
  const brokenStream = await decryptNfv1ToDownloadStream(
    makeChunkedResponse(truncatedCipher, 512),
    itemKey,
    blobId,
  );
  await assert.rejects(() => readStreamAll(brokenStream), /Unexpected EOF/);

  // Unexpected EOF inside header must also error the output stream
  const brokenHeaderStream = await decryptNfv1ToDownloadStream(
    makeChunkedResponse(fullCipher.subarray(0, 32), 16),
    itemKey,
    blobId,
  );
  await assert.rejects(() => readStreamAll(brokenHeaderStream), /Unexpected EOF/);
});
