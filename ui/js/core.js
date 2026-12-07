// Shared state, DOM helpers, API client and a tiny event bus.
export const $ = id => document.getElementById(id);

export const state = {
  csrf: null, username: null, displayName: null, identity: null,
  conversations: [], models: [], components: [], containers: [],
  modelContainers: {}, selectedModel: null, busy: false,
  health: { coreOk: false, runtime: "Checking…", host: null },
  pendingAction: null, healthTimer: null,
};

const listeners = new Map();
export function on(event, handler) {
  if (!listeners.has(event)) listeners.set(event, new Set());
  listeners.get(event).add(handler);
  return () => listeners.get(event)?.delete(handler);
}
export function emit(event, detail) {
  for (const handler of [...(listeners.get(event) || [])]) {
    try { handler(detail); } catch (error) { console.error(error); }
  }
}

let noticeTimer = null;
export function notice(message, visible = true) {
  const el = $("notice");
  el.textContent = message;
  el.classList.toggle("hidden", !visible);
  clearTimeout(noticeTimer);
  if (visible) noticeTimer = setTimeout(() => el.classList.add("hidden"), 9000);
}

export function setTitle(text) { $("view-title").textContent = text; }

export function bytes(n) {
  if (!Number.isFinite(Number(n)) || Number(n) < 0) return "—";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = Number(n), i = 0;
  while (value >= 1024 && i < units.length - 1) { value /= 1024; i++; }
  return (i ? value.toFixed(1) : value.toFixed(0)) + " " + units[i];
}

export async function api(path, options = {}) {
  const method = (options.method || "GET").toUpperCase();
  const headers = new Headers(options.headers || {});
  if (!["GET", "HEAD", "OPTIONS"].includes(method) && state.csrf) headers.set("X-QWARK-CSRF", state.csrf);
  if (options.body && !(options.body instanceof FormData) && !headers.has("Content-Type")) headers.set("Content-Type", "application/json");
  const response = await fetch(path, { ...options, method, headers, credentials: "same-origin" });
  if (response.status === 401 && !path.startsWith("/v1/auth/")) {
    emit("session-expired");
    throw Error("Session expired");
  }
  if (!response.ok) {
    let detail = response.statusText || "Request failed";
    try { const data = await response.json(); detail = data.message || data.error || detail; } catch {}
    throw Error(detail + " (HTTP " + response.status + ")");
  }
  return response;
}

export async function postJson(path, body) {
  const response = await api(path, { method: "POST", body: body === undefined ? undefined : JSON.stringify(body) });
  return response.json().catch(() => ({}));
}