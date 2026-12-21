// Account modal UI (profile summary, password change, vault lock, and sign-out wiring).

import {
  api,
  byId,
  clearInputs,
  formatBytes,
  runBusyWithError,
  setError,
  setTogglePair,
  showToast,
} from "./utils.js";
import { state } from "./state.js";
import { saveOfflineProfile } from "./offline.js";
import {
  checkSecureContext,
  derivePasswordKeys,
  isVaultUnlocked,
  rewrapPrivateKeyForNewPassword,
} from "./crypto.js";

const CHANGE_PASSWORD_INPUTS = [
  "curPasswordInput",
  "newPasswordInput",
  "confirmNewPasswordInput",
];

let accountHooks = {
  isAdmin: () => false,
  checkAuthStatus: async () => {},
  applyServerModeUI: () => {},
  showAuthGate: () => {},
  loadAdminData: async () => {},
  resetAdminUiState: () => {},
  onLockVault: () => {},
  onSignOut: async () => {},
  openModal: () => {},
};

let accountActiveTab = "profile";

export function validateNewPassword(pw, confirm, label = "Password") {
  if (pw.length < 6) return `${label} must be at least 6 characters.`;
  if (pw !== confirm) return `${label}s do not match.`;
  return null;
}

export function parseKdfParams(raw) {
  if (!raw) return undefined;
  return typeof raw === "string" ? JSON.parse(raw) : raw;
}

export function renderProfileSummary() {
  const user = state.currentUser;
  if (!user) return;
  byId("accountUsername").textContent = user.username;
  const roleBadge = byId("accountRoleBadge");
  roleBadge.textContent = user.role === "admin" ? "Admin" : "Member";
  roleBadge.classList.toggle("pill-accent", user.role === "admin");

  const used = Number(user.storage_used_bytes || 0);
  const quota = Number(user.quota_bytes || 0);
  const storageText = byId("accountStorageText");
  const barWrap = byId("accountStorageBarWrap");
  const fill = byId("accountStorageFill");

  if (quota > 0) {
    const pct = Math.max(0, Math.min(100, Math.round((used / quota) * 100)));
    storageText.textContent = `${formatBytes(used)} of ${formatBytes(quota)} used (${pct}%)`;
    barWrap.classList.remove("hidden");
    fill.style.width = `${pct}%`;
    fill.classList.toggle("complete", pct < 85);
  } else {
    storageText.textContent = `${formatBytes(used)} used · Unlimited quota`;
    barWrap.classList.add("hidden");
  }
}

function switchAccountTab(tab) {
  accountActiveTab = tab === "admin" && accountHooks.isAdmin() ? "admin" : "profile";
  const isProfile = accountActiveTab === "profile";

  setTogglePair("accountTabProfile", "accountTabAdmin", isProfile, "aria-selected");
  byId("accountProfilePane")?.classList.toggle("hidden", !isProfile);
  byId("accountAdminPane")?.classList.toggle("hidden", isProfile);
  if (!isProfile) accountHooks.loadAdminData();
}

export async function openAccountModal(initialTab = "profile") {
  if (!state.authEnabled || !state.currentUser) return;
  accountHooks.resetAdminUiState();

  try {
    await accountHooks.checkAuthStatus();
    accountHooks.applyServerModeUI();
  } catch {
    // Use cached user info
  }
  if (!state.currentUser) {
    accountHooks.showAuthGate("Session expired. Please sign in again.");
    return;
  }

  renderProfileSummary();
  setError("changePasswordError", "");
  clearInputs(CHANGE_PASSWORD_INPUTS);
  byId("accountTabs")?.classList.toggle("hidden", !accountHooks.isAdmin());
  switchAccountTab(initialTab);
  accountHooks.openModal();
}

async function handleChangePassword(ev) {
  ev.preventDefault();
  const currentPassword = byId("curPasswordInput").value;
  const newPassword = byId("newPasswordInput").value;
  const confirmPassword = byId("confirmNewPasswordInput").value;

  const errMsg =
    !currentPassword || !newPassword
      ? "Please fill out your current and new password."
      : validateNewPassword(newPassword, confirmPassword, "New password");
  if (errMsg) {
    setError("changePasswordError", errMsg);
    return;
  }

  if (state.e2eeEnabled) {
    if (!checkSecureContext()) {
      setError("changePasswordError", "HTTPS or localhost is required for WebCrypto E2EE.");
      return;
    }
    if (!isVaultUnlocked() || !state.cryptoBundle) {
      setError("changePasswordError", "Unlock your vault before changing your password.");
      return;
    }
    await runBusyWithError(
      byId("changePasswordBtn"),
      "Re-encrypting…",
      "changePasswordError",
      async () => {
        const { authSecret: currentAuthSecret } = await derivePasswordKeys(
          currentPassword,
          state.cryptoBundle.kdf_salt,
          parseKdfParams(state.cryptoBundle.kdf_params),
        );
        const rewrapped = await rewrapPrivateKeyForNewPassword(newPassword);
        const res = await api("/api/auth/password", {
          method: "POST",
          skipAuthRedirect: true,
          body: JSON.stringify({
            current_auth_secret: currentAuthSecret,
            ...rewrapped,
          }),
        });
        if (res.crypto_bundle) {
          state.cryptoBundle = res.crypto_bundle;
          saveOfflineProfile(
            state.authEnabled,
            state.currentUser,
            state.e2eeEnabled,
            state.cryptoBundle,
          );
        }
        clearInputs(CHANGE_PASSWORD_INPUTS);
        showToast("Password & vault key updated", "success");
      },
    );
    return;
  }

  await runBusyWithError(
    byId("changePasswordBtn"),
    "Updating…",
    "changePasswordError",
    async () => {
      await api("/api/auth/password", {
        method: "POST",
        body: JSON.stringify({ current_password: currentPassword, new_password: newPassword }),
      });
      clearInputs(CHANGE_PASSWORD_INPUTS);
      showToast("Password updated", "success");
    },
  );
}

export function initAccountModal(hooks = {}) {
  accountHooks = { ...accountHooks, ...hooks };
  byId("accountBtn")?.addEventListener("click", () => openAccountModal("profile"));
  byId("accountTabProfile")?.addEventListener("click", () => switchAccountTab("profile"));
  byId("accountTabAdmin")?.addEventListener("click", () => switchAccountTab("admin"));
  byId("changePasswordForm")?.addEventListener("submit", handleChangePassword);
  byId("lockVaultBtn")?.addEventListener("click", () => accountHooks.onLockVault());
  byId("signOutBtn")?.addEventListener("click", () => accountHooks.onSignOut("signOutBtn"));
}
