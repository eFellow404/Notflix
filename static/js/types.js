// @ts-check
// Canonical frontend JSDoc data contracts and pure normalizer factories.
// Zero DOM or network side effects so these contracts can be shared and unit-tested cleanly.

/**
 * @typedef {Object} CryptoBundle
 * @property {string} kdf_salt
 * @property {string | Record<string, unknown>} kdf_params
 * @property {string} pq_public_key
 * @property {string} encrypted_private_key
 */

/**
 * @typedef {Object} OfflineUserSummary
 * @property {string} id
 * @property {string} username
 * @property {string} role
 */

/**
 * @typedef {Object} OfflineProfile
 * @property {boolean} authEnabled
 * @property {boolean} e2eeEnabled
 * @property {OfflineUserSummary | null} user
 * @property {CryptoBundle | null} cryptoBundle
 */

/**
 * @typedef {Object} ChapterMarker
 * @property {number} start_sec
 * @property {number | null} end_sec
 * @property {string} title
 */

/**
 * @typedef {Object} SubtitleRef
 * @property {number} index
 * @property {string} [blob_id]
 * @property {string} label
 * @property {string} lang
 * @property {string} [format]
 * @property {string} [vttText]
 */

/**
 * @typedef {Object} StoryboardMeta
 * @property {number} [cols]
 * @property {number} [rows]
 * @property {number} [frameCount]
 * @property {number} [frame_count]
 * @property {number} [interval]
 * @property {number} [interval_sec]
 * @property {number} [width]
 * @property {number} [height]
 * @property {number} [frame_width]
 * @property {number} [frame_height]
 * @property {number} [duration_sec]
 */

/**
 * Canonical encrypted episode metadata stored inside `vault_items.encrypted_metadata`.
 * @typedef {Object} VaultEpisodeMetadata
 * @property {string} id
 * @property {string | null} blob_id
 * @property {string} mime_type
 * @property {string} filename
 * @property {string} relative_path
 * @property {string} title
 * @property {number | null} season
 * @property {number | null} episode_number
 * @property {number | null} disc
 * @property {boolean} is_extra
 * @property {string} display_code
 * @property {number} duration_sec
 * @property {number} file_size
 * @property {ChapterMarker[]} chapters
 * @property {string | null} thumb_blob_id
 * @property {string | null} storyboard_blob_id
 * @property {StoryboardMeta | Record<string, unknown> | null} storyboard_meta
 * @property {SubtitleRef[]} subtitles
 * @property {number | null} intro_start_sec
 * @property {number | null} intro_end_sec
 * @property {number | null} intro_confidence
 * @property {string | null} intro_source
 * @property {number | null} outro_start_sec
 * @property {string | null} outro_source
 */

/**
 * Canonical encrypted show metadata stored inside `vault_items.encrypted_metadata`.
 * @typedef {Object} VaultShowMetadata
 * @property {number} version
 * @property {string} name
 * @property {"tv" | "movie"} media_type
 * @property {boolean} manual_order
 * @property {string | null} poster_blob_id
 * @property {string | null} poster_mime
 * @property {string | null} intro_scanned_at
 * @property {VaultEpisodeMetadata[]} episodes
 */

/**
 * Canonical episode object consumed by the player and season sidebar.
 * @typedef {Object} EpisodeView
 * @property {string} id
 * @property {string} show_id
 * @property {string | null} [blob_id]
 * @property {string} [mime_type]
 * @property {string} [file_path]
 * @property {string} [relative_path]
 * @property {string} filename
 * @property {string} title
 * @property {number | null} season
 * @property {number | null} episode_number
 * @property {number | null} disc
 * @property {boolean} is_extra
 * @property {string} display_code
 * @property {number} duration_sec
 * @property {number} [file_size]
 * @property {string | null} [thumb_blob_id]
 * @property {string | null} [storyboard_blob_id]
 * @property {StoryboardMeta | Record<string, unknown> | null} [storyboard_meta]
 * @property {SubtitleRef[]} [subtitles]
 * @property {ChapterMarker[] | null} [chapters]
 * @property {number} position_sec
 * @property {boolean} watched
 * @property {number} progress_percent
 * @property {number | null} intro_start_sec
 * @property {number | null} intro_end_sec
 * @property {number | null} [intro_confidence]
 * @property {string | null} [intro_source]
 * @property {number | null} outro_start_sec
 * @property {string | null} [outro_source]
 * @property {string | null} prev_id
 * @property {string | null} next_id
 * @property {number} [index]
 */

/**
 * Canonical show card object consumed by the library view.
 * @typedef {Object} ShowSummary
 * @property {string} id
 * @property {string} name
 * @property {"tv" | "movie"} media_type
 * @property {string | null} [folder_path]
 * @property {string} [visibility]
 * @property {number} episode_count
 * @property {number} watched_count
 * @property {boolean} [has_poster]
 * @property {string | null} [poster_blob_id]
 * @property {string | null} [poster_mime]
 * @property {string | null} [offline_poster_url]
 * @property {boolean} [folder_exists]
 * @property {boolean} [can_manage]
 * @property {boolean} [is_managed_upload]
 * @property {boolean} [manual_order]
 * @property {string | null} [intro_scanned_at]
 * @property {string | null} [last_watched_at]
 * @property {EpisodeView | null} [current_episode]
 */

/**
 * @typedef {Object} LinkedList
 * @property {string | null} head_id
 * @property {string | null} tail_id
 * @property {string | null} current_id
 * @property {EpisodeView[]} episodes
 */

/**
 * @typedef {Object} EpisodeGroup
 * @property {string} key
 * @property {"season" | "disc" | "flat" | "other" | "extras"} kind
 * @property {number} [season]
 * @property {number} [disc]
 * @property {string} label
 * @property {boolean} showDiscDividers
 * @property {EpisodeView[]} episodes
 */

/**
 * @typedef {Object} AudioTrackInfo
 * @property {number} index
 * @property {string} [codec]
 * @property {string} [language]
 * @property {string} [title]
 * @property {number} [channels]
 * @property {boolean} [compatible]
 */

/**
 * @typedef {Object} AuthStatusResponse
 * @property {boolean} [auth_enabled]
 * @property {boolean} [e2ee_enabled]
 * @property {boolean} [needs_setup]
 * @property {boolean} [signup_enabled]
 * @property {OfflineUserSummary | null} [user]
 * @property {CryptoBundle | null} [crypto_bundle]
 */

/**
 * @typedef {"local" | "e2ee" | "offline"} ActiveMode
 */

/**
 * @typedef {Object} ProviderCapabilities
 * @property {boolean} canUpload
 * @property {boolean} canRescanFolder
 * @property {boolean} canManageShows
 * @property {boolean} canReorder
 * @property {boolean} canDetectIntros
 * @property {boolean} canEditIntro
 * @property {boolean} canSaveOffline
 * @property {boolean} canServerRemux
 * @property {boolean} canExportHistory
 * @property {boolean} canUseServerPreview
 * @property {boolean} usesVaultAuth
 */

/**
 * Provider interface contract implemented by local, E2EE vault, and offline backends.
 * @typedef {Object} MediaProvider
 * @property {ActiveMode} mode
 * @property {ProviderCapabilities} capabilities
 * @property {() => Promise<ShowSummary[]>} loadLibrary
 * @property {(showId: string, opts?: Record<string, unknown>) => Promise<{ show: ShowSummary, linked_list: LinkedList, diff?: { added: number, removed: number } | null }>} openShow
 * @property {(showId: string, direction: "next" | "prev") => Promise<{ episode: EpisodeView | null, linked_list?: LinkedList | null }>} [stepEpisode]
 * @property {(showId: string, episodeId: string) => Promise<unknown>} [selectEpisode]
 * @property {(payload: Record<string, unknown>, opts?: { useBeacon?: boolean }) => Promise<unknown>} [saveProgress]
 * @property {(episodeId: string, watched: boolean) => Promise<unknown>} [setWatched]
 * @property {(showId: string, updates: { name?: string, visibility?: string }) => Promise<unknown>} [updateShow]
 * @property {(showId: string) => Promise<unknown>} [deleteShow]
 * @property {(showId: string) => Promise<unknown>} [rescanShow]
 * @property {(showId: string, episodeIds: string[]) => Promise<unknown>} [reorderEpisodes]
 * @property {(showId: string) => Promise<unknown>} [resetOrder]
 * @property {(showId: string, opts?: Record<string, unknown>) => Promise<unknown>} [detectIntros]
 * @property {(episodeId: string, startSec: number, endSec: number) => Promise<unknown>} [saveIntro]
 * @property {(episodeId: string) => Promise<unknown>} [clearIntro]
 * @property {() => Promise<Blob | Record<string, unknown>>} [exportHistory]
 * @property {(data: Record<string, unknown>) => Promise<unknown>} [importHistory]
 */

/* ==================== INTERNAL COERCION HELPERS ==================== */

/**
 * Pick the first defined value among primary and fallback keys.
 * @param {Record<string, unknown>} obj
 * @param {string} primary
 * @param {string} [fallback]
 * @returns {unknown}
 */
function pickKey(obj, primary, fallback) {
  if (obj[primary] !== undefined) return obj[primary];
  if (fallback && obj[fallback] !== undefined) return obj[fallback];
  return undefined;
}

/**
 * @param {unknown} value
 * @returns {string | null}
 */
function toNullableString(value) {
  return typeof value === "string" && value.length > 0 ? value : null;
}

/**
 * @param {unknown} value
 * @param {string} fallback
 * @returns {string}
 */
function toStringOrDefault(value, fallback) {
  return typeof value === "string" && value.length > 0 ? value : fallback;
}

/**
 * @param {unknown} value
 * @returns {number | null}
 */
function toNullableNumber(value) {
  if (value === null || value === undefined || value === "") return null;
  const num = Number(value);
  return Number.isFinite(num) ? num : null;
}

/**
 * @param {unknown} value
 * @param {number} [fallback=0]
 * @returns {number}
 */
function toNonNegativeNumber(value, fallback = 0) {
  if (value === null || value === undefined || value === "") return fallback;
  const num = Number(value);
  return Number.isFinite(num) && num >= 0 ? num : fallback;
}

/**
 * @param {unknown} raw
 * @returns {ChapterMarker | null}
 */
function normalizeChapter(raw) {
  if (!raw || typeof raw !== "object") return null;
  const src = /** @type {Record<string, unknown>} */ (raw);
  const start = toNullableNumber(pickKey(src, "start_sec", "startSec"));
  if (start === null) return null;
  const end = toNullableNumber(pickKey(src, "end_sec", "endSec"));
  const title = typeof src.title === "string" ? src.title : "";
  return {
    start_sec: start,
    end_sec: end,
    title,
  };
}

/**
 * @param {unknown} raw
 * @param {number} fallbackIndex
 * @returns {SubtitleRef | null}
 */
function normalizeSubtitleRef(raw, fallbackIndex) {
  if (!raw || typeof raw !== "object") return null;
  const src = /** @type {Record<string, unknown>} */ (raw);
  const rawIdx = toNullableNumber(src.index);
  const index = rawIdx !== null ? rawIdx : fallbackIndex;
  const label = toStringOrDefault(src.label, `Track ${index + 1}`);
  const lang = toStringOrDefault(src.lang, "und");
  const blobId = toNullableString(pickKey(src, "blob_id", "blobId"));
  const format = toNullableString(src.format);
  const vttText = typeof src.vttText === "string" ? src.vttText : undefined;

  /** @type {SubtitleRef} */
  const sub = { index, label, lang };
  if (blobId !== null) sub.blob_id = blobId;
  if (format !== null) sub.format = format;
  if (vttText !== undefined) sub.vttText = vttText;
  return sub;
}

/* ==================== CANONICAL FACTORIES ==================== */

/**
 * Validate and strip an E2EE crypto bundle to its canonical fields.
 * Returns `null` unless `kdf_salt` and `encrypted_private_key` are non-empty strings.
 * @param {unknown} bundle
 * @returns {CryptoBundle | null}
 */
export function sanitizeCryptoBundle(bundle) {
  if (!bundle || typeof bundle !== "object") return null;
  const src = /** @type {Record<string, unknown>} */ (bundle);
  const kdfSalt = src.kdf_salt;
  const encryptedPrivateKey = src.encrypted_private_key;

  if (
    typeof kdfSalt !== "string" ||
    kdfSalt.trim().length === 0 ||
    typeof encryptedPrivateKey !== "string" ||
    encryptedPrivateKey.trim().length === 0
  ) {
    return null;
  }

  const rawParams = src.kdf_params;
  /** @type {string | Record<string, unknown>} */
  const kdfParams =
    typeof rawParams === "string"
      ? rawParams
      : rawParams && typeof rawParams === "object" && !Array.isArray(rawParams)
        ? /** @type {Record<string, unknown>} */ ({ ...rawParams })
        : "";

  const pqPublicKey = typeof src.pq_public_key === "string" ? src.pq_public_key : "";

  return {
    kdf_salt: kdfSalt,
    kdf_params: kdfParams,
    pq_public_key: pqPublicKey,
    encrypted_private_key: encryptedPrivateKey,
  };
}

/**
 * Build a normalized, minimal `OfflineProfile` without leaking extraneous fields.
 * Includes `cryptoBundle` only when `e2eeEnabled` is true and the bundle is valid.
 * @param {{
 *   authEnabled?: boolean,
 *   e2eeEnabled?: boolean,
 *   user?: Partial<OfflineUserSummary> | Record<string, unknown> | null,
 *   cryptoBundle?: unknown
 * }} [input]
 * @returns {OfflineProfile}
 */
export function createOfflineProfile({
  authEnabled = false,
  e2eeEnabled = false,
  user = null,
  cryptoBundle = null,
} = {}) {
  const isE2ee = Boolean(e2eeEnabled);

  /** @type {OfflineUserSummary | null} */
  let normalizedUser = null;
  if (user && typeof user === "object") {
    const rawUser = /** @type {Record<string, unknown>} */ (user);
    if (rawUser.id !== undefined && rawUser.id !== null && String(rawUser.id).length > 0) {
      normalizedUser = {
        id: String(rawUser.id),
        username: typeof rawUser.username === "string" ? rawUser.username : String(rawUser.username ?? ""),
        role: typeof rawUser.role === "string" ? rawUser.role : String(rawUser.role ?? ""),
      };
    }
  }

  return {
    authEnabled: Boolean(authEnabled),
    e2eeEnabled: isE2ee,
    user: normalizedUser,
    cryptoBundle: isE2ee ? sanitizeCryptoBundle(cryptoBundle) : null,
  };
}

/**
 * Normalize an episode metadata record for `vault_items.encrypted_metadata`.
 * Accepts both snake_case and camelCase keys and guarantees all canonical fields exist.
 * @param {Record<string, unknown> | Partial<VaultEpisodeMetadata> | null | undefined} [raw]
 * @returns {VaultEpisodeMetadata}
 */
export function createVaultEpisodeMetadata(raw) {
  const src =
    raw && typeof raw === "object"
      ? /** @type {Record<string, unknown>} */ (raw)
      : /** @type {Record<string, unknown>} */ ({});

  const id = typeof src.id === "string" ? src.id : String(src.id ?? "");
  const filename = toStringOrDefault(pickKey(src, "filename", "fileName"), "");
  const relativePath = toStringOrDefault(pickKey(src, "relative_path", "relativePath"), filename);
  const title = toStringOrDefault(src.title, filename || "Untitled");

  const rawChapters = src.chapters;
  /** @type {ChapterMarker[]} */
  const chapters = Array.isArray(rawChapters)
    ? /** @type {ChapterMarker[]} */ (rawChapters.map(normalizeChapter).filter(Boolean))
    : [];

  const rawSubtitles = src.subtitles;
  /** @type {SubtitleRef[]} */
  const subtitles = Array.isArray(rawSubtitles)
    ? /** @type {SubtitleRef[]} */ (
        rawSubtitles.map((sub, i) => normalizeSubtitleRef(sub, i)).filter(Boolean)
      )
    : [];

  const rawSbMeta = pickKey(src, "storyboard_meta", "storyboardMeta");
  const storyboardMeta =
    rawSbMeta && typeof rawSbMeta === "object" && !Array.isArray(rawSbMeta)
      ? /** @type {StoryboardMeta} */ ({ .../** @type {Record<string, unknown>} */ (rawSbMeta) })
      : null;

  return {
    id,
    blob_id: toNullableString(pickKey(src, "blob_id", "blobId")),
    mime_type: toStringOrDefault(pickKey(src, "mime_type", "mimeType"), "video/mp4"),
    filename,
    relative_path: relativePath,
    title,
    season: toNullableNumber(src.season),
    episode_number: toNullableNumber(pickKey(src, "episode_number", "episodeNumber")),
    disc: toNullableNumber(src.disc),
    is_extra: Boolean(pickKey(src, "is_extra", "isExtra")),
    display_code: toStringOrDefault(pickKey(src, "display_code", "displayCode"), "EP"),
    duration_sec: toNonNegativeNumber(pickKey(src, "duration_sec", "durationSec"), 0),
    file_size: toNonNegativeNumber(pickKey(src, "file_size", "fileSize"), 0),
    chapters,
    thumb_blob_id: toNullableString(pickKey(src, "thumb_blob_id", "thumbBlobId")),
    storyboard_blob_id: toNullableString(pickKey(src, "storyboard_blob_id", "storyboardBlobId")),
    storyboard_meta: storyboardMeta,
    subtitles,
    intro_start_sec: toNullableNumber(pickKey(src, "intro_start_sec", "introStartSec")),
    intro_end_sec: toNullableNumber(pickKey(src, "intro_end_sec", "introEndSec")),
    intro_confidence: toNullableNumber(pickKey(src, "intro_confidence", "introConfidence")),
    intro_source: toNullableString(pickKey(src, "intro_source", "introSource")),
    outro_start_sec: toNullableNumber(pickKey(src, "outro_start_sec", "outroStartSec")),
    outro_source: toNullableString(pickKey(src, "outro_source", "outroSource")),
  };
}

/**
 * Normalize a show metadata payload for `vault_items.encrypted_metadata`.
 * Passes every episode through `createVaultEpisodeMetadata`.
 * @param {Record<string, unknown> | Partial<VaultShowMetadata> | null | undefined} [raw]
 * @returns {VaultShowMetadata}
 */
export function createVaultShowMetadata(raw) {
  const src =
    raw && typeof raw === "object"
      ? /** @type {Record<string, unknown>} */ (raw)
      : /** @type {Record<string, unknown>} */ ({});

  const name = toStringOrDefault(pickKey(src, "name", "title"), "Untitled Media");
  const rawMediaType = pickKey(src, "media_type", "mediaType");
  const mediaType = rawMediaType === "movie" ? "movie" : "tv";
  const rawEpisodes = Array.isArray(src.episodes) ? src.episodes : [];

  return {
    version: 1,
    name,
    media_type: mediaType,
    manual_order: Boolean(pickKey(src, "manual_order", "manualOrder")),
    poster_blob_id: toNullableString(pickKey(src, "poster_blob_id", "posterBlobId")),
    poster_mime: toNullableString(pickKey(src, "poster_mime", "posterMime")),
    intro_scanned_at: toNullableString(pickKey(src, "intro_scanned_at", "introScannedAt")),
    episodes: rawEpisodes.map((ep) => createVaultEpisodeMetadata(ep)),
  };
}
