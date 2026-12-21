// Zero-knowledge post-quantum E2EE facade (WebCrypto + WASM worker).
// Vault keys are strictly RAM-only and never persisted to localStorage, IndexedDB, or cookies.

import {
  b64UrlToBytes,
  bytesToB64Url,
  isCryptoKey,
  wasmCall,
  zeroizeBytes,
} from "./crypto-wasm.js";
import {
  decryptBytesWithKey,
  deriveAesKeyViaHkdf,
  encryptBytesWithKey,
  importAesGcmKey,
  importHkdfKey,
  importMasterKey,
} from "./crypto-nfv1.js";

export * from "./crypto-wasm.js";
export * from "./crypto-nfv1.js";

export const DEFAULT_KDF_PARAMS = { m: 65536, t: 3, p: 1 };

const PRIV_BUNDLE_VERSION = 1;
const PRIV_BUNDLE_MLKEM_LEN = 3168;
const PRIV_BUNDLE_X25519_LEN = 32;
const PRIV_BUNDLE_STATE_KEY_LEN = 32;
const PRIV_BUNDLE_LEN = 1 + PRIV_BUNDLE_MLKEM_LEN + PRIV_BUNDLE_X25519_LEN + PRIV_BUNDLE_STATE_KEY_LEN; // 3233
const PRIV_BUNDLE_STATE_KEY_OFFSET = 1 + PRIV_BUNDLE_MLKEM_LEN + PRIV_BUNDLE_X25519_LEN; // 3201

const AAD_PRIVKEY = "notflix-privkey-v1";
const AAD_ITEMKEY = "notflix-itemkey-v1";
const INFO_WRAP = "notflix-wrap-v1";

function normalizeKdfParams(params) {
  const parsed = typeof params === "string" ? JSON.parse(params) : params || DEFAULT_KDF_PARAMS;
  const m = Number(parsed.m ?? DEFAULT_KDF_PARAMS.m);
  const t = Number(parsed.t ?? DEFAULT_KDF_PARAMS.t);
  const p = Number(parsed.p ?? DEFAULT_KDF_PARAMS.p);
  if (!Number.isInteger(m) || m <= 0 || !Number.isInteger(t) || t <= 0 || !Number.isInteger(p) || p <= 0) {
    throw new Error("Invalid KDF parameters");
  }
  return { m, t, p };
}

export async function derivePasswordKeys(password, saltB64, params = DEFAULT_KDF_PARAMS) {
  const { m, t, p } = normalizeKdfParams(params);
  const res = await wasmCall("deriveKeys", {
    password: String(password ?? ""),
    saltB64,
    mCost: m,
    tCost: t,
    pCost: p,
  });
  if (!res?.auth_secret || !res?.master_key) {
    throw new Error("Key derivation failed");
  }
  return {
    authSecret: res.auth_secret,
    masterKeyBytes: b64UrlToBytes(res.master_key),
  };
}

// ---------------------------------------------------------------------------
// RAM-only vault state
// ---------------------------------------------------------------------------

const vault = {
  unlocked: false,
  masterKey: null,
  pqPrivateKeyB64: null,
  userStateKey: null,
  itemKeys: new Map(), // itemId -> { raw: Uint8Array | null, hkdfKey: CryptoKey }
};

export function isVaultUnlocked() {
  return Boolean(vault.unlocked && vault.pqPrivateKeyB64 && vault.userStateKey);
}

export function getUserStateKey() {
  return vault.userStateKey;
}

export function getVaultItemKey(itemId) {
  return vault.itemKeys.get(String(itemId)) || null;
}

export function setVaultItemKey(itemId, keyOrEntry) {
  const id = String(itemId);
  if (!keyOrEntry) {
    const prev = vault.itemKeys.get(id);
    if (prev?.raw) zeroizeBytes(prev.raw);
    vault.itemKeys.delete(id);
    return;
  }
  const prev = vault.itemKeys.get(id);
  if (prev?.raw && prev.raw !== keyOrEntry.raw && prev.raw !== keyOrEntry.rawBytes) {
    zeroizeBytes(prev.raw);
  }
  if (keyOrEntry instanceof Uint8Array) {
    vault.itemKeys.set(id, { raw: keyOrEntry.slice(), hkdfKey: null });
    return;
  }
  if (isCryptoKey(keyOrEntry)) {
    vault.itemKeys.set(id, { raw: null, hkdfKey: keyOrEntry });
    return;
  }
  const raw = keyOrEntry.raw || keyOrEntry.rawBytes || null;
  const hkdfKey = keyOrEntry.hkdfKey || keyOrEntry.cryptoKey || null;
  vault.itemKeys.set(id, { raw, hkdfKey });
}

export function lockVault() {
  for (const entry of vault.itemKeys.values()) {
    if (entry?.raw) zeroizeBytes(entry.raw);
  }
  vault.itemKeys.clear();
  swRegisteredKeys.clear();
  vault.masterKey = null;
  vault.pqPrivateKeyB64 = null;
  vault.userStateKey = null;
  vault.unlocked = false;
  clearSWKeys().catch(() => {});
}

export async function generateItemKey() {
  const raw = new Uint8Array(32);
  globalThis.crypto.getRandomValues(raw);
  const hkdfKey = await importHkdfKey(raw);
  return { raw, hkdfKey, rawBytes: raw, cryptoKey: hkdfKey };
}

function validatePrivateBundle(bundle) {
  if (!(bundle instanceof Uint8Array) || bundle.length !== PRIV_BUNDLE_LEN) {
    throw new Error(`Invalid private key bundle length (${bundle?.length ?? 0})`);
  }
  if (bundle[0] !== PRIV_BUNDLE_VERSION) {
    throw new Error(`Unsupported private key bundle version: ${bundle[0]}`);
  }
}

export async function unlockVault({ password, cryptoBundle }) {
  if (!cryptoBundle?.kdf_salt || !cryptoBundle?.encrypted_private_key) {
    throw new Error("Missing vault crypto bundle.");
  }
  const { authSecret, masterKeyBytes } = await derivePasswordKeys(
    password,
    cryptoBundle.kdf_salt,
    cryptoBundle.kdf_params,
  );
  let privBundle = null;
  try {
    const masterKey = await importMasterKey(masterKeyBytes);
    try {
      privBundle = await decryptBytesWithKey(
        masterKey,
        b64UrlToBytes(cryptoBundle.encrypted_private_key),
        AAD_PRIVKEY,
      );
    } catch {
      throw new Error("Incorrect vault password.");
    }
    validatePrivateBundle(privBundle);
    const userStateKey = await importAesGcmKey(
      privBundle.subarray(PRIV_BUNDLE_STATE_KEY_OFFSET, PRIV_BUNDLE_LEN),
      false,
      ["encrypt", "decrypt"],
    );
    const pqPrivateKeyB64 = bytesToB64Url(privBundle);

    lockVault();
    vault.masterKey = masterKey;
    vault.pqPrivateKeyB64 = pqPrivateKeyB64;
    vault.userStateKey = userStateKey;
    vault.unlocked = true;

    return { authSecret, unlocked: true };
  } finally {
    zeroizeBytes(masterKeyBytes);
    if (privBundle) zeroizeBytes(privBundle);
  }
}

export async function createNewUserCryptoMaterial(password) {
  const kdfSalt = new Uint8Array(16);
  globalThis.crypto.getRandomValues(kdfSalt);
  const kdfSaltB64 = bytesToB64Url(kdfSalt);
  const kdfParamsObj = { ...DEFAULT_KDF_PARAMS };
  const kdfParamsJson = JSON.stringify(kdfParamsObj);

  const { authSecret, masterKeyBytes } = await derivePasswordKeys(
    password,
    kdfSaltB64,
    kdfParamsObj,
  );
  let privBundle = null;
  try {
    const identity = await wasmCall("generateIdentity", {});
    if (!identity?.pq_public_key || !identity?.pq_private_key) {
      throw new Error("Identity key generation failed.");
    }
    privBundle = b64UrlToBytes(identity.pq_private_key);
    validatePrivateBundle(privBundle);

    const masterKey = await importMasterKey(masterKeyBytes);
    const encryptedPrivBytes = await encryptBytesWithKey(masterKey, privBundle, AAD_PRIVKEY);
    const userStateKey = await importAesGcmKey(
      privBundle.subarray(PRIV_BUNDLE_STATE_KEY_OFFSET, PRIV_BUNDLE_LEN),
      false,
      ["encrypt", "decrypt"],
    );

    lockVault();
    vault.masterKey = masterKey;
    vault.pqPrivateKeyB64 = identity.pq_private_key;
    vault.userStateKey = userStateKey;
    vault.unlocked = true;

    return {
      auth_secret: authSecret,
      kdf_salt: kdfSaltB64,
      kdf_params: kdfParamsJson,
      pq_public_key: identity.pq_public_key,
      encrypted_private_key: bytesToB64Url(encryptedPrivBytes),
    };
  } finally {
    zeroizeBytes(masterKeyBytes);
    if (privBundle) zeroizeBytes(privBundle);
  }
}

export async function rewrapPrivateKeyForNewPassword(newPassword) {
  if (!vault.pqPrivateKeyB64) {
    throw new Error("Vault must be unlocked before changing password.");
  }
  const kdfSalt = new Uint8Array(16);
  globalThis.crypto.getRandomValues(kdfSalt);
  const kdfSaltB64 = bytesToB64Url(kdfSalt);
  const kdfParamsObj = { ...DEFAULT_KDF_PARAMS };
  const kdfParamsJson = JSON.stringify(kdfParamsObj);

  const { authSecret, masterKeyBytes } = await derivePasswordKeys(
    newPassword,
    kdfSaltB64,
    kdfParamsObj,
  );
  let privBundle = null;
  try {
    const newMasterKey = await importMasterKey(masterKeyBytes);
    privBundle = b64UrlToBytes(vault.pqPrivateKeyB64);
    validatePrivateBundle(privBundle);
    const encryptedPrivBytes = await encryptBytesWithKey(newMasterKey, privBundle, AAD_PRIVKEY);
    vault.masterKey = newMasterKey;
    return {
      new_auth_secret: authSecret,
      new_kdf_salt: kdfSaltB64,
      new_kdf_params: kdfParamsJson,
      new_encrypted_private_key: bytesToB64Url(encryptedPrivBytes),
    };
  } finally {
    zeroizeBytes(masterKeyBytes);
    if (privBundle) zeroizeBytes(privBundle);
  }
}

// ---------------------------------------------------------------------------
// Hybrid PQ item key wrapping & unwrapping
// ---------------------------------------------------------------------------

function resolveRawItemKeyBytes(itemIdOrRaw) {
  if (itemIdOrRaw instanceof Uint8Array) return itemIdOrRaw;
  if (itemIdOrRaw && typeof itemIdOrRaw === "object") {
    const raw = itemIdOrRaw.raw || itemIdOrRaw.rawBytes;
    if (raw instanceof Uint8Array) return raw;
  }
  if (typeof itemIdOrRaw === "string") {
    const entry = vault.itemKeys.get(itemIdOrRaw);
    if (entry?.raw instanceof Uint8Array) return entry.raw;
  }
  throw new Error("Raw item key bytes are unavailable for wrapping.");
}

export async function wrapItemKeyForUsers(itemIdOrRaw, users) {
  const rawItemKey = resolveRawItemKeyBytes(itemIdOrRaw);
  if (rawItemKey.length !== 32) {
    throw new RangeError("ItemKey must be 32 bytes");
  }
  const wrappedList = [];
  for (const user of users || []) {
    if (!user?.user_id || !user?.pq_public_key) {
      throw new Error("Recipient entry missing user_id or pq_public_key");
    }
    const { kem_ciphertext, shared_secret } = await wasmCall("encapsulate", {
      recipientPubB64: user.pq_public_key,
    });
    const sharedBytes = b64UrlToBytes(shared_secret);
    try {
      const wrapKey = await deriveAesKeyViaHkdf(sharedBytes, new Uint8Array(0), INFO_WRAP, [
        "encrypt",
      ]);
      const wrappedBytes = await encryptBytesWithKey(wrapKey, rawItemKey, AAD_ITEMKEY);
      wrappedList.push({
        user_id: user.user_id,
        kem_ciphertext,
        wrapped_item_key: bytesToB64Url(wrappedBytes),
      });
    } finally {
      zeroizeBytes(sharedBytes);
    }
  }
  return wrappedList;
}

export async function unwrapItemKey(kemCiphertextB64, wrappedItemKeyB64) {
  if (!vault.pqPrivateKeyB64) {
    throw new Error("Vault is locked.");
  }
  const sharedSecretB64 = await wasmCall("decapsulate", {
    privateBundleB64: vault.pqPrivateKeyB64,
    kemCiphertextB64,
  });
  const sharedBytes = b64UrlToBytes(sharedSecretB64);
  try {
    const wrapKey = await deriveAesKeyViaHkdf(sharedBytes, new Uint8Array(0), INFO_WRAP, [
      "decrypt",
    ]);
    const raw = await decryptBytesWithKey(
      wrapKey,
      b64UrlToBytes(wrappedItemKeyB64),
      AAD_ITEMKEY,
    );
    if (raw.length !== 32) {
      zeroizeBytes(raw);
      throw new Error("Unwrapped item key has invalid length");
    }
    const hkdfKey = await importHkdfKey(raw);
    return { raw, hkdfKey, rawBytes: raw, cryptoKey: hkdfKey };
  } finally {
    zeroizeBytes(sharedBytes);
  }
}

// ---------------------------------------------------------------------------
// Service Worker key registration
// ---------------------------------------------------------------------------

// Strictly RAM-only cache of blob keys registered with the Service Worker so
// keys can be re-supplied on demand after an idle SW restart.
const swRegisteredKeys = new Map(); // blobId -> { blobKey, header, mimeType }

if (typeof navigator !== "undefined" && navigator.serviceWorker) {
  navigator.serviceWorker.addEventListener("message", (event) => {
    const data = event.data;
    if (!data || data.type !== "REQUEST_E2EE_KEY" || !data.blobId) return;
    const port = event.ports?.[0];
    if (!port) return;
    const id = String(data.blobId);
    const rec = isVaultUnlocked() ? swRegisteredKeys.get(id) : null;
    if (!rec) {
      port.postMessage({ ok: false });
      return;
    }
    port.postMessage({
      ok: true,
      key: rec.blobKey,
      header: {
        ...rec.header,
        baseNonce: new Uint8Array(rec.header.baseNonce),
        blobIdBytes: new Uint8Array(rec.header.blobIdBytes),
      },
      mimeType: rec.mimeType,
    });
  });
}

async function getActiveServiceWorker() {
  if (typeof navigator === "undefined" || !("serviceWorker" in navigator)) return null;
  if (navigator.serviceWorker.controller) {
    return navigator.serviceWorker.controller;
  }
  try {
    const reg = await navigator.serviceWorker.ready;
    if (!navigator.serviceWorker.controller) {
      await new Promise((resolve) => {
        if (navigator.serviceWorker.controller) {
          resolve();
          return;
        }
        let settled = false;
        const finish = () => {
          if (settled) return;
          settled = true;
          clearTimeout(timer);
          navigator.serviceWorker.removeEventListener("controllerchange", finish);
          resolve();
        };
        const timer = setTimeout(finish, 2000);
        navigator.serviceWorker.addEventListener("controllerchange", finish, { once: true });
      });
    }
    return navigator.serviceWorker.controller || reg?.active || null;
  } catch {
    return null;
  }
}

export async function registerBlobKeyWithSW(
  blobId,
  blobKey,
  header,
  mimeType = "application/octet-stream",
) {
  const clonedHeader = {
    version: header.version,
    chunkSize: header.chunkSize,
    plainSize: header.plainSize,
    baseNonce: new Uint8Array(header.baseNonce),
    blobIdBytes: new Uint8Array(header.blobIdBytes),
    chunkCount: header.chunkCount,
    cipherSize: header.cipherSize,
  };

  swRegisteredKeys.set(String(blobId), {
    blobKey,
    header: {
      ...clonedHeader,
      baseNonce: new Uint8Array(clonedHeader.baseNonce),
      blobIdBytes: new Uint8Array(clonedHeader.blobIdBytes),
    },
    mimeType,
  });

  const sw = await getActiveServiceWorker();
  if (!sw) return false;

  return new Promise((resolve) => {
    const channel = new MessageChannel();
    const timer = setTimeout(() => resolve(false), 5000);
    channel.port1.onmessage = () => {
      clearTimeout(timer);
      resolve(true);
    };
    try {
      sw.postMessage(
        {
          type: "SET_E2EE_KEY",
          blobId: String(blobId),
          key: blobKey,
          header: clonedHeader,
          mimeType,
        },
        [channel.port2],
      );
    } catch {
      clearTimeout(timer);
      resolve(false);
    }
  });
}

export async function clearSWKeys() {
  swRegisteredKeys.clear();
  const sw = await getActiveServiceWorker();
  if (!sw) return false;
  try {
    sw.postMessage({ type: "CLEAR_E2EE_KEYS" });
    return true;
  } catch {
    return false;
  }
}
