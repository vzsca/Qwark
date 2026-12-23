import {api} from "/assets/js/core.js";

const $ = id => document.getElementById(id);
const formatBytes = value => {
  let size = Number(value) || 0, unit = "B";
  for (const next of ["KB", "MB", "GB", "TB"]) {
    if (size < 1024) break;
    size /= 1024; unit = next;
  }
  return (unit === "B" ? size.toFixed(0) : size.toFixed(1)) + " " + unit;
};
const formatDate = value => new Date(Number(value) * 1000).toLocaleString();

async function loadBackups() {
  const root = $("backup-list");
  try {
    const response = await api("/v1/backups");
    const backups = await response.json();
    root.replaceChildren();
    if (!backups.length) {
      const empty = document.createElement("p");
      empty.className = "muted";
      empty.textContent = "No backups created yet.";
      root.append(empty);
      return;
    }
    for (const backup of backups) {
      const item = document.createElement("div");
      item.className = "backup-item";
      const details = document.createElement("div");
      const title = document.createElement("strong");
      title.textContent = backup.id;
      const meta = document.createElement("p");
      meta.className = "muted";
      meta.textContent = formatDate(backup.created_at_unix) + " · " + formatBytes(backup.size_bytes) + " · " + backup.files + " files";
      details.append(title, meta);
      const verify = document.createElement("button");
      verify.className = "secondary-button";
      verify.type = "button";
      verify.textContent = "Verify";
      verify.addEventListener("click", async () => {
        verify.disabled = true;
        try {
          await api("/v1/backups/" + encodeURIComponent(backup.id) + "/verify", {method:"POST"});
          $("backup-message").textContent = backup.id + " passed its integrity check.";
        } catch (error) {
          $("backup-message").textContent = "Verification failed: " + error.message;
        } finally { verify.disabled = false; }
      });
      item.append(details, verify);
      root.append(item);
    }
  } catch (error) {
    root.textContent = "Could not load backups: " + error.message;
  }
}


function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function actionButton(label, handler) {
  const button = el("button", "secondary-button", label);
  button.type = "button";
  button.addEventListener("click", async () => {
    button.disabled = true;
    try { await handler(); } finally { button.disabled = false; }
  });
  return button;
}

async function loadUsers() {
  const root = $("user-list");
  const users = await (await api("/v1/users")).json();
  root.replaceChildren();
  for (const user of users) {
    const item = el("div", "backup-item");
    const details = el("div");
    details.append(el("strong", "", user.display_name + " (" + user.username + ")"),
      el("p", "muted", user.role + (user.disabled ? " · disabled" : "")));
    item.append(details);
    if (user.role === "member") {
      const actions = el("div", "actions");
      actions.append(
        actionButton(user.disabled ? "Enable" : "Disable", async () => {
          await api("/v1/users/" + encodeURIComponent(user.username) + "/disabled", {method: "POST", body: JSON.stringify({disabled: !user.disabled})});
          await loadUsers();
        }),
        actionButton("Reset password", async () => {
          const password = prompt("New password for " + user.username + " (12+ characters):");
          if (!password) return;
          try {
            await api("/v1/users/" + encodeURIComponent(user.username) + "/password", {method: "POST", body: JSON.stringify({password})});
            $("users-message").textContent = "Password reset; their sessions were signed out.";
          } catch (error) { $("users-message").textContent = "Could not reset password: " + error.message; }
        }),
        actionButton("Delete", async () => {
          if (!confirm("Delete " + user.username + " and all of their conversations and documents?")) return;
          try {
            await api("/v1/users/" + encodeURIComponent(user.username), {method: "DELETE"});
            await loadUsers();
          } catch (error) { $("users-message").textContent = "Could not delete: " + error.message; }
        }));
      item.append(actions);
    }
    root.append(item);
  }
}

async function requestGrant(plugin, permission) {
  const base = "/v1/plugins/" + encodeURIComponent(plugin.manifest.id) + "/permissions/" + encodeURIComponent(permission);
  const approval = await (await api(base + "/requests", {method: "POST"})).json();
  const code = prompt("Approval " + approval.id + " is pending.\nEnter the confirmation code shown in the Qwark terminal to grant '" + permission + "':");
  if (!code) return;
  await api("/v1/approvals/" + encodeURIComponent(approval.id) + "/approve", {method: "POST", body: JSON.stringify({confirmation_code: code.trim()})});
  await api(base + "/execute", {method: "POST", body: JSON.stringify({approval_id: approval.id})});
}

async function loadPlugins() {
  const root = $("plugin-list");
  const plugins = await (await api("/v1/plugins")).json();
  root.replaceChildren();
  const report = error => { $("plugins-message").textContent = error.message; };
  for (const plugin of plugins) {
    const item = el("div", "backup-item");
    const details = el("div");
    const state = plugin.builtin ? "built in" : plugin.enabled ? "enabled" : "disabled";
    details.append(el("strong", "", plugin.manifest.name + " " + plugin.manifest.version),
      el("p", "muted", plugin.manifest.id + " · " + state),
      el("p", "muted", plugin.requested.length
        ? "Permissions: " + plugin.requested.map(p => p + (plugin.granted.includes(p) ? " ✓" : " (not granted)")).join(", ")
        : "Requests no permissions"));
    item.append(details);
    const actions = el("div", "actions");
    if (!plugin.builtin) {
      if (plugin.enabled) {
        for (const permission of plugin.requested.filter(p => !plugin.granted.includes(p))) {
          actions.append(actionButton("Grant " + permission, async () => {
            try { await requestGrant(plugin, permission); await loadPlugins(); } catch (error) { report(error); }
          }));
        }
        for (const permission of plugin.granted) {
          actions.append(actionButton("Revoke " + permission, async () => {
            try {
              await api("/v1/plugins/" + encodeURIComponent(plugin.manifest.id) + "/permissions/" + encodeURIComponent(permission), {method: "DELETE"});
              await loadPlugins();
            } catch (error) { report(error); }
          }));
        }
      }
      actions.append(
        actionButton(plugin.enabled ? "Disable" : "Enable", async () => {
          try {
            await api("/v1/plugins/" + encodeURIComponent(plugin.manifest.id) + "/enabled", {method: "POST", body: JSON.stringify({enabled: !plugin.enabled})});
            await loadPlugins();
          } catch (error) { report(error); }
        }),
        actionButton("Uninstall", async () => {
          if (!confirm("Uninstall " + plugin.manifest.id + "?")) return;
          try {
            await api("/v1/plugins/" + encodeURIComponent(plugin.manifest.id), {method: "DELETE"});
            await loadPlugins();
          } catch (error) { report(error); }
        }));
    }
    item.append(actions);
    root.append(item);
  }
}

async function setupAccountSections() {
  const me = await (await api("/v1/auth/me")).json();
  if (me.role === "member") {
    $("password-section").hidden = false;
    $("pw-change").addEventListener("click", async () => {
      try {
        await api("/v1/auth/password", {method: "POST", body: JSON.stringify({current_password: $("pw-current").value, new_password: $("pw-new").value})});
        location.replace("/signin");
      } catch (error) { $("pw-message").textContent = "Could not change password: " + error.message; }
    });
    return;
  }
  $("users-section").hidden = false;
  $("plugins-section").hidden = false;
  $("new-user-create").addEventListener("click", async () => {
    try {
      await api("/v1/users", {method: "POST", body: JSON.stringify({username: $("new-user-name").value, display_name: $("new-user-display").value, password: $("new-user-password").value})});
      for (const id of ["new-user-name", "new-user-display", "new-user-password"]) $(id).value = "";
      $("users-message").textContent = "Member created.";
      await loadUsers();
    } catch (error) { $("users-message").textContent = "Could not create member: " + error.message; }
  });
  $("plugin-install").addEventListener("click", async () => {
    try {
      await api("/v1/plugins", {method: "POST", body: JSON.stringify({manifest: $("plugin-manifest").value})});
      $("plugin-manifest").value = "";
      $("plugins-message").textContent = "Plugin installed. It has no permissions until you grant them.";
      await loadPlugins();
    } catch (error) { $("plugins-message").textContent = "Could not install: " + error.message; }
  });
  await Promise.all([loadUsers(), loadPlugins()]);
}

async function loadTwoFactor() {
  const response = await api("/v1/auth/2fa/status");
  const {enabled} = await response.json();
  $("two-factor-state").textContent = enabled
    ? "Enabled — sign-ins require your password and an authenticator or recovery code."
    : "Disabled — sign-ins currently use your account password.";
  $("two-factor-setup").hidden = enabled;
  $("two-factor-disable-panel").hidden = !enabled;
}

export async function mount() {
  $("settings-signout")?.addEventListener("click", async () => {
    try { await api("/v1/auth/logout", {method:"POST"}); }
    finally { location.replace("/signin"); }
  });

  $("backup-create").addEventListener("click", async () => {
    const button = $("backup-create");
    button.disabled = true;
    $("backup-message").textContent = "Creating and verifying backup…";
    try {
      const response = await api("/v1/backups", {method:"POST"});
      const backup = await response.json();
      $("backup-message").textContent = "Created " + backup.id + ".";
      await loadBackups();
    } catch (error) {
      $("backup-message").textContent = "Backup failed: " + error.message;
    } finally { button.disabled = false; }
  });
  await loadBackups();

  $("two-factor-setup").addEventListener("click", () => {
    $("two-factor-setup-panel").hidden = false;
    $("two-factor-setup-password").focus();
  });

  $("two-factor-generate").addEventListener("click", async () => {
    try {
      const password = $("two-factor-setup-password").value;
      const response = await api("/v1/auth/2fa/setup", {
        method:"POST", body:JSON.stringify({password})
      });
      const setup = await response.json();
      $("two-factor-secret").textContent = setup.secret;
      $("two-factor-uri").textContent = setup.provisioning_uri;
      $("two-factor-reauth").hidden = true;
      $("two-factor-secret-panel").hidden = false;
      $("two-factor-message").textContent = "Add the secret to your authenticator app, then confirm with its current code.";
    } catch (error) { $("two-factor-message").textContent = "Could not start 2FA setup: " + error.message; }
  });

  $("two-factor-confirm").addEventListener("click", async () => {
    const code = $("two-factor-setup-code").value.trim();
    try {
      const response = await api("/v1/auth/2fa/enable", {method:"POST", body:JSON.stringify({password:$("two-factor-setup-password").value,code})});
      const result = await response.json();
      $("two-factor-recovery-codes").textContent = result.recovery_codes.join("\n");
      $("two-factor-setup-password").value = "";
      $("two-factor-recovery").hidden = false;
      $("two-factor-setup-panel").hidden = true;
      $("two-factor-setup").hidden = true;
      $("two-factor-state").textContent = "Enabled — save your recovery codes now.";
      $("two-factor-disable-panel").hidden = false;
      $("two-factor-message").textContent = "Two-factor authentication is enabled.";
    } catch (error) { $("two-factor-message").textContent = "Could not enable 2FA: " + error.message; }
  });

  $("two-factor-copy").addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText($("two-factor-recovery-codes").textContent);
      $("two-factor-message").textContent = "Recovery codes copied.";
    } catch { $("two-factor-message").textContent = "Clipboard access unavailable. Copy the codes manually."; }
  });

  $("two-factor-disable").addEventListener("click", async () => {
    const password = $("two-factor-password").value;
    const code = $("two-factor-disable-code").value.trim();
    try {
      await api("/v1/auth/2fa/disable", {method:"POST", body:JSON.stringify({password,code})});
      location.replace("/signin");
    } catch (error) { $("two-factor-message").textContent = "Could not disable 2FA: " + error.message; }
  });

  setupAccountSections().catch(error => { $("users-message").textContent = error.message; });
  try { await loadTwoFactor(); }
  catch (error) { $("two-factor-message").textContent = "Could not load 2FA status: " + error.message; }
}