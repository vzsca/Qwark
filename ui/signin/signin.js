const $ = id => document.getElementById(id);
let twoFactorRequired = false;

function destinationAfterAuth() {
  const requested = new URLSearchParams(location.search).get("next");
  if (!requested || !requested.startsWith("/")) return "/dashboard";

  try {
    const target = new URL(requested, location.origin);
    if (target.origin !== location.origin || target.pathname === "/signin") {
      return "/dashboard";
    }
    return target.pathname + target.search + target.hash;
  } catch {
    return "/dashboard";
  }
}

async function init() {
  try {
    const response = await fetch("/v1/auth/status", { credentials: "same-origin" });
    if (!response.ok) throw Error("Qwark Core authentication is unavailable.");

    const status = await response.json();
    if (!status.setup_required) {
      const session = await fetch("/v1/auth/me", { credentials: "same-origin" });
      if (session.ok) {
        location.replace(destinationAfterAuth());
        return;
      }
    }

    const setup = status.setup_required;
    $("auth-title").textContent = setup ? "Create your Qwark account" : "Welcome back";
    $("auth-description").textContent = setup
      ? "Create the local owner account for this installation."
      : "Sign in to your local Qwark owner account.";
    $("auth-display-group").classList.toggle("hidden", !setup);
    $("auth-confirm-group").classList.toggle("hidden", !setup);
    $("auth-display-name").required = setup;
    $("auth-confirm-password").required = setup;
    $("auth-password").autocomplete = setup ? "new-password" : "current-password";
    $("auth-footnote").textContent = setup
      ? "One local owner account. No email or cloud account required."
      : "Your session is stored in a secure, HttpOnly local cookie.";
  } catch (error) {
    $("auth-error").textContent = error.message;
  }
}

$("auth-form").addEventListener("submit", async event => {
  event.preventDefault();
  $("auth-error").textContent = "";

  const setup = !$("auth-confirm-group").classList.contains("hidden");
  const username = $("auth-username").value.trim();
  const password = $("auth-password").value;
  if (setup && password !== $("auth-confirm-password").value) {
    $("auth-error").textContent = "Passwords do not match.";
    return;
  }

  const button = $("auth-submit");
  button.disabled = true;
  try {
    const payload = {
      username,
      password,
      ...(setup ? { display_name: $("auth-display-name").value.trim() } : {}),
    };
    if (twoFactorRequired) {
      payload.two_factor_code = $("auth-two-factor-code").value.trim();
    }

    const response = await fetch(setup ? "/v1/auth/register" : "/v1/auth/login", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      credentials: "same-origin",
      body: JSON.stringify(payload),
    });

    if (!response.ok) {
      let data = {};
      try { data = await response.json(); } catch {}
      if (data.code === "two_factor_required") {
        twoFactorRequired = true;
        $("auth-two-factor-group").classList.remove("hidden");
        $("auth-two-factor-code").required = true;
        $("auth-two-factor-code").focus();
        button.textContent = "Verify and sign in";
        $("auth-footnote").textContent =
          "Enter the code from your authenticator app, or use one of your recovery codes.";
        return;
      }
      if (data.code === "invalid_two_factor") {
        throw Error("The authenticator or recovery code is invalid.");
      }
      throw Error(
        response.status === 429
          ? "Too many attempts. Wait five minutes before trying again."
          : response.status === 401
            ? "Username or password is incorrect."
            : response.status === 409
              ? "Account setup state changed. Reload this page."
              : "Authentication failed. Check your details."
      );
    }

    location.replace(destinationAfterAuth());
  } catch (error) {
    $("auth-error").textContent = error.message;
  } finally {
    button.disabled = false;
  }
});

init();
