// Local owner account: first-run registration, sign in, sign out.
import { $, state, api, emit } from "./core.js";

export function clearSession() { state.csrf = null; state.username = null; state.displayName = null; }

function showLogin(message = "") { $("app").classList.add("hidden"); $("unlock").classList.remove("hidden"); $("auth-error").textContent = message; }
export function showApp() { $("unlock").classList.add("hidden"); $("app").classList.remove("hidden"); }

function setAuthMode(setup) {
  $("auth-title").textContent = setup ? "Create your Qwark account" : "Welcome back";
  $("auth-description").textContent = setup ? "Create the local owner account for this Qwark installation. Your credentials stay on this device." : "Sign in to your local Qwark owner account.";
  $("auth-display-group").classList.toggle("hidden", !setup); $("auth-display-name").required = setup;
  $("auth-confirm-group").classList.toggle("hidden", !setup); $("auth-confirm-password").required = setup;
  $("auth-password").autocomplete = setup ? "new-password" : "current-password";
  $("auth-confirm-password").value = ""; $("auth-error").textContent = "";
  $("auth-submit").textContent = setup ? "Create account" : "Sign in";
  $("auth-footnote").textContent = setup ? "One local owner account. No email or cloud account required." : "Your session is stored in a secure, HttpOnly local cookie.";
  showLogin();
}

async function authMe() {
  const response = await fetch("/v1/auth/me", { credentials: "same-origin" });
  if (!response.ok) throw Error("No active session");
  const identity = await response.json();
  state.csrf = identity.csrf_token; state.username = identity.username; state.displayName = identity.display_name;
  state.identity = identity; emit("identity", identity);
}

export function initAuth(onAuthenticated) {
  async function authInit() {
    clearSession();
    try {
      const response = await fetch("/v1/auth/status", { credentials: "same-origin" });
      if (!response.ok) throw Error("Qwark Core authentication is unavailable.");
      const status = await response.json();
      if (status.setup_required) { setAuthMode(true); return; }
      try { await authMe(); await onAuthenticated(); } catch { setAuthMode(false); }
    } catch (error) { setAuthMode(false); $("auth-error").textContent = error.message; }
  }

  $("auth-form").addEventListener("submit", async event => {
    event.preventDefault(); $("auth-error").textContent = "";
    const setup = $("auth-confirm-group").classList.contains("hidden") === false;
    const username = $("auth-username").value.trim(), password = $("auth-password").value;
    if (setup && password !== $("auth-confirm-password").value) { $("auth-error").textContent = "Passwords do not match."; return; }
    const payload = { username, password }; if (setup) payload.display_name = $("auth-display-name").value.trim();
    const submit = $("auth-submit"); submit.disabled = true;
    try {
      const response = await fetch(setup ? "/v1/auth/register" : "/v1/auth/login", { method: "POST", credentials: "same-origin", headers: { "Content-Type": "application/json" }, body: JSON.stringify(payload) });
      if (response.status === 409 && setup) { setAuthMode(false); throw Error("A local account was created in another tab. Sign in with that account."); }
      if (!response.ok) {
        const message = response.status === 429 ? "Too many attempts. Wait five minutes before trying again."
          : response.status === 409 ? "No local account is configured."
          : response.status === 401 ? "Username or password is incorrect."
          : response.status === 400 ? "Check the username, display name and password requirements." : "Authentication failed.";
        throw Error(message);
      }
      $("auth-password").value = ""; $("auth-confirm-password").value = "";
      await authMe(); await onAuthenticated();
    } catch (error) { $("auth-error").textContent = error.message; }
    finally { submit.disabled = false; }
  });

  return {
    start: authInit,
    async signOut() { try { await api("/v1/auth/logout", { method: "POST" }); } catch {} clearSession(); await authInit(); },
    expired() { clearSession(); showLogin("Your local session expired. Sign in again."); },
  };
}