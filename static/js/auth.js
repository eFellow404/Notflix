import {
  api,
  byId,
  clearInputs,
  runBusyWithError,
  setError,
  setTogglePair,
  setUnauthorizedHandler,
  showToast,
  withButtonBusy,
} from "./utils.js";
import { state } from "./state.js";
import { closeAllModals, registerModal } from "./library-modals.js";
import {
  clearOfflineForCurrentScope,
  clearOfflineProfile,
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
  "setupPasswordInput",
  "setupConfirmInput",
  "setupPasscodeInput",
  "loginPasswordInput",
  "registerPasswordInput",
  "registerConfirmInput",
  "registerPasscodeInput",
];

let authCallbacks = {
  onAuthenticated: async () => {},
  onLoggedOut: () => {},
};

let accountModalHandle = null;
let authActiveTab = "login";
let handlingUnauthorized = false;

export function isAdmin() {
  return Boolean(state.authEnabled && state.currentUser?.role === "admin");
}

function setE2eeAuthButtonsDisabled(disabled) {
  for (const id of [
    "setupSubmitBtn",
    "loginSubmitBtn",
    "registerSubmitBtn",
    "vaultUnlockSubmitBtn",
  ]) {
    const btn = byId(id);
    if (btn) btn.disabled = Boolean(disabled);
  }
}

export async function checkAuthStatus() {
  try {
    const res = await api("/api/auth/status", { skipAuthRedirect: true });
    state.authEnabled = Boolean(res.auth_enabled);
    state.e2eeEnabled = Boolean(res.e2ee_enabled);
    state.needsSetup = Boolean(res.needs_setup);
    state.signupEnabled = Boolean(res.signup_enabled);
    state.currentUser = res.user || null;
    state.cryptoBundle = res.crypto_bundle || null;
    state.vaultUnlocked = state.e2eeEnabled ? isVaultUnlocked() : false;
    saveOfflineProfile(state.authEnabled, state.currentUser);
    return res;
  } catch (err) {
    // 404 or missing endpoint means standard local notflix without auth
    if (err.status === 404) {
      state.authEnabled = false;
      state.e2eeEnabled = false;
      state.vaultUnlocked = false;
      state.cryptoBundle = null;
      state.needsSetup = false;
      state.signupEnabled = false;
      state.currentUser = null;
      saveOfflineProfile(false, null);
      return {
        auth_enabled: false,
        e2ee_enabled: false,
        needs_setup: false,
        signup_enabled: false,
        user: null,
      };
    }
    throw err;
  }
}

export function applyServerModeUI() {
  const accountBtn = byId("accountBtn");
  const e2eeOn = Boolean(state.authEnabled && state.e2eeEnabled);
  const insecureE2ee = e2eeOn && !checkSecureContext();

  byId("authE2eeBadge")?.classList.toggle("hidden", !e2eeOn);
  byId("httpsRequiredBanner")?.classList.toggle("hidden", !insecureE2ee);
  byId("setupZeroRecoveryBox")?.classList.toggle("hidden", !e2eeOn);
  byId("registerZeroRecoveryBox")?.classList.toggle("hidden", !e2eeOn);
  byId("lockVaultBtn")?.classList.toggle("hidden", !e2eeOn);
  byId("adminAddUserForm")?.classList.toggle("hidden", e2eeOn);

  const setupAck = byId("setupZeroRecoveryAck");
  if (setupAck) setupAck.required = e2eeOn;
  const regAck = byId("registerZeroRecoveryAck");
  if (regAck) regAck.required = e2eeOn;
  setE2eeAuthButtonsDisabled(insecureE2ee);

  if (!state.authEnabled) {
    accountBtn?.classList.add("hidden");
    byId("syncKeysBanner")?.classList.add("hidden");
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
    tabs.classList.add("hidden");
    setupForm.classList.remove("hidden");
    loginForm.classList.add("hidden");
    registerForm.classList.add("hidden");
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
  const setupAck = byId("setupZeroRecoveryAck");
  if (setupAck) setupAck.checked = false;
  const regAck = byId("registerZeroRecoveryAck");
  if (regAck) regAck.checked = false;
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
    insecure
      ? "HTTPS or localhost is required for WebCrypto end-to-end encryption."
      : errorMessage,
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
  if (res.crypto_bundle) {
    state.cryptoBundle = res.crypto_bundle;
  }
  state.vaultUnlocked = state.e2eeEnabled ? isVaultUnlocked() : false;
  handlingUnauthorized = false;
  saveOfflineProfile(state.authEnabled, state.currentUser);
  await refreshOfflineCache();
  onSuccess?.(res);
  hideAuthGate();
  hideVaultUnlockGate();
  applyServerModeUI();
  await authCallbacks.onAuthenticated();
}

async function submitAuthAction({ btnId, busyLabel, endpoint, payload, onSuccess }) {
  await runBusyWithError(byId(btnId), busyLabel, "authError", async () => {
    const res = await api(endpoint, {
      method: "POST",
      skipAuthRedirect: true,
      body: JSON.stringify(payload),
    });
    await finishAuthenticatedSession(res, onSuccess);
  });
}

async function handleSetupSubmit(ev) {
  ev.preventDefault();
  const username = byId("setupUsernameInput").value.trim();
  const password = byId("setupPasswordInput").value;
  const confirm = byId("setupConfirmInput").value;
  const signupPasscode = byId("setupPasscodeInput").value.trim();

  const errMsg = !username
    ? "Please enter an admin username."
    : validateNewPassword(password, confirm);
  if (errMsg) {
    setError("authError", errMsg);
    return;
  }

  if (state.e2eeEnabled) {
    if (!checkSecureContext()) {
      setError("authError", "HTTPS or localhost is required for WebCrypto E2EE.");
      return;
    }
    if (!byId("setupZeroRecoveryAck")?.checked) {
      setError("authError", "Please acknowledge that there is no password recovery.");
      return;
    }
    await runBusyWithError(byId("setupSubmitBtn"), "Generating PQ Keys…", "authError", async () => {
      const material = await createNewUserCryptoMaterial(password);
      const res = await api("/api/auth/setup", {
        method: "POST",
        skipAuthRedirect: true,
        body: JSON.stringify({
          username,
          ...material,
          signup_passcode: signupPasscode,
        }),
      });
      state.cryptoBundle = res.crypto_bundle || null;
      state.vaultUnlocked = isVaultUnlocked();
      await finishAuthenticatedSession(res, (data) => {
        state.needsSetup = false;
        state.signupEnabled = Boolean(data.signup_enabled);
        showToast(`Welcome, ${data.user.username}! E2EE admin vault is ready.`, "success");
      });
    });
    return;
  }

  await submitAuthAction({
    btnId: "setupSubmitBtn",
    busyLabel: "Creating Admin…",
    endpoint: "/api/auth/setup",
    payload: { username, password, signup_passcode: signupPasscode },
    onSuccess: (res) => {
      state.needsSetup = false;
      state.signupEnabled = Boolean(res.signup_enabled);
      showToast(`Welcome, ${res.user.username}! Server admin is ready.`, "success");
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
    if (!checkSecureContext()) {
      setError("authError", "HTTPS or localhost is required for WebCrypto E2EE.");
      return;
    }
    await runBusyWithError(byId("loginSubmitBtn"), "Unlocking…", "authError", async () => {
      const kdfRes = await api(
        `/api/auth/kdf-params?username=${encodeURIComponent(username)}`,
        { skipAuthRedirect: true },
      );
      const { authSecret } = await derivePasswordKeys(
        password,
        kdfRes.kdf_salt,
        parseKdfParams(kdfRes.kdf_params),
      );
      const res = await api("/api/auth/login", {
        method: "POST",
        skipAuthRedirect: true,
        body: JSON.stringify({ username, auth_secret: authSecret }),
      });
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

  if (state.e2eeEnabled) {
    if (!checkSecureContext()) {
      setError("authError", "HTTPS or localhost is required for WebCrypto E2EE.");
      return;
    }
    if (!byId("registerZeroRecoveryAck")?.checked) {
      setError("authError", "Please acknowledge that there is no password recovery.");
      return;
    }
    await runBusyWithError(
      byId("registerSubmitBtn"),
      "Generating PQ Keys…",
      "authError",
      async () => {
        const material = await createNewUserCryptoMaterial(password);
        const res = await api("/api/auth/register", {
          method: "POST",
          skipAuthRedirect: true,
          body: JSON.stringify({
            username,
            passcode,
            ...material,
          }),
        });
        state.cryptoBundle = res.crypto_bundle || null;
        state.vaultUnlocked = isVaultUnlocked();
        await finishAuthenticatedSession(res, (data) => {
          showToast(`Account created — welcome, ${data.user.username}!`, "success");
        });
      },
    );
    return;
  }

  await submitAuthAction({
    btnId: "registerSubmitBtn",
    busyLabel: "Creating Account…",
    endpoint: "/api/auth/register",
    payload: { username, password, passcode },
    onSuccess: (res) => showToast(`Account created — welcome, ${res.user.username}!`, "success"),
  });
}

async function handleVaultUnlockSubmit(ev) {
  ev.preventDefault();
  const password = byId("vaultUnlockPassword").value;
  if (!password) {
    setError("vaultUnlockError", "Please enter your vault password.");
    return;
  }
  if (!checkSecureContext()) {
    setError("vaultUnlockError", "HTTPS or localhost is required for WebCrypto E2EE.");
    return;
  }

  await runBusyWithError(
    byId("vaultUnlockSubmitBtn"),
    "Unlocking…",
    "vaultUnlockError",
    async () => {
      if (!state.cryptoBundle) {
        await checkAuthStatus();
      }
      if (!state.cryptoBundle) {
        clearSessionUI("Session expired. Please sign in again.");
        return;
      }
      await unlockVault({ password, cryptoBundle: state.cryptoBundle });
      state.vaultUnlocked = true;
      hideVaultUnlockGate();
      applyServerModeUI();
      await authCallbacks.onAuthenticated();
    },
  );
}

function clearSessionUI(errorMessage = "") {
  closeAllModals({ force: true });
  lockVault();
  clearVaultState();
  state.vaultUnlocked = false;
  state.cryptoBundle = null;
  state.currentUser = null;
  state.shows = [];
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
      await api("/api/auth/logout", { method: "POST", skipAuthRedirect: true, body: "{}" });
    } catch {
      // Clear local session regardless
    }
    clearSessionUI();
  });
}

export function initAuth(hooks = {}) {
  authCallbacks = { ...authCallbacks, ...hooks };

  accountModalHandle = registerModal({
    backdropId: "accountModalBackdrop",
    closeIds: ["closeAccountModalBtn"],
    onClose: () => {
      resetAdminUiState();
    },
  });

  setUnauthorizedHandler(() => {
    if (!state.authEnabled || handlingUnauthorized) return;
    handlingUnauthorized = true;
    clearSessionUI("Session expired. Please sign in again.");
  });

  byId("authTabLogin")?.addEventListener("click", () => {
    authActiveTab = "login";
    setError("authError", "");
    syncAuthGateForms();
  });
  byId("authTabRegister")?.addEventListener("click", () => {
    if (!state.signupEnabled) return;
    authActiveTab = "register";
    setError("authError", "");
    syncAuthGateForms();
  });

  byId("authSetupForm")?.addEventListener("submit", handleSetupSubmit);
  byId("authLoginForm")?.addEventListener("submit", handleLoginSubmit);
  byId("authRegisterForm")?.addEventListener("submit", handleRegisterSubmit);
  byId("vaultUnlockForm")?.addEventListener("submit", handleVaultUnlockSubmit);
  byId("vaultUnlockSignOutBtn")?.addEventListener("click", () =>
    handleSignOut("vaultUnlockSignOutBtn"),
  );

  initAdminPanel({
    checkAuthStatus,
    onProfileUpdated: renderProfileSummary,
  });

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
