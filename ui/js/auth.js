// Authentication guard for the protected workspace. Sign-in is a separate document.
import { api, state } from "./core.js";

export function clearSession() {
  state.csrf = null;
  state.username = null;
  state.displayName = null;
  state.identity = null;
}

export function showApp() {
  document.getElementById("app")?.classList.remove("hidden");
}

export function initAuth(onAuthenticated) {
  async function start() {
    clearSession();

    let identity;
    try {
      const status = await fetch("/v1/auth/status", { credentials: "same-origin" });
      if (!status.ok) throw Error("Qwark Core authentication is unavailable.");

      const info = await status.json();
      if (info.setup_required) {
        location.replace("/signin");
        return;
      }

      const response = await fetch("/v1/auth/me", { credentials: "same-origin" });
      if (!response.ok) {
        location.replace("/signin");
        return;
      }
      identity = await response.json();
    } catch {
      location.replace("/signin");
      return;
    }

    state.csrf = identity.csrf_token;
    state.username = identity.username;
    state.displayName = identity.display_name;
    state.identity = identity;

    // Page initialization errors are not authentication failures. Let the
    // caller display them without sending an already authenticated user away.
    await onAuthenticated();
  }

  return {
    start,
    async signOut() {
      try {
        await api("/v1/auth/logout", { method: "POST" });
      } finally {
        clearSession();
        location.replace("/signin");
      }
    },
    expired() {
      clearSession();
      location.replace("/signin");
    },
  };
}
