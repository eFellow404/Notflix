// Admin panel UI & API handlers (settings, user list, edit/delete/create users).

import {
  api,
  byId,
  clearInputs,
  el,
  encodePath,
  formatBytes,
  runBusyWithError,
  setError,
  showToast,
} from "./utils.js";
import { state } from "./state.js";

const BYTES_PER_GB = 1024 * 1024 * 1024;

let adminHooks = {
  checkAuthStatus: async () => {},
  onProfileUpdated: () => {},
};

let adminUsersCache = [];
let adminSettingsCache = null;
let editingUserId = null;
let confirmDeleteUserId = null;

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

export function resetAdminUiState() {
  editingUserId = null;
  confirmDeleteUserId = null;
}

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
    statusPill.textContent = settings.has_signup_passcode
      ? "Passcode configured"
      : "No passcode set";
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
    el("option", { value: "admin", selected: user.role === "admin" }, "Admin"),
  );
  const quotaInput = el("input", {
    type: "number",
    min: "0",
    step: "0.5",
    value: bytesToGbInput(user.quota_bytes),
    placeholder: "0 = Unlimited",
    dataset: { editField: "quota" },
  });
  const e2eeOn = Boolean(state.e2eeEnabled);
  const passInput = e2eeOn
    ? null
    : el("input", {
        type: "password",
        placeholder: "New password (optional)",
        autocomplete: "new-password",
        dataset: { editField: "pass" },
      });

  return el(
    "div",
    { className: e2eeOn ? "admin-user-edit-row is-e2ee" : "admin-user-edit-row" },
    field("Role", roleSelect),
    field("Quota (GB, 0 = ∞)", quotaInput),
    passInput ? field("Reset Password", passInput) : null,
    el(
      "button",
      { className: "btn btn-primary btn-xs", type: "button", dataset: { saveUser: user.id } },
      "Save",
    ),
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
                user.role === "admin" ? "Admin" : "Member",
              ),
            ),
            el("div", { className: "muted small" }, `Storage: ${usageLabel}`),
          ),
          el(
            "div",
            { className: "admin-user-actions" },
            el(
              "button",
              {
                className: "btn btn-secondary btn-xs",
                type: "button",
                dataset: { editUser: user.id },
              },
              isEditing ? "Cancel" : "Edit",
            ),
            !isSelf
              ? el(
                  "button",
                  {
                    className: isConfirming ? "btn btn-primary btn-xs" : "btn btn-danger btn-xs",
                    type: "button",
                    dataset: { deleteUser: user.id },
                  },
                  isConfirming ? "Confirm Delete" : "Delete",
                )
              : null,
          ),
        ),
        isEditing ? renderAdminUserEditRow(user, isSelf) : null,
      ),
    );
  }

  listEl.replaceChildren(frag);
}

export async function loadAdminData() {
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

  await runBusyWithError(
    byId("adminSaveSettingsBtn"),
    "Saving…",
    "adminSettingsError",
    async () => {
      const res = await api("/api/admin/settings", {
        method: "PUT",
        body: JSON.stringify(payload),
      });
      state.signupEnabled = Boolean(res.signup_enabled);
      clearInputs(["adminPasscodeInput"]);
      renderAdminSettings(res);
      showToast("Server settings updated", "success");
    },
  );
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
  const newPass = state.e2eeEnabled ? "" : passEl?.value || "";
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
      await adminHooks.checkAuthStatus();
      adminHooks.onProfileUpdated();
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

export function initAdminPanel(hooks = {}) {
  adminHooks = { ...adminHooks, ...hooks };
  byId("adminSaveSettingsBtn")?.addEventListener("click", handleSaveAdminSettings);
  byId("adminAddUserForm")?.addEventListener("submit", handleAdminAddUser);
  byId("adminUsersList")?.addEventListener("click", handleAdminUsersListClick);
}
