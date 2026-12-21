import {
  api,
  byId,
  clearInputs,
  onById,
  runBusyWithError,
  setError,
  setHidden,
  setTogglePair,
  setUnauthorizedHandler,
  showToast,
  withButtonBusy,
} from "./utils.js";
import { applyAuthStatusState, clearAuthSessionState, state } from "./state.js";
import { closeAllModals, registerModal } from "./library-modals.js";
import {
  clearOfflineForCurrentScope,
  clearOfflineProfile,
  getStoredOfflineProfile,
  refreshOfflineCache,
  saveOfflineProfile,
} from "./offline.js";
import {
  checkSecureContext,
  createNewUserCryptoMaterial,
  derivePasswordKeys,
  isVaultUnlocked,
  lockVault,
  unlockVault,
} from "./crypto.js";
import { clearVaultState } from "./vault-api.js";
import { initAdminPanel, loadAdminData, resetAdminUiState } from "./auth-admin.js";
import {
  initAccountModal,
  parseKdfParams,
  renderProfileSummary,
  validateNewPassword,
} from "./auth-account.js";

const AUTH_SECRET_INPUTS = [
  "setupPasswordInput", "setupConfirmInput", "setupPasscodeInput",
  "loginPasswordInput", "registerPasswordInput", "registerConfirmInput", "registerPasscodeInput",
];
const E2EE_SUBMIT_BTNS = ["setupSubmitBtn", "loginSubmitBtn", "registerSubmitBtn", "vaultUnlockSubmitBtn"];
const ZERO_RECOVERY_ACKS = ["setupZeroRecoveryAck", "registerZeroRecoveryAck"];
const LOCAL_AUTH_STATUS = {
  auth_enabled: false,
  e2ee_enabled: false,
  needs_setup: false,
  signup_enabled: false,
  user: null,
};

let authCallbacks = { onAuthenticated: async () => {}, onLoggedOut: () => {} };
let accountModalHandle = null;
let authActiveTab = "login";
let handlingUnauthorized = false;

const postAuthJson = (endpoint, payload = {}) =>
  api(endpoint, { method: "POST", skipAuthRedirect: true, body: JSON.stringify(payload) });

export function isAdmin() {
  return Boolean(state.authEnabled && state.currentUser?.role === "admin");
}

function setE2eeAuthButtonsDisabled(disabled) {
  for (const id of E2EE_SUBMIT_BTNS) {
    const btn = byId(id);
    if (btn) btn.disabled = Boolean(disabled);
  }
}

export async function checkAuthStatus() {
  try {
    const res = await api("/api/auth/status", { skipAuthRedirect: true });
    applyAuthStatusState(res);
    state.vaultUnlocked = state.e2eeEnabled ? isVaultUnlocked() : false;
    saveOfflineProfile(state.authEnabled, state.currentUser, state.e2eeEnabled, state.cryptoBundle);
    return res;
  } catch (err) {
    // 404 or missing endpoint means standard local notflix without auth
    if (err.status === 404) {
      applyAuthStatusState(LOCAL_AUTH_STATUS);
      state.vaultUnlocked = false;
      saveOfflineProfile(false, null, false, null);
      return { ...LOCAL_AUTH_STATUS };
    }
    throw err;
  }
}

export function applyServerModeUI() {
  const accountBtn = byId("accountBtn");
  const e2eeOn = Boolean(state.authEnabled && state.e2eeEnabled);
  const insecureE2ee = e2eeOn && !checkSecureContext();

  setHidden(["authE2eeBadge", "setupZeroRecoveryBox", "registerZeroRecoveryBox", "lockVaultBtn"], !e2eeOn);
  byId("httpsRequiredBanner")?.classList.toggle("hidden", !insecureE2ee);
  byId("adminAddUserForm")?.classList.toggle("hidden", e2eeOn);

  for (const id of ZERO_RECOVERY_ACKS) {
    const ack = byId(id);
    if (ack) ack.required = e2eeOn;
  }
  setE2eeAuthButtonsDisabled(insecureE2ee);

  if (!state.authEnabled) {
    setHidden(["accountBtn", "syncKeysBanner"], true);
    return;
  }

  // Hide local updater in server mode and reuse its slot for account pill
  byId("updateBtn")?.classList.add("hidden");

  if (state.currentUser && accountBtn) {
    const { username } = state.currentUser;
    const prefix = isAdmin() ? "★" : e2eeOn ? "🔒" : "●";
    accountBtn.textContent = `${prefix} ${username}`;
    accountBtn.title = isAdmin()
      ? `${username} (Admin) — Account & Server Settings`
      : `${username} — Account Settings`;
    accountBtn.classList.remove("hidden");
  } else {
    accountBtn?.classList.add("hidden");
  }

  const textMap = {
    openAddModalLabel: "Add Media",
    emptyAddBtn: "+ Add Your First Media",
    emptyLibraryTitle: "No media added yet",
    emptyLibraryDesc: e2eeOn
      ? "Upload a movie or TV show folder. Everything—videos, subtitles, artwork, and titles—is encrypted in your browser with post-quantum cryptography before reaching the server."
      : "Upload a movie or TV show folder to start streaming. Notflix automatically organizes seasons, detects intros, and remembers where you left off.",
  };
  for (const [id, text] of Object.entries(textMap)) {
    const node = byId(id);
    if (node) node.textContent = text;
  }
}

function syncAuthGateForms() {
  const setupForm = byId("authSetupForm");
  const loginForm = byId("authLoginForm");
  const registerForm = byId("authRegisterForm");
  const tabs = byId("authTabs");
  const subtitle = byId("authSubtitle");

  if (state.needsSetup) {
    subtitle.textContent = "Set up your server admin account to get started.";
    setHidden(["authTabs", "authLoginForm", "authRegisterForm"], true);
    setupForm.classList.remove("hidden");
    byId("setupUsernameInput")?.focus();
    return;
  }

  setupForm.classList.add("hidden");
  if (!state.signupEnabled) authActiveTab = "login";
  tabs.classList.toggle("hidden", !state.signupEnabled);

  const isLogin = authActiveTab !== "register";
  subtitle.textContent = isLogin
    ? "Sign in to access your media library."
    : "Create an account using the server invite passcode.";

  setTogglePair("authTabLogin", "authTabRegister", isLogin, "aria-selected");
  loginForm.classList.toggle("hidden", !isLogin);
  registerForm.classList.toggle("hidden", isLogin);
  byId(isLogin ? "loginUsernameInput" : "registerUsernameInput")?.focus();
}

export function showAuthGate(errorMessage = "") {
  if (!state.authEnabled) return;
  hideVaultUnlockGate();
  authActiveTab = "login";
  setError("authError", errorMessage);
  byId("authGate")?.classList.remove("hidden");
  applyServerModeUI();
  syncAuthGateForms();
}

function hideAuthGate() {
  setError("authError", "");
  byId("authGate")?.classList.add("hidden");
  clearInputs(AUTH_SECRET_INPUTS);
  for (const id of ZERO_RECOVERY_ACKS) {
    const ack = byId(id);
    if (ack) ack.checked = false;
  }
}

export function showVaultUnlockGate(errorMessage = "") {
  if (!state.authEnabled || !state.e2eeEnabled) return;
  hideAuthGate();
  const subtitle = byId("vaultUnlockSubtitle");
  if (subtitle) {
    subtitle.textContent = state.currentUser?.username
      ? `Welcome back, ${state.currentUser.username}. Enter your password to unlock your encrypted vault.`
      : "Enter your password to unlock your encrypted vault.";
  }
  const insecure = !checkSecureContext();
  setError(
    "vaultUnlockError",
    insecure ? "HTTPS or localhost is required for WebCrypto end-to-end encryption." : errorMessage,
  );
  const submitBtn = byId("vaultUnlockSubmitBtn");
  if (submitBtn) submitBtn.disabled = insecure;
  byId("vaultUnlockGate")?.classList.remove("hidden");
  if (!insecure) byId("vaultUnlockPassword")?.focus();
}

export function hideVaultUnlockGate() {
  setError("vaultUnlockError", "");
  clearInputs(["vaultUnlockPassword"]);
  byId("vaultUnlockGate")?.classList.add("hidden");
}

async function finishAuthenticatedSession(res, onSuccess) {
  state.currentUser = res.user;
  if (res.crypto_bundle) state.cryptoBundle = res.crypto_bundle;
  state.vaultUnlocked = state.e2eeEnabled ? isVaultUnlocked() : false;
  handlingUnauthorized = false;
  saveOfflineProfile(state.authEnabled, state.currentUser, state.e2eeEnabled, state.cryptoBundle);
  await refreshOfflineCache();
  onSuccess?.(res);
  hideAuthGate();
  hideVaultUnlockGate();
  applyServerModeUI();
  await authCallbacks.onAuthenticated();
}

async function submitAuthAction({ btnId, busyLabel, endpoint, payload, onSuccess }) {
  await runBusyWithError(byId(btnId), busyLabel, "authError", async () => {
    const res = await postAuthJson(endpoint, payload);
    await finishAuthenticatedSession(res, onSuccess);
  });
}

function ensureSecureE2eeContext(errorId = "authError") {
  if (checkSecureContext()) return true;
  setError(errorId, "HTTPS or localhost is required for WebCrypto E2EE.");
  return false;
}

async function submitNewAccount({ btnId, ackId, busyLabel, endpoint, password, basePayload, onSuccess }) {
  if (state.e2eeEnabled) {
    if (!ensureSecureE2eeContext()) return;
    if (!byId(ackId)?.checked) {
      setError("authError", "Please acknowledge that there is no password recovery.");
      return;
    }
    await runBusyWithError(byId(btnId), "Generating PQ Keys…", "authError", async () => {
      const material = await createNewUserCryptoMaterial(password);
      const res = await postAuthJson(endpoint, { ...basePayload, ...material });
      state.cryptoBundle = res.crypto_bundle || null;
      state.vaultUnlocked = isVaultUnlocked();
      await finishAuthenticatedSession(res, onSuccess);
    });
    return;
  }

  await submitAuthAction({ btnId, busyLabel, endpoint, payload: { ...basePayload, password }, onSuccess });
}

async function handleSetupSubmit(ev) {
  ev.preventDefault();
  const username = byId("setupUsernameInput").value.trim();
  const password = byId("setupPasswordInput").value;
  const confirm = byId("setupConfirmInput").value;
  const signupPasscode = byId("setupPasscodeInput").value.trim();

  const errMsg = !username ? "Please enter an admin username." : validateNewPassword(password, confirm);
  if (errMsg) {
    setError("authError", errMsg);
    return;
  }

  await submitNewAccount({
    btnId: "setupSubmitBtn",
    ackId: "setupZeroRecoveryAck",
    busyLabel: "Creating Admin…",
    endpoint: "/api/auth/setup",
    password,
    basePayload: { username, signup_passcode: signupPasscode },
    onSuccess: (data) => {
      state.needsSetup = false;
      state.signupEnabled = Boolean(data.signup_enabled);
      showToast(
        state.e2eeEnabled
          ? `Welcome, ${data.user.username}! E2EE admin vault is ready.`
          : `Welcome, ${data.user.username}! Server admin is ready.`,
        "success",
      );
    },
  });
}

async function handleLoginSubmit(ev) {
  ev.preventDefault();
  const username = byId("loginUsernameInput").value.trim();
  const password = byId("loginPasswordInput").value;

  if (!username || !password) {
    setError("authError", "Please enter your username and password.");
    return;
  }

  if (state.e2eeEnabled) {
    if (!ensureSecureE2eeContext()) return;
    await runBusyWithError(byId("loginSubmitBtn"), "Unlocking…", "authError", async () => {
      const kdfRes = await api(`/api/auth/kdf-params?username=${encodeURIComponent(username)}`, {
        skipAuthRedirect: true,
      });
      const { authSecret } = await derivePasswordKeys(
        password,
        kdfRes.kdf_salt,
        parseKdfParams(kdfRes.kdf_params),
      );
      const res = await postAuthJson("/api/auth/login", { username, auth_secret: authSecret });
      await unlockVault({ password, cryptoBundle: res.crypto_bundle });
      state.cryptoBundle = res.crypto_bundle || null;
      state.vaultUnlocked = true;
      await finishAuthenticatedSession(res);
    });
    return;
  }

  await submitAuthAction({
    btnId: "loginSubmitBtn",
    busyLabel: "Signing In…",
    endpoint: "/api/auth/login",
    payload: { username, password },
  });
}

async function handleRegisterSubmit(ev) {
  ev.preventDefault();
  const username = byId("registerUsernameInput").value.trim();
  const password = byId("registerPasswordInput").value;
  const confirm = byId("registerConfirmInput").value;
  const passcode = byId("registerPasscodeInput").value.trim();

  const errMsg = !username
    ? "Please choose a username."
    : validateNewPassword(password, confirm) ||
      (!passcode ? "Please enter the server invite passcode." : null);
  if (errMsg) {
    setError("authError", errMsg);
    return;
  }

  await submitNewAccount({
    btnId: "registerSubmitBtn",
    ackId: "registerZeroRecoveryAck",
    busyLabel: "Creating Account…",
    endpoint: "/api/auth/register",
    password,
    basePayload: { username, passcode },
    onSuccess: (data) => showToast(`Account created — welcome, ${data.user.username}!`, "success"),
  });
}

async function handleVaultUnlockSubmit(ev) {
  ev.preventDefault();
  const password = byId("vaultUnlockPassword").value;
  if (!password) {
    setError("vaultUnlockError", "Please enter your vault password.");
    return;
  }
  if (!ensureSecureE2eeContext("vaultUnlockError")) return;

  await runBusyWithError(byId("vaultUnlockSubmitBtn"), "Unlocking…", "vaultUnlockError", async () => {
    if (!state.cryptoBundle) {
      if (state.offlineMode) {
        state.cryptoBundle = getStoredOfflineProfile()?.cryptoBundle || null;
      } else {
        await checkAuthStatus();
      }
    }
    if (!state.cryptoBundle) {
      if (state.offlineMode) {
        setError(
          "vaultUnlockError",
          "Offline vault key bundle is unavailable. Reconnect once to refresh your offline profile.",
        );
        return;
      }
      clearSessionUI("Session expired. Please sign in again.");
      return;
    }
    await unlockVault({ password, cryptoBundle: state.cryptoBundle });
    state.vaultUnlocked = true;
    hideVaultUnlockGate();
    applyServerModeUI();
    await authCallbacks.onAuthenticated();
  });
}

function clearSessionUI(errorMessage = "") {
  closeAllModals({ force: true });
  lockVault();
  clearVaultState();
  clearAuthSessionState();
  hideVaultUnlockGate();
  applyServerModeUI();
  authCallbacks.onLoggedOut();
  showAuthGate(errorMessage);
}

function handleLockVault() {
  if (!state.e2eeEnabled) return;
  closeAllModals({ force: true });
  lockVault();
  clearVaultState();
  state.vaultUnlocked = false;
  state.shows = [];
  authCallbacks.onLoggedOut();
  showVaultUnlockGate();
}

async function handleSignOut(btnId = "signOutBtn") {
  await withButtonBusy(byId(btnId), "Signing Out…", async () => {
    lockVault();
    clearVaultState();
    state.vaultUnlocked = false;
    await clearOfflineForCurrentScope().catch(() => {});
    clearOfflineProfile();
    try {
      await postAuthJson("/api/auth/logout");
    } catch {
      // Clear local session regardless
    }
    clearSessionUI();
  });
}

function switchAuthTab(tab) {
  if (tab === "register" && !state.signupEnabled) return;
  authActiveTab = tab;
  setError("authError", "");
  syncAuthGateForms();
}

export function initAuth(hooks = {}) {
  authCallbacks = { ...authCallbacks, ...hooks };

  accountModalHandle = registerModal({
    backdropId: "accountModalBackdrop",
    closeIds: ["closeAccountModalBtn"],
    onClose: resetAdminUiState,
  });

  setUnauthorizedHandler(() => {
    if (!state.authEnabled || handlingUnauthorized) return;
    handlingUnauthorized = true;
    clearSessionUI("Session expired. Please sign in again.");
  });

  onById("authTabLogin", "click", () => switchAuthTab("login"));
  onById("authTabRegister", "click", () => switchAuthTab("register"));
  onById("authSetupForm", "submit", handleSetupSubmit);
  onById("authLoginForm", "submit", handleLoginSubmit);
  onById("authRegisterForm", "submit", handleRegisterSubmit);
  onById("vaultUnlockForm", "submit", handleVaultUnlockSubmit);
  onById("vaultUnlockSignOutBtn", "click", () => handleSignOut("vaultUnlockSignOutBtn"));

  initAdminPanel({ checkAuthStatus, onProfileUpdated: renderProfileSummary });

  initAccountModal({
    isAdmin,
    checkAuthStatus,
    applyServerModeUI,
    showAuthGate,
    loadAdminData,
    resetAdminUiState,
    onLockVault: handleLockVault,
    onSignOut: handleSignOut,
    openModal: () => accountModalHandle?.open(),
  });
}
