import { api, byId, onById, showToast, storageGet } from "./js/utils.js";
import { state } from "./js/state.js";
import { initIntro } from "./js/intro.js";
import {
  initSidebar,
  refreshSidebarOfflineButtons,
  renderSeasonSidebar,
} from "./js/sidebar.js";
import { initUpdater } from "./js/updater.js";
import {
  applyServerModeUI,
  checkAuthStatus,
  hideVaultUnlockGate,
  initAuth,
  showAuthGate,
  showVaultUnlockGate,
} from "./js/auth.js";
import { checkSecureContext, isVaultUnlocked } from "./js/crypto.js";
import {
  checkAndSyncMissingSharedKeys,
  clearVaultState,
} from "./js/vault-api.js";
import { initUpload, openUploadModal } from "./js/upload.js";
import {
  getOfflineCount,
  getStoredOfflineProfile,
  initOffline,
  refreshOfflineCache,
  syncPendingOfflineProgress,
} from "./js/offline.js";
import {
  backToLibrary,
  handleDownloadFileButtonClick,
  handleOfflineEpisodeButtonClick,
  initPlayer,
  loadEpisode,
  openShow,
  refreshCurrentLinksUI,
  saveCurrentProgress,
  seekToTime,
  stopPlaybackForLogout,
  updateCurrentEpisodeOfflineUI,
  updatePlayerControlsUI,
} from "./js/player.js";
import {
  clearLibraryView,
  closeOpenModal,
  initLibrary,
  isAnyModalOpen,
  loadLibrary,
  openAddModal,
  renderLibrary,
  resetLibraryFilters,
} from "./js/library.js";

function handleLoggedOut() {
  stopPlaybackForLogout();
  clearLibraryView();
  clearVaultState();
  state.vaultUnlocked = false;
  hideVaultUnlockGate?.();
}

function syncHttpsBanner() {
  const showWarning = Boolean(state.e2eeEnabled && !checkSecureContext());
  byId("httpsRequiredBanner")?.classList.toggle("hidden", !showWarning);
}

async function loadAuthenticatedApp() {
  syncHttpsBanner();
  if (state.offlineMode) {
    await refreshOfflineCache();
    await loadLibrary();
    return;
  }
  try {
    const health = await api("/api/health");
    state.ffmpegAvailable = Boolean(health.ffmpeg_available);
  } catch {
    // Ignore transient health check failure
  }
  await refreshOfflineCache();
  await syncPendingOfflineProgress().catch(() => 0);
  await loadLibrary();
  if (state.e2eeEnabled && isVaultUnlocked() && !state.offlineMode) {
    void checkAndSyncMissingSharedKeys({ autoSync: true });
  }
}

async function attemptReconnect({ silent = false } = {}) {
  try {
    await checkAuthStatus();
  } catch (err) {
    if (!err?.status && !silent) {
      showToast("Still offline — server could not be reached.");
    }
    return false;
  }

  state.offlineMode = false;
  syncHttpsBanner();
  if (state.authEnabled) {
    applyServerModeUI();
    if (!state.currentUser) {
      showAuthGate();
      return false;
    }
    if (state.e2eeEnabled && !isVaultUnlocked()) {
      showVaultUnlockGate?.();
      return false;
    }
  } else {
    initUpdater();
  }

  await loadAuthenticatedApp();
  if (!silent) showToast("Back online.", "success");
  return true;
}

function wireModules() {
  initIntro({
    onIntroUpdated: renderSeasonSidebar,
    onSeekTo: seekToTime,
    onAfterSkipIntro: () => {
      updatePlayerControlsUI();
      saveCurrentProgress({ immediate: true });
    },
  });

  initSidebar({
    onBeforeEpisodeSwitch: () => saveCurrentProgress({ immediate: true }),
    onEpisodeSelected: (episode) => loadEpisode(episode, { autoPlay: true }),
    onLinksChanged: refreshCurrentLinksUI,
  });

  initPlayer({
    onBackToLibrary: loadLibrary,
    onResetLibraryFilters: resetLibraryFilters,
    isAnyModalOpen,
    closeOpenModal,
  });

  initLibrary({ onOpenShow: openShow });

  initAuth({
    onAuthenticated: loadAuthenticatedApp,
    onLoggedOut: handleLoggedOut,
  });

  initUpload({
    onLibraryChanged: loadLibrary,
    onOpenServerFolder: openAddModal,
  });

  const handleAddTrigger = () => (state.authEnabled ? openUploadModal() : openAddModal());
  for (const id of ["brandBtn", "navLibraryBtn", "watchShowLink"]) {
    onById(id, "click", () => backToLibrary());
  }
  for (const id of ["openAddModalBtn", "emptyAddBtn"]) {
    onById(id, "click", handleAddTrigger);
  }
  onById("offlineEpBtn", "click", handleOfflineEpisodeButtonClick);
  onById("downloadFileBtn", "click", handleDownloadFileButtonClick);
  onById("offlineReconnectBtn", "click", () => attemptReconnect());
  onById("syncSharedKeysBtn", "click", () => {
    void checkAndSyncMissingSharedKeys({ autoSync: true });
  });

  window.addEventListener("popstate", (ev) => {
    if (ev.state?.view === "watch" && ev.state.showId) {
      if (state.view !== "watch" || state.activeShow?.id !== ev.state.showId) {
        openShow(ev.state.showId, { autoPlay: false, fromPopState: true });
      }
    } else if (state.view === "watch") {
      backToLibrary({ fromPopState: true });
    }
  });

  window.addEventListener("online", () => {
    if (state.offlineMode) {
      void attemptReconnect({ silent: true });
    } else {
      void syncPendingOfflineProgress().catch(() => 0);
    }
  });
}

function restorePreferences() {
  const savedVol = storageGet("notflix_volume");
  const video = byId("videoPlayer");
  if (video && savedVol !== null && Number.isFinite(Number(savedVol))) {
    video.volume = Math.max(0, Math.min(1, Number(savedVol)));
  }
  const savedAuto = storageGet("notflix_autoplay");
  if (savedAuto !== null) {
    state.autoplayNext = savedAuto !== "0";
  }
}

async function init() {
  if ("serviceWorker" in navigator) {
    navigator.serviceWorker.register("/sw.js").catch(() => {});
  }

  wireModules();
  restorePreferences();
  updatePlayerControlsUI();

  await initOffline({
    onOfflineChanged: ({ progressOnly = false } = {}) => {
      updateCurrentEpisodeOfflineUI();
      refreshSidebarOfflineButtons();
      if (
        !progressOnly &&
        state.view === "library" &&
        (state.shows.length > 0 || state.offlineMode)
      ) {
        if (state.offlineMode) {
          void loadLibrary();
        } else {
          renderLibrary();
        }
      }
    },
    onPlayOfflineEpisode: async (showId, epId) => {
      await openShow(showId, { autoPlay: true, episodeId: epId });
    },
  });

  try {
    await checkAuthStatus();
  } catch (err) {
    if (!err?.status) {
      const profile = getStoredOfflineProfile();
      if (profile?.authEnabled) {
        state.authEnabled = true;
        state.e2eeEnabled = Boolean(profile.e2eeEnabled);
        state.currentUser = profile.user || null;
        state.cryptoBundle = profile.cryptoBundle || null;
        applyServerModeUI();
      } else {
        state.authEnabled = false;
      }
      await refreshOfflineCache();
      if (getOfflineCount() > 0) {
        state.offlineMode = true;
        if (state.e2eeEnabled && !isVaultUnlocked()) {
          syncHttpsBanner();
          showVaultUnlockGate?.();
          showToast("Offline mode — unlock your vault to view saved downloads.");
          return;
        }
        await loadLibrary();
        showToast("Offline mode — showing saved downloads.");
        return;
      }
    }
    state.authEnabled = false;
  }

  syncHttpsBanner();

  if (state.authEnabled) {
    applyServerModeUI();
    if (!state.currentUser) {
      showAuthGate();
      return;
    }
    if (state.e2eeEnabled && !isVaultUnlocked()) {
      showVaultUnlockGate?.();
      return;
    }
  } else {
    initUpdater();
  }

  await loadAuthenticatedApp();
}

init();
