import {
  api,
  byId,
  clearInputs,
  el,
  encodePath,
  formatBytes,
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

const BYTES_PER_GB = 1024 * 1024 * 1024;
const AUTH_SECRET_INPUTS = [
  "setupPasswordInput",
  "setupConfirmInput",
  "setupPasscodeInput",
  "loginPasswordInput",
  "registerPasswordInput",
  "registerConfirmInput",
  "registerPasscodeInput",
];
const CHANGE_PASSWORD_INPUTS = [
  "curPasswordInput",
  "newPasswordInput",
  "confirmNewPasswordInput",
];

let authCallbacks = {
  onAuthenticated: async () => {},
  onLoggedOut: () => {},
};

let accountModalHandle = null;
let authActiveTab = "login";
let accountActiveTab = "profile";
let adminUsersCache = [];
let adminSettingsCache = null;
let editingUserId = null;
let confirmDeleteUserId = null;
let handlingUnauthorized = false;

export function isAdmin() {
  return Boolean(state.authEnabled && state.currentUser?.role === "admin");
}

function bytesToGbInput(bytes) {
  const n = Number(bytes);
  if (!Number.isFinite(n) || n <= 0) return "0";
  const gb = n / BYTES_PER_GB;
  return Number.isInteger(gb) ? String(gb) : gb.toFixed(1);
}

function gbInputToBytes(raw) {
  const n = Number(String(raw ?? "").trim());
  return Number.isFinite(n) && n > 0 ? Math.round(n * BYTES_PER_GB) : 0;
}

function validateNewPassword(pw, confirm, label = "Password") {
  if (pw.length < 6) return `${label} must be at least 6 characters.`;
  if (pw !== confirm) return `${label}s do not match.`;
  return null;
}

export async function checkAuthStatus() {
  try {
    const res = await api("/api/auth/status", { skipAuthRedirect: true });
    state.authEnabled = Boolean(res.auth_enabled);
    state.needsSetup = Boolean(res.needs_setup);
    state.signupEnabled = Boolean(res.signup_enabled);
    state.currentUser = res.user || null;
    saveOfflineProfile(state.authEnabled, state.currentUser);
    return res;
  } catch (err) {
    // 404 or missing endpoint means standard local notflix without auth
    if (err.status === 404) {
      state.authEnabled = false;
      state.needsSetup = false;
      state.signupEnabled = false;
      state.currentUser = null;
      saveOfflineProfile(false, null);
      return { auth_enabled: false, needs_setup: false, signup_enabled: false, user: null };
    }
    throw err;
  }
}

export function applyServerModeUI() {
  const accountBtn = byId("accountBtn");
  if (!state.authEnabled) {
    accountBtn?.classList.add("hidden");
    return;
  }

  // Hide local updater in server mode and reuse its slot for account pill
  byId("updateBtn")?.classList.add("hidden");

  if (state.currentUser && accountBtn) {
    const { username } = state.currentUser;
    accountBtn.textContent = isAdmin() ? `★ ${username}` : `● ${username}`;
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
    emptyLibraryDesc:
      "Upload a movie or TV show folder to start streaming. Notflix automatically organizes seasons, detects intros, and remembers where you left off.",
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
  authActiveTab = "login";
  setError("authError", errorMessage);
  byId("authGate")?.classList.remove("hidden");
  syncAuthGateForms();
}

function hideAuthGate() {
  setError("authError", "");
  byId("authGate")?.classList.add("hidden");
  clearInputs(AUTH_SECRET_INPUTS);
}

async function submitAuthAction({ btnId, busyLabel, endpoint, payload, onSuccess }) {
  await runBusyWithError(byId(btnId), busyLabel, "authError", async () => {
    const res = await api(endpoint, {
      method: "POST",
      skipAuthRedirect: true,
      body: JSON.stringify(payload),
    });
    state.currentUser = res.user;
    handlingUnauthorized = false;
    saveOfflineProfile(state.authEnabled, state.currentUser);
    await refreshOfflineCache();
    onSuccess?.(res);
    hideAuthGate();
    applyServerModeUI();
    await authCallbacks.onAuthenticated();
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

  await submitAuthAction({
    btnId: "registerSubmitBtn",
    busyLabel: "Creating Account…",
    endpoint: "/api/auth/register",
    payload: { username, password, passcode },
    onSuccess: (res) => showToast(`Account created — welcome, ${res.user.username}!`, "success"),
  });
}

/* ==================== ACCOUNT & ADMIN MODAL ==================== */

function clearSessionUI(errorMessage = "") {
  closeAllModals({ force: true });
  state.currentUser = null;
  state.shows = [];
  applyServerModeUI();
  authCallbacks.onLoggedOut();
  showAuthGate(errorMessage);
}

function renderProfileSummary() {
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
  accountActiveTab = tab === "admin" && isAdmin() ? "admin" : "profile";
  const isProfile = accountActiveTab === "profile";

  setTogglePair("accountTabProfile", "accountTabAdmin", isProfile, "aria-selected");
  byId("accountProfilePane")?.classList.toggle("hidden", !isProfile);
  byId("accountAdminPane")?.classList.toggle("hidden", isProfile);
  if (!isProfile) loadAdminData();
}

async function openAccountModal(initialTab = "profile") {
  if (!state.authEnabled || !state.currentUser) return;
  editingUserId = null;
  confirmDeleteUserId = null;

  // Refresh latest user usage silently
  try {
    await checkAuthStatus();
    applyServerModeUI();
  } catch {
    // Use cached user info
  }
  if (!state.currentUser) {
    showAuthGate("Session expired. Please sign in again.");
    return;
  }

  renderProfileSummary();
  setError("changePasswordError", "");
  clearInputs(CHANGE_PASSWORD_INPUTS);
  byId("accountTabs")?.classList.toggle("hidden", !isAdmin());
  switchAccountTab(initialTab);
  accountModalHandle?.open();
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

  await runBusyWithError(byId("changePasswordBtn"), "Updating…", "changePasswordError", async () => {
    await api("/api/auth/password", {
      method: "POST",
      body: JSON.stringify({ current_password: currentPassword, new_password: newPassword }),
    });
    clearInputs(CHANGE_PASSWORD_INPUTS);
    showToast("Password updated", "success");
  });
}

async function handleSignOut() {
  await withButtonBusy(byId("signOutBtn"), "Signing Out…", async () => {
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

/* ==================== ADMIN PANEL ==================== */

function renderAdminSettings(settings) {
  adminSettingsCache = settings;
  const diskInfo = byId("adminDiskInfo");
  if (diskInfo) {
    const avail = formatBytes(settings.available_disk_bytes || 0);
    const minFree = formatBytes(settings.min_free_bytes || 0);
    diskInfo.textContent = `Available disk: ${avail} (min free reserve: ${minFree})`;
  }
  const toggle = byId("adminSignupEnabledToggle");
  if (toggle) toggle.checked = Boolean(settings.signup_enabled);

  const statusPill = byId("adminPasscodeStatus");
  if (statusPill) {
    statusPill.textContent = settings.has_signup_passcode ? "Passcode configured" : "No passcode set";
    statusPill.classList.toggle("pill-accent", !settings.has_signup_passcode);
  }

  const defaultQuotaGb = bytesToGbInput(settings.default_quota_bytes);
  const defaultQuotaInput = byId("adminDefaultQuotaInput");
  if (defaultQuotaInput) defaultQuotaInput.value = defaultQuotaGb;

  const newQuotaInput = byId("adminNewQuota");
  if (newQuotaInput && !newQuotaInput.value) newQuotaInput.value = defaultQuotaGb;
}

function renderAdminUserEditRow(user, isSelf) {
  const field = (label, control) =>
    el("label", { className: "field admin-inline-field" }, el("span", null, label), control);

  const roleSelect = el(
    "select",
    {
      className: "select-control",
      disabled: isSelf,
      dataset: { editField: "role" },
      "aria-label": "Role",
    },
    el("option", { value: "user", selected: user.role !== "admin" }, "Member"),
    el("option", { value: "admin", selected: user.role === "admin" }, "Admin")
  );
  const quotaInput = el("input", {
    type: "number",
    min: "0",
    step: "0.5",
    value: bytesToGbInput(user.quota_bytes),
    placeholder: "0 = Unlimited",
    dataset: { editField: "quota" },
  });
  const passInput = el("input", {
    type: "password",
    placeholder: "New password (optional)",
    autocomplete: "new-password",
    dataset: { editField: "pass" },
  });

  return el(
    "div",
    { className: "admin-user-edit-row" },
    field("Role", roleSelect),
    field("Quota (GB, 0 = ∞)", quotaInput),
    field("Reset Password", passInput),
    el(
      "button",
      { className: "btn btn-primary btn-xs", type: "button", dataset: { saveUser: user.id } },
      "Save"
    )
  );
}

function renderAdminUsers() {
  const listEl = byId("adminUsersList");
  if (!listEl) return;

  if (!adminUsersCache.length) {
    listEl.replaceChildren(el("div", { className: "muted small" }, "No users found."));
    return;
  }

  const frag = document.createDocumentFragment();
  for (const user of adminUsersCache) {
    const isSelf = state.currentUser && user.id === state.currentUser.id;
    const isEditing = editingUserId === user.id;
    const isConfirming = confirmDeleteUserId === user.id;
    const quotaText = user.quota_bytes > 0 ? formatBytes(user.quota_bytes) : "Unlimited";
    const usageLabel = `${formatBytes(user.storage_used_bytes || 0)} / ${quotaText}`;

    frag.appendChild(
      el(
        "div",
        { className: "admin-user-row" },
        el(
          "div",
          { className: "admin-user-main" },
          el(
            "div",
            { className: "admin-user-info" },
            el(
              "div",
              { className: "admin-user-name-row" },
              el("strong", null, user.username),
              isSelf ? el("span", { className: "muted small" }, "(you)") : null,
              el(
                "span",
                { className: user.role === "admin" ? "pill pill-accent" : "pill" },
                user.role === "admin" ? "Admin" : "Member"
              )
            ),
            el("div", { className: "muted small" }, `Storage: ${usageLabel}`)
          ),
          el(
            "div",
            { className: "admin-user-actions" },
            el(
              "button",
              { className: "btn btn-secondary btn-xs", type: "button", dataset: { editUser: user.id } },
              isEditing ? "Cancel" : "Edit"
            ),
            !isSelf
              ? el(
                  "button",
                  {
                    className: isConfirming ? "btn btn-primary btn-xs" : "btn btn-danger btn-xs",
                    type: "button",
                    dataset: { deleteUser: user.id },
                  },
                  isConfirming ? "Confirm Delete" : "Delete"
                )
              : null
          )
        ),
        isEditing ? renderAdminUserEditRow(user, isSelf) : null
      )
    );
  }

  listEl.replaceChildren(frag);
}

async function loadAdminData() {
  setError("adminSettingsError", "");
  setError("adminUsersError", "");

  try {
    const [settingsRes, usersRes] = await Promise.all([
      api("/api/admin/settings"),
      api("/api/admin/users"),
    ]);
    renderAdminSettings(settingsRes);
    adminUsersCache = usersRes.users || [];
    renderAdminUsers();
  } catch (err) {
    if (err.status === 401) return;
    setError("adminUsersError", `Failed to load admin data: ${err.message}`);
  }
}

async function handleSaveAdminSettings() {
  const payload = {
    signup_enabled: Boolean(byId("adminSignupEnabledToggle").checked),
    default_quota_bytes: gbInputToBytes(byId("adminDefaultQuotaInput").value),
  };
  const passcode = byId("adminPasscodeInput").value.trim();
  if (passcode) payload.signup_passcode = passcode;

  await runBusyWithError(byId("adminSaveSettingsBtn"), "Saving…", "adminSettingsError", async () => {
    const res = await api("/api/admin/settings", { method: "PUT", body: JSON.stringify(payload) });
    state.signupEnabled = Boolean(res.signup_enabled);
    clearInputs(["adminPasscodeInput"]);
    renderAdminSettings(res);
    showToast("Server settings updated", "success");
  });
}

async function handleAdminAddUser(ev) {
  ev.preventDefault();
  const username = byId("adminNewUsername").value.trim();
  const password = byId("adminNewPassword").value;
  const role = byId("adminNewRole").value === "admin" ? "admin" : "user";
  const quotaBytes = gbInputToBytes(byId("adminNewQuota").value);

  if (!username || password.length < 6) {
    setError("adminUsersError", "Enter a username and a password (at least 6 characters).");
    return;
  }

  await runBusyWithError(byId("adminAddUserBtn"), "Creating…", "adminUsersError", async () => {
    await api("/api/admin/users", {
      method: "POST",
      body: JSON.stringify({ username, password, role, quota_bytes: quotaBytes }),
    });
    clearInputs(["adminNewUsername", "adminNewPassword"]);
    byId("adminNewRole").value = "user";
    if (adminSettingsCache) {
      byId("adminNewQuota").value = bytesToGbInput(adminSettingsCache.default_quota_bytes);
    }
    showToast(`Created user "${username}"`, "success");
    await loadAdminData();
  });
}

async function saveEditedUser(saveBtn) {
  const uid = saveBtn.dataset.saveUser;
  const row = saveBtn.closest(".admin-user-row");
  const roleEl = row?.querySelector('[data-edit-field="role"]');
  const quotaEl = row?.querySelector('[data-edit-field="quota"]');
  const passEl = row?.querySelector('[data-edit-field="pass"]');

  const payload = {
    role: roleEl?.value === "admin" ? "admin" : "user",
    quota_bytes: gbInputToBytes(quotaEl?.value),
  };
  const newPass = passEl?.value || "";
  if (newPass) {
    if (newPass.length < 6) {
      setError("adminUsersError", "Reset password must be at least 6 characters.");
      return;
    }
    payload.password = newPass;
  }

  await runBusyWithError(saveBtn, "Saving…", "adminUsersError", async () => {
    await api(`/api/admin/users/${encodePath(uid)}`, {
      method: "PATCH",
      body: JSON.stringify(payload),
    });
    editingUserId = null;
    showToast("User updated", "success");
    await loadAdminData();
    if (state.currentUser?.id === uid) {
      await checkAuthStatus();
      renderProfileSummary();
    }
  });
}

async function deleteUser(delBtn) {
  const uid = delBtn.dataset.deleteUser;
  if (confirmDeleteUserId !== uid) {
    confirmDeleteUserId = uid;
    editingUserId = null;
    renderAdminUsers();
    return;
  }

  await runBusyWithError(delBtn, "Deleting…", "adminUsersError", async () => {
    await api(`/api/admin/users/${encodePath(uid)}`, { method: "DELETE" });
    confirmDeleteUserId = null;
    showToast("User deleted");
    await loadAdminData();
  });
}

async function handleAdminUsersListClick(ev) {
  setError("adminUsersError", "");

  const editBtn = ev.target.closest("[data-edit-user]");
  if (editBtn) {
    const uid = editBtn.dataset.editUser;
    confirmDeleteUserId = null;
    editingUserId = editingUserId === uid ? null : uid;
    renderAdminUsers();
    return;
  }

  const saveBtn = ev.target.closest("[data-save-user]");
  if (saveBtn) {
    await saveEditedUser(saveBtn);
    return;
  }

  const delBtn = ev.target.closest("[data-delete-user]");
  if (delBtn) {
    await deleteUser(delBtn);
  }
}

export function initAuth(hooks = {}) {
  authCallbacks = { ...authCallbacks, ...hooks };

  accountModalHandle = registerModal({
    backdropId: "accountModalBackdrop",
    closeIds: ["closeAccountModalBtn"],
    onClose: () => {
      editingUserId = null;
      confirmDeleteUserId = null;
    },
  });

  setUnauthorizedHandler(() => {
    if (!state.authEnabled || handlingUnauthorized) return;
    handlingUnauthorized = true;
    clearSessionUI("Session expired. Please sign in again.");
  });

  byId("accountBtn")?.addEventListener("click", () => openAccountModal("profile"));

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

  byId("accountTabProfile")?.addEventListener("click", () => switchAccountTab("profile"));
  byId("accountTabAdmin")?.addEventListener("click", () => switchAccountTab("admin"));
  byId("changePasswordForm")?.addEventListener("submit", handleChangePassword);
  byId("signOutBtn")?.addEventListener("click", handleSignOut);

  byId("adminSaveSettingsBtn")?.addEventListener("click", handleSaveAdminSettings);
  byId("adminAddUserForm")?.addEventListener("submit", handleAdminAddUser);
  byId("adminUsersList")?.addEventListener("click", handleAdminUsersListClick);
}
