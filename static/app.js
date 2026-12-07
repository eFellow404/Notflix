import { api, byId, storageGet } from "./js/utils.js";
import { state } from "./js/state.js";
import { initIntro } from "./js/intro.js";
import { initSidebar, renderSeasonSidebar } from "./js/sidebar.js";
import { initUpdater } from "./js/updater.js";
import { applyServerModeUI, checkAuthStatus, initAuth, showAuthGate } from "./js/auth.js";
import { initUpload, openUploadModal } from "./js/upload.js";
import {
  backToLibrary,
  initPlayer,
  loadEpisode,
  openShow,
  refreshCurrentLinksUI,
  saveCurrentProgress,
  seekToTime,
  stopPlaybackForLogout,
  updatePlayerControlsUI,
} from "./js/player.js";
import {
  clearLibraryView,
  closeOpenModal,
  initLibrary,
  isAnyModalOpen,
  loadLibrary,
  openAddModal,
} from "./js/library.js";

function handleLoggedOut() {
  stopPlaybackForLogout();
  clearLibraryView();
}

async function loadAuthenticatedApp() {
  try {
    const health = await api("/api/health");
    state.ffmpegAvailable = Boolean(health.ffmpeg_available);
  } catch {
    // Ignore transient health check failure
  }
  await loadLibrary();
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
    byId(id).addEventListener("click", backToLibrary);
  }
  for (const id of ["openAddModalBtn", "emptyAddBtn"]) {
    byId(id).addEventListener("click", handleAddTrigger);
  }
}

function restorePreferences() {
  const savedVol = storageGet("notflix_volume");
  if (savedVol !== null && Number.isFinite(Number(savedVol))) {
    byId("videoPlayer").volume = Math.max(0, Math.min(1, Number(savedVol)));
  }
  const savedAuto = storageGet("notflix_autoplay");
  if (savedAuto !== null) {
    state.autoplayNext = savedAuto !== "0";
  }
}

async function init() {
  wireModules();
  restorePreferences();
  updatePlayerControlsUI();

  try {
    await checkAuthStatus();
  } catch {
    state.authEnabled = false;
  }

  if (state.authEnabled) {
    applyServerModeUI();
    if (!state.currentUser) {
      showAuthGate();
      return;
    }
  } else {
    initUpdater();
  }

  await loadAuthenticatedApp();
}

init();
