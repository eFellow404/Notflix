export const ICONS = {
  play: `<svg class="ctrl-svg" viewBox="0 0 24 24" aria-hidden="true"><path fill="currentColor" d="M8 5v14l11-7z"/></svg>`,
  pause: `<svg class="ctrl-svg" viewBox="0 0 24 24" aria-hidden="true"><path fill="currentColor" d="M6 5h4v14H6zm8 0h4v14h-4z"/></svg>`,
  volHigh: `<svg class="ctrl-svg" viewBox="0 0 24 24" aria-hidden="true"><path fill="currentColor" d="M3 9v6h4l5 5V4L7 9H3zm13.5 3A4.5 4.5 0 0 0 14 7.97v8.05c1.48-.73 2.5-2.25 2.5-4.02zM14 3.23v2.06c2.89.86 5 3.54 5 6.71s-2.11 5.85-5 6.71v2.06c4.01-.91 7-4.49 7-8.77s-2.99-7.86-7-8.77z"/></svg>`,
  volLow: `<svg class="ctrl-svg" viewBox="0 0 24 24" aria-hidden="true"><path fill="currentColor" d="M7 9v6h4l5 5V4l-5 5H7zm11.5 3A4.5 4.5 0 0 0 16 7.97v8.05c1.48-.73 2.5-2.25 2.5-4.02z"/></svg>`,
  volMute: `<svg class="ctrl-svg" viewBox="0 0 24 24" aria-hidden="true"><path fill="currentColor" d="M16.5 12A4.5 4.5 0 0 0 14 7.97v2.21l2.45 2.45c.03-.2.05-.41.05-.63zm2.5 0c0 .94-.2 1.82-.54 2.64l1.51 1.51A8.8 8.8 0 0 0 21 12c0-4.28-2.99-7.86-7-8.77v2.06c2.89.86 5 3.54 5 6.71zM4.27 3L3 4.27 7.73 9H3v6h4l5 5v-6.73l4.25 4.25c-.67.52-1.42.93-2.25 1.18v2.06a8.99 8.99 0 0 0 3.69-1.81L19.73 21 21 19.73l-9-9L4.27 3zM12 4L9.91 6.09 12 8.18V4z"/></svg>`,
  fsEnter: `<svg class="ctrl-svg" viewBox="0 0 24 24" aria-hidden="true"><path fill="currentColor" d="M7 14H5v5h5v-2H7v-3zm-2-4h2V7h3V5H5v5zm12 7h-3v2h5v-5h-2v3zM14 5v2h3v3h2V5h-5z"/></svg>`,
  fsExit: `<svg class="ctrl-svg" viewBox="0 0 24 24" aria-hidden="true"><path fill="currentColor" d="M5 16h3v3h2v-5H5v2zm3-8H5v2h5V5H8v3zm6 11h2v-3h3v-2h-5v5zm2-11V5h-2v5h5V8h-3z"/></svg>`,
};

export const PLAYBACK_SPEEDS = [0.75, 1, 1.25, 1.5, 1.75, 2];

export const MEDIA_CACHE_NAME = "notflix-offline-media-v1";

const POSTER_GRADIENTS = [
  "linear-gradient(155deg, #2d1419 0%, #160c10 100%)",
  "linear-gradient(155deg, #162238 0%, #0d1320 100%)",
  "linear-gradient(155deg, #122a24 0%, #0b1715 100%)",
  "linear-gradient(155deg, #2d2114 0%, #16110c 100%)",
  "linear-gradient(155deg, #221836 0%, #110d1c 100%)",
  "linear-gradient(155deg, #2d1626 0%, #160c14 100%)",
  "linear-gradient(155deg, #132833 0%, #0b151b 100%)",
];

export const byId = (id) => document.getElementById(id);

export function onById(id, event, fn, opts) {
  const node = byId(id);
  if (node) node.addEventListener(event, fn, opts);
  return node;
}

export function encodePath(id) {
  return encodeURIComponent(String(id));
}

export function pluralize(n, singular, plural = `${singular}s`) {
  return `${n} ${n === 1 ? singular : plural}`;
}

export function storageGet(key) {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

export function storageSet(key, val) {
  try {
    localStorage.setItem(key, String(val));
    return true;
  } catch {
    return false;
  }
}

export function setError(target, message = "") {
  const box = typeof target === "string" ? byId(target) : target;
  if (!box) return;
  box.textContent = message || "";
  box.classList.toggle("hidden", !message);
}

export function setTogglePair(idA, idB, isA, attr = "aria-pressed") {
  for (const [id, active] of [
    [idA, Boolean(isA)],
    [idB, !isA],
  ]) {
    const node = byId(id);
    if (!node) continue;
    node.classList.toggle("active", active);
    if (attr) node.setAttribute(attr, String(active));
  }
}

export function clearInputs(ids) {
  for (const id of ids) {
    const node = byId(id);
    if (node) node.value = "";
  }
}

export function setHidden(ids, hidden) {
  for (const id of ids) {
    byId(id)?.classList.toggle("hidden", Boolean(hidden));
  }
}

export async function withButtonBusy(btn, busyLabel, fn) {
  if (!btn || btn.disabled) return;
  const prevText = btn.textContent;
  btn.disabled = true;
  if (busyLabel !== null && busyLabel !== undefined) {
    btn.textContent = busyLabel;
  }
  try {
    return await fn();
  } finally {
    btn.disabled = false;
    if (busyLabel !== null && busyLabel !== undefined && btn.textContent === busyLabel) {
      btn.textContent = prevText;
    }
  }
}

export function runBusyWithError(btn, busyLabel, errTarget, fn) {
  return withButtonBusy(btn, busyLabel, async () => {
    setError(errTarget, "");
    try {
      return await fn();
    } catch (err) {
      setError(errTarget, err?.message || "Request failed.");
    }
  });
}

export async function parseErrorResponse(res, fallback) {
  const data = await res.json().catch(() => ({}));
  return data?.error || fallback || `Request failed (${res.status})`;
}

const BOOL_PROPS = new Set(["disabled", "hidden", "selected", "checked", "draggable"]);

function appendChildSafe(parent, child) {
  if (child === null || child === undefined || child === false) return;
  if (Array.isArray(child)) {
    for (const item of child) appendChildSafe(parent, item);
  } else if (child instanceof Node) {
    parent.appendChild(child);
  } else {
    parent.appendChild(document.createTextNode(String(child)));
  }
}

export function el(tag, attrs = null, ...children) {
  const node = document.createElement(tag);
  if (attrs && typeof attrs === "object") {
    for (const [key, val] of Object.entries(attrs)) {
      if (val === null || val === undefined || val === false) {
        if (BOOL_PROPS.has(key)) node[key] = false;
        continue;
      }
      if (key === "className") {
        node.className = String(val);
      } else if (key === "text" || key === "textContent") {
        node.textContent = String(val);
      } else if (key === "dataset" && typeof val === "object") {
        for (const [dk, dv] of Object.entries(val)) {
          if (dv !== null && dv !== undefined && dv !== false) {
            node.dataset[dk] = String(dv);
          }
        }
      } else if (key === "style") {
        if (typeof val === "string") {
          node.style.cssText = val;
        } else if (typeof val === "object") {
          Object.assign(node.style, val);
        }
      } else if (key === "on" && typeof val === "object") {
        for (const [evName, handler] of Object.entries(val)) {
          if (Array.isArray(handler)) {
            node.addEventListener(evName, handler[0], handler[1]);
          } else if (typeof handler === "function") {
            node.addEventListener(evName, handler);
          }
        }
      } else if (key.startsWith("on") && typeof val === "function") {
        node.addEventListener(key.slice(2).toLowerCase(), val);
      } else if (BOOL_PROPS.has(key)) {
        node[key] = Boolean(val);
      } else if (key === "tabIndex" || key === "value") {
        node[key] = val;
      } else if (val === true) {
        node.setAttribute(key, "");
      } else {
        node.setAttribute(key, String(val));
      }
    }
  }
  for (const child of children) {
    appendChildSafe(node, child);
  }
  return node;
}

export function formatTime(sec) {
  if (!Number.isFinite(sec) || sec < 0) return "0:00";
  const total = Math.floor(sec);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  if (h > 0) {
    return `${h}:${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}`;
  }
  return `${m}:${String(s).padStart(2, "0")}`;
}

export function parseTimeInput(raw) {
  const s = String(raw ?? "").trim();
  if (!s) return null;
  if (/^\d+(\.\d+)?$/.test(s)) return Number(s);
  const parts = s.split(":").map((p) => Number(p.trim()));
  if (parts.some((n) => !Number.isFinite(n) || n < 0)) return null;
  if (parts.length === 2) return parts[0] * 60 + parts[1];
  if (parts.length === 3) return parts[0] * 3600 + parts[1] * 60 + parts[2];
  return null;
}

export function hasValidIntro(ep) {
  return (
    ep &&
    ep.intro_start_sec !== null &&
    ep.intro_end_sec !== null &&
    Number.isFinite(ep.intro_start_sec) &&
    Number.isFinite(ep.intro_end_sec) &&
    ep.intro_end_sec > ep.intro_start_sec + 1
  );
}

export function hasValidOutro(ep, duration = 0) {
  if (!ep || ep.outro_start_sec === null || ep.outro_start_sec === undefined) return false;
  if (!Number.isFinite(ep.outro_start_sec) || ep.outro_start_sec <= 30) return false;
  const dur = duration > 0 ? duration : ep.duration_sec || 0;
  if (dur > 0 && ep.outro_start_sec >= dur - 2) return false;
  return true;
}

export function showMonogram(name) {
  const words = String(name || "TV")
    .trim()
    .split(/\s+/)
    .filter(Boolean);
  if (words.length >= 2) {
    return (words[0][0] + words[1][0]).toUpperCase();
  }
  return String(name || "TV").trim().slice(0, 2).toUpperCase() || "TV";
}

export function showPosterStyle(name) {
  let hash = 0;
  const str = String(name || "");
  for (let i = 0; i < str.length; i++) {
    hash = (hash * 31 + str.charCodeAt(i)) | 0;
  }
  return POSTER_GRADIENTS[Math.abs(hash) % POSTER_GRADIENTS.length];
}

export function showToast(message, variant = "info") {
  const container = byId("toastContainer");
  if (!container) return;
  const toastEl = el("div", {
    className: variant === "success" ? "toast toast-success" : "toast",
    text: message,
  });
  container.appendChild(toastEl);
  setTimeout(() => {
    toastEl.classList.add("toast-exit");
    setTimeout(() => toastEl.remove(), 240);
  }, 3200);
}

export function formatBytes(bytes) {
  const n = Number(bytes);
  if (!Number.isFinite(n) || n <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let idx = 0;
  let val = n;
  while (val >= 1024 && idx < units.length - 1) {
    val /= 1024;
    idx += 1;
  }
  const decimals = idx === 0 ? 0 : val >= 100 ? 0 : val >= 10 ? 1 : 2;
  return `${val.toFixed(decimals)} ${units[idx]}`;
}

let unauthorizedHandler = null;

export function setUnauthorizedHandler(fn) {
  unauthorizedHandler = typeof fn === "function" ? fn : null;
}

export function notifyUnauthorized(path = "", data = null) {
  if (unauthorizedHandler) {
    unauthorizedHandler(path, data);
  }
}

export async function api(path, options = {}) {
  const { skipAuthRedirect = false, headers: customHeaders, ...fetchOpts } = options;
  const init = {
    credentials: "same-origin",
    headers: { "Content-Type": "application/json", ...(customHeaders || {}) },
    ...fetchOpts,
  };
  const res = await fetch(path, init);
  const data = await res.json().catch(() => ({}));
  if (res.status === 401 && !skipAuthRedirect && unauthorizedHandler) {
    unauthorizedHandler(path, data);
  }
  if (!res.ok) {
    const err = new Error(data.error || `Request failed (${res.status})`);
    err.status = res.status;
    throw err;
  }
  return data;
}

export function folderBasename(pathStr) {
  const cleaned = String(pathStr || "").replace(/[\\/]+$/, "");
  const parts = cleaned.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] || "";
}

export function computeProgressPercent(pos, dur, watched) {
  if (watched) return 100;
  const p = Number(pos) || 0;
  const d = Number(dur) || 0;
  if (d <= 0 || p <= 0) return 0;
  return Math.round(Math.max(0, Math.min(100, (p / d) * 100)) * 10) / 10;
}

export function triggerBrowserDownload(href, filename = "") {
  const link = el("a", { href, download: filename || true });
  document.body.appendChild(link);
  link.click();
  link.remove();
}

export function createProgressTrack(pct, opts = {}) {
  const options = typeof opts === "boolean" ? { complete: opts } : opts || {};
  const width = Math.max(0, Math.min(100, Number(pct) || 0));
  const fillAttrs = {
    className: options.complete ? "progress-fill complete" : "progress-fill",
    style: { width: `${width}%` },
  };
  if (options.dataset) fillAttrs.dataset = options.dataset;
  return el(
    "div",
    { className: options.className ? `progress-track ${options.className}` : "progress-track" },
    el("div", fillAttrs)
  );
}
