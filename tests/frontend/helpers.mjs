// Shared zero-dependency test helpers for Notflix frontend Node test suite (Node 18+ & 20+).

import { webcrypto } from "node:crypto";
import { register } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";

let esmLoaderRegistered = false;
export function registerStaticEsmLoader() {
  if (esmLoaderRegistered) return;
  esmLoaderRegistered = true;
  if (typeof register === "function") {
    register("./esm-loader.mjs", import.meta.url);
  }
}

registerStaticEsmLoader();

const __dirname = path.dirname(fileURLToPath(import.meta.url));
export const ROOT_DIR = path.resolve(__dirname, "..", "..");
export const STATIC_DIR = path.join(ROOT_DIR, "static");
export const JS_DIR = path.join(STATIC_DIR, "js");
export const CSS_DIR = path.join(STATIC_DIR, "css");
export const WASM_DIR = path.join(STATIC_DIR, "wasm");

export function ensureWebCrypto() {
  if (!globalThis.crypto) {
    Object.defineProperty(globalThis, "crypto", {
      value: webcrypto,
      configurable: true,
      writable: true,
    });
  }
  if (!globalThis.CryptoKey && webcrypto.CryptoKey) {
    globalThis.CryptoKey = webcrypto.CryptoKey;
  }
  return globalThis.crypto;
}

export function concatBytes(...arrays) {
  let total = 0;
  for (const a of arrays) {
    if (a) total += a.byteLength;
  }
  const out = new Uint8Array(total);
  let offset = 0;
  for (const a of arrays) {
    if (!a || a.byteLength === 0) continue;
    const view = a instanceof Uint8Array ? a : new Uint8Array(a);
    out.set(view, offset);
    offset += view.byteLength;
  }
  return out;
}

export async function readStreamAll(stream) {
  const reader = stream.getReader();
  const chunks = [];
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      if (value && value.byteLength > 0) {
        chunks.push(value instanceof Uint8Array ? value : new Uint8Array(value));
      }
    }
  } finally {
    reader.releaseLock();
  }
  return concatBytes(...chunks);
}

export function createMockLocalStorage() {
  const store = new Map();
  return {
    get length() {
      return store.size;
    },
    key(i) {
      return Array.from(store.keys())[i] ?? null;
    },
    getItem(k) {
      return store.has(String(k)) ? store.get(String(k)) : null;
    },
    setItem(k, v) {
      store.set(String(k), String(v));
    },
    removeItem(k) {
      store.delete(String(k));
    },
    clear() {
      store.clear();
    },
  };
}

/**
 * Lightweight mock MessageChannel that dispatches via microtasks and never keeps
 * Node's event loop alive (unlike worker_threads.MessageChannel without explicit close).
 */
export class MockMessageChannel {
  constructor() {
    const port1 = {
      onmessage: null,
      postMessage: (data) => {
        queueMicrotask(() => {
          if (typeof port2.onmessage === "function") {
            port2.onmessage({ data });
          }
        });
      },
      close() {},
    };
    const port2 = {
      onmessage: null,
      postMessage: (data) => {
        queueMicrotask(() => {
          if (typeof port1.onmessage === "function") {
            port1.onmessage({ data });
          }
        });
      },
      close() {},
    };
    this.port1 = port1;
    this.port2 = port2;
  }
}

export function createMockCaches() {
  const buckets = new Map();
  const stats = {
    openCalls: 0,
    matchCalls: 0,
    putCalls: 0,
    deleteCalls: [],
  };

  function getBucket(name) {
    if (!buckets.has(name)) buckets.set(name, new Map());
    return buckets.get(name);
  }

  return {
    stats,
    buckets,
    async open(name) {
      stats.openCalls += 1;
      const map = getBucket(name);
      return {
        async match(reqOrUrl) {
          stats.matchCalls += 1;
          const key = typeof reqOrUrl === "string" ? reqOrUrl : reqOrUrl?.url || String(reqOrUrl);
          const entry = map.get(key);
          if (!entry) return undefined;
          return entry.clone ? entry.clone() : entry;
        },
        async put(reqOrUrl, response) {
          stats.putCalls += 1;
          const key = typeof reqOrUrl === "string" ? reqOrUrl : reqOrUrl?.url || String(reqOrUrl);
          // Materialize body so repeated clones work reliably across tests.
          const buf = await response.arrayBuffer();
          const cloned = new Response(buf, {
            status: response.status,
            headers: response.headers,
          });
          map.set(key, cloned);
        },
        async delete(reqOrUrl) {
          const key = typeof reqOrUrl === "string" ? reqOrUrl : reqOrUrl?.url || String(reqOrUrl);
          stats.deleteCalls.push({ cache: name, key });
          return map.delete(key);
        },
      };
    },
    async keys() {
      return Array.from(buckets.keys());
    },
    async delete(name) {
      return buckets.delete(name);
    },
  };
}

/**
 * Lightweight mock IndexedDB supporting the subset used by sw.js and offline-store.js.
 */
export function createMockIndexedDB(initialData = {}) {
  const dbs = new Map();
  const stats = {
    openCalls: 0,
    getCalls: [],
    putCalls: [],
    deleteCalls: [],
  };

  function ensureDb(name) {
    if (!dbs.has(name)) {
      const stores = new Map();
      const seed = initialData[name];
      if (seed && typeof seed === "object") {
        for (const [storeName, entries] of Object.entries(seed)) {
          const map = new Map();
          if (entries instanceof Map) {
            for (const [k, v] of entries.entries()) map.set(k, v);
          } else if (Array.isArray(entries)) {
            for (const [k, v] of entries) map.set(k, v);
          } else if (entries && typeof entries === "object") {
            for (const [k, v] of Object.entries(entries)) map.set(k, v);
          }
          stores.set(storeName, { keyPath: "id", map });
        }
      }
      dbs.set(name, { stores, version: seed ? 1 : 0 });
    }
    return dbs.get(name);
  }

  return {
    stats,
    dbs,
    open(name, version) {
      stats.openCalls += 1;
      const req = {
        result: null,
        error: null,
        transaction: null,
        onupgradeneeded: null,
        onsuccess: null,
        onerror: null,
      };

      queueMicrotask(() => {
        const dbEntry = ensureDb(name);
        let aborted = false;

        const dbHandle = {
          objectStoreNames: {
            contains(storeName) {
              return dbEntry.stores.has(storeName);
            },
          },
          createObjectStore(storeName, opts = {}) {
            const store = { keyPath: opts.keyPath || "id", map: new Map() };
            dbEntry.stores.set(storeName, store);
            return {
              createIndex() {},
            };
          },
          transaction(storeName, _mode) {
            const tx = {
              error: null,
              oncomplete: null,
              onerror: null,
              onabort: null,
              abort() {
                aborted = true;
                queueMicrotask(() => tx.onabort?.());
              },
              objectStore(sName) {
                const st = dbEntry.stores.get(sName);
                if (!st) throw new Error(`Missing object store: ${sName}`);
                const runReq = (compute) => {
                  const r = { result: undefined, onsuccess: null, onerror: null };
                  queueMicrotask(() => {
                    try {
                      r.result = compute();
                      r.onsuccess?.();
                      queueMicrotask(() => tx.oncomplete?.());
                    } catch (err) {
                      tx.error = err;
                      r.onerror?.();
                      tx.onerror?.();
                    }
                  });
                  return r;
                };
                return {
                  get(key) {
                    stats.getCalls.push({ store: sName, key });
                    return runReq(() => st.map.get(key));
                  },
                  getAll() {
                    return runReq(() => Array.from(st.map.values()));
                  },
                  put(val) {
                    const key = val?.[st.keyPath];
                    stats.putCalls.push({ store: sName, key });
                    return runReq(() => {
                      st.map.set(key, val);
                      return key;
                    });
                  },
                  delete(key) {
                    stats.deleteCalls.push({ store: sName, key });
                    return runReq(() => {
                      st.map.delete(key);
                      return undefined;
                    });
                  },
                };
              },
            };
            return tx;
          },
          close() {},
        };

        req.result = dbHandle;

        const needsUpgrade = version !== undefined ? version > dbEntry.version : dbEntry.version === 0;
        if (needsUpgrade) {
          req.transaction = {
            abort() {
              aborted = true;
            },
          };
          req.onupgradeneeded?.();
          if (aborted) {
            req.error = new Error("Aborted upgrade");
            req.onerror?.();
            return;
          }
          dbEntry.version = version ?? 1;
        }
        req.onsuccess?.();
      });

      return req;
    },
  };
}
