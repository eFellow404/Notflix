// Library grid rendering, poster art loading, continue-watching strip, and card builders.

import {
  byId,
  createProgressTrack,
  el,
  encodePath,
  showMonogram,
  showPosterStyle,
} from "./utils.js";
import { state } from "./state.js";
import { getOfflineShowIds } from "./offline.js";
import { ensureVaultPosterUrl } from "./vault-api.js";

function getFilteredSortedShows() {
  const q = state.libraryQuery.trim().toLowerCase();
  const filter = state.libraryMediaFilter;
  let list = state.shows.filter((s) => {
    if (filter === "movie" && s.media_type !== "movie") return false;
    if (filter === "tv" && s.media_type === "movie") return false;
    return !q || s.name.toLowerCase().includes(q);
  });
  if (state.librarySort === "alpha") {
    list = [...list].sort((a, b) => a.name.localeCompare(b.name, undefined, { sensitivity: "base" }));
  }
  return list;
}

function createPosterArt(show, containerClass, attrs = {}, ...extraChildren) {
  let posterImg = null;
  let needsVaultPoster = false;
  if (show.offline_poster_url) {
    posterImg = el("img", {
      className: "show-poster-img",
      src: show.offline_poster_url,
      alt: "",
    });
  } else if (show.has_poster && !state.offlineMode) {
    if (state.e2eeEnabled) {
      const cachedUrl = state.vaultPosterUrls.get(show.id);
      if (cachedUrl) {
        posterImg = el("img", {
          className: "show-poster-img",
          src: cachedUrl,
          alt: "",
        });
      } else {
        needsVaultPoster = true;
      }
    } else {
      posterImg = el("img", {
        className: "show-poster-img",
        src: `/api/shows/${encodePath(show.id)}/poster`,
        alt: "",
        loading: "lazy",
      });
      posterImg.addEventListener("error", () => posterImg.remove(), { once: true });
    }
  }
  const container = el(
    "div",
    {
      ...attrs,
      className: containerClass,
      style: { background: showPosterStyle(show.name), ...(attrs.style || {}) },
    },
    el("span", { className: "show-poster-monogram", "aria-hidden": "true" }, showMonogram(show.name)),
    posterImg,
    ...extraChildren
  );
  if (needsVaultPoster) {
    void ensureVaultPosterUrl(show.id).then((url) => {
      if (!url || !container.isConnected) return;
      show.offline_poster_url = url;
      const img = el("img", { className: "show-poster-img", src: url, alt: "" });
      const mono = container.querySelector(".show-poster-monogram");
      if (mono?.nextSibling) {
        container.insertBefore(img, mono.nextSibling);
      } else {
        container.appendChild(img);
      }
    });
  }
  return container;
}

export function renderContinueStrip(allShows) {
  const section = byId("continueSection");
  const strip = byId("continueStrip");
  if (!section || !strip) return;

  const inProgress = allShows
    .filter((s) => s.last_watched_at && s.watched_count < s.episode_count && s.current_episode)
    .sort((a, b) => String(b.last_watched_at).localeCompare(String(a.last_watched_at)));

  if (inProgress.length < 1) {
    section.classList.add("hidden");
    strip.replaceChildren();
    return;
  }

  const frag = document.createDocumentFragment();
  for (const show of inProgress) {
    const isMovie = show.media_type === "movie";
    const ep = show.current_episode;
    const subLabel = isMovie ? "Resume" : ep.display_code;
    const art = createPosterArt(
      show,
      "continue-card-art",
      {},
      el("span", { className: "poster-play-overlay", "aria-hidden": "true" }, "▶"),
      el("div", { className: "continue-card-progress" }, createProgressTrack(ep.progress_percent))
    );

    frag.appendChild(
      el(
        "button",
        {
          className: "continue-card",
          type: "button",
          dataset: { continueShow: show.id },
          title: isMovie ? `Resume ${show.name}` : `Resume ${show.name} · ${ep.display_code}`,
        },
        art,
        el(
          "div",
          { className: "continue-card-body" },
          el("div", { className: "continue-card-title" }, show.name),
          el("div", { className: "continue-card-sub" }, subLabel)
        )
      )
    );
  }

  section.classList.remove("hidden");
  strip.replaceChildren(frag);
}

function buildCardBadges(show, offlineShowIds) {
  const privateBadge =
    show.visibility === "private"
      ? el("span", { className: "poster-badge-private", title: "Private", "aria-label": "Private" }, "🔒")
      : null;

  const missingBadge = !show.folder_exists
    ? el("span", { className: "poster-badge-warn", title: "Folder missing on disk" }, "Missing")
    : null;

  const offlineBadge = offlineShowIds.has(show.id)
    ? el("span", { className: "poster-badge-offline", title: "Saved for offline playback", "aria-label": "Available offline" }, "↓")
    : null;

  return [privateBadge, missingBadge, offlineBadge];
}

function buildCardHoverActions(show, canManage) {
  if (!canManage) return { moreBtn: null, hoverActions: null };

  const moreBtn = el(
    "button",
    {
      className: "poster-more-btn",
      type: "button",
      dataset: { showMore: show.id },
      title: "Show options",
      "aria-label": `Options for ${show.name}`,
    },
    "⋯"
  );

  const hoverActions = el(
    "div",
    { className: "poster-hover-actions" },
    el(
      "button",
      {
        className: "poster-action-btn",
        type: "button",
        dataset: { renameShow: show.id },
        title: state.authEnabled ? "Edit title & visibility" : "Rename",
        "aria-label": state.authEnabled ? `Edit ${show.name}` : `Rename ${show.name}`,
      },
      "✎"
    ),
    !state.e2eeEnabled
      ? el(
          "button",
          {
            className: "poster-action-btn",
            type: "button",
            dataset: { rescanShow: show.id },
            title: "Rescan folder",
            "aria-label": `Rescan ${show.name}`,
          },
          "↻"
        )
      : null,
    el(
      "button",
      {
        className: "poster-action-btn poster-action-danger",
        type: "button",
        dataset: { deleteShow: show.id },
        title: show.is_managed_upload
          ? "Remove uploaded media from server"
          : "Remove from Notflix (keeps files on disk)",
        "aria-label": `Remove ${show.name}`,
      },
      "✕"
    )
  );

  return { moreBtn, hoverActions };
}

function buildShowCard(show, offlineShowIds) {
  const canManage = show.can_manage !== false && !state.offlineMode;
  const isPlayable = show.episode_count > 0;
  const badges = buildCardBadges(show, offlineShowIds);
  const { moreBtn, hoverActions } = buildCardHoverActions(show, canManage);
  const playOverlay = isPlayable
    ? el("span", { className: "poster-play-overlay", "aria-hidden": "true" }, "▶")
    : null;

  return el(
    "article",
    {
      className: isPlayable ? "show-card" : "show-card is-empty",
      dataset: { openShow: show.id },
      tabIndex: isPlayable ? 0 : -1,
      role: isPlayable ? "button" : null,
      "aria-label": show.name,
    },
    createPosterArt(show, "show-poster", {}, ...badges, moreBtn, hoverActions, playOverlay),
    el("h3", { className: "show-card-title" }, show.name)
  );
}

export function renderShowsGrid() {
  const showsGrid = byId("showsGrid");
  const libraryNoResults = byId("libraryNoResults");
  if (!showsGrid || !libraryNoResults) return;
  const shows = getFilteredSortedShows();
  const offlineShowIds = getOfflineShowIds();

  if (shows.length === 0) {
    showsGrid.replaceChildren();
    libraryNoResults.classList.remove("hidden");
    return;
  }
  libraryNoResults.classList.add("hidden");

  const frag = document.createDocumentFragment();
  for (const show of shows) frag.appendChild(buildShowCard(show, offlineShowIds));
  showsGrid.replaceChildren(frag);
}

export function hasBothMediaTypes(shows = state.shows) {
  let hasTv = false;
  let hasMovie = false;
  for (const s of shows) {
    if (s.media_type === "movie") hasMovie = true;
    else hasTv = true;
    if (hasTv && hasMovie) return true;
  }
  return false;
}

export function syncMediaFilterBarUI(showBar = hasBothMediaTypes()) {
  const bar = byId("libraryMediaFilterBar");
  if (!bar) return;
  if (!showBar) state.libraryMediaFilter = "all";
  bar.classList.toggle("hidden", !showBar);
  for (const btn of bar.querySelectorAll("[data-media-filter]")) {
    const active = btn.dataset.mediaFilter === state.libraryMediaFilter;
    btn.classList.toggle("active", active);
    btn.setAttribute("aria-pressed", String(active));
  }
}
