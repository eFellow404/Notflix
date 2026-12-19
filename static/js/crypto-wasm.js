// Low-level WebCrypto guards, encoding helpers, UUID conversion, and singleton WASM worker RPC.

export const textEncoder = new TextEncoder();
export const textDecoder = new TextDecoder();

export function checkSecureContext() {
  return Boolean(globalThis.isSecureContext && globalThis.crypto?.subtle);
}

export function isCryptoKey(val) {
  if (!val || typeof val !== "object") return false;
  if (typeof globalThis.CryptoKey === "function") {
    return val instanceof globalThis.CryptoKey;
  }
  return Boolean(val.type && val.algorithm && typeof val.algorithm.name === "string");
}

export function assertSubtle() {
  if (!globalThis.crypto?.subtle) {
    throw new Error("WebCrypto SubtleCrypto is unavailable (requires HTTPS or localhost).");
  }
  return globalThis.crypto.subtle;
}

export function zeroizeBytes(arr) {
  if (arr && typeof arr.fill === "function") {
    arr.fill(0);
  }
}

export function bytesToB64Url(bytes) {
  const view = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
  const chunk = 0x8000;
  let binary = "";
  for (let i = 0; i < view.length; i += chunk) {
    binary += String.fromCharCode.apply(null, view.subarray(i, i + chunk));
  }
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/g, "");
}

export function b64UrlToBytes(str) {
  if (typeof str !== "string") {
    throw new TypeError("Expected base64url string");
  }
  const normalized = str.trim().replace(/-/g, "+").replace(/_/g, "/");
  if (!normalized) return new Uint8Array(0);
  const padLen = (4 - (normalized.length % 4)) % 4;
  const padded = normalized + "=".repeat(padLen);
  const binary = atob(padded);
  const out = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) {
    out[i] = binary.charCodeAt(i);
  }
  return out;
}

export function randomUuid() {
  if (globalThis.crypto?.randomUUID) {
    return globalThis.crypto.randomUUID();
  }
  const bytes = new Uint8Array(16);
  globalThis.crypto.getRandomValues(bytes);
  bytes[6] = (bytes[6] & 0x0f) | 0x40;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

export function uuidToBytes(uuidStr) {
  const hex = String(uuidStr || "").replace(/-/g, "").toLowerCase();
  if (!/^[0-9a-f]{32}$/.test(hex)) {
    throw new Error(`Invalid UUID: ${uuidStr}`);
  }
  const out = new Uint8Array(16);
  for (let i = 0; i < 16; i++) {
    out[i] = parseInt(hex.slice(i * 2, i * 2 + 2), 16);
  }
  return out;
}

export function blobIdBytesToUuid(bytes) {
  const b = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
  if (b.length !== 16) {
    throw new RangeError(`Expected 16-byte UUID, got ${b.length}`);
  }
  const hex = Array.from(b, (v) => v.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

// ---------------------------------------------------------------------------
// Singleton WASM Web Worker RPC
// ---------------------------------------------------------------------------

let wasmWorker = null;
let wasmSeq = 0;
const wasmPending = new Map();

function rejectAllPendingWasm(err) {
  for (const entry of wasmPending.values()) {
    entry.reject(err);
  }
  wasmPending.clear();
  if (wasmWorker) {
    try {
      wasmWorker.terminate();
    } catch {
      // ignore
    }
    wasmWorker = null;
  }
}

function getWasmWorker() {
  if (wasmWorker) return wasmWorker;
  const worker = new Worker("/static/js/wasm-worker.js", { type: "module" });
  worker.onmessage = (event) => {
    const { id, ok, result, error } = event.data || {};
    const pending = wasmPending.get(id);
    if (!pending) return;
    wasmPending.delete(id);
    if (ok) {
      pending.resolve(result);
    } else {
      pending.reject(new Error(error || "WASM operation failed"));
    }
  };
  worker.onerror = (event) => {
    rejectAllPendingWasm(new Error(event?.message || "WASM worker crashed"));
  };
  worker.onmessageerror = () => {
    rejectAllPendingWasm(new Error("WASM worker message serialization error"));
  };
  wasmWorker = worker;
  return worker;
}

export function wasmCall(op, args = {}, transfer = []) {
  const worker = getWasmWorker();
  const id = ++wasmSeq;
  return new Promise((resolve, reject) => {
    wasmPending.set(id, { resolve, reject });
    try {
      worker.postMessage({ id, op, args }, transfer);
    } catch (err) {
      wasmPending.delete(id);
      reject(err);
    }
  });
}
