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

  try { await loadTwoFactor(); }
  catch (error) { $("two-factor-message").textContent = "Could not load 2FA status: " + error.message; }
}