// Core, runtime, host resources and installed components; polled every 10 seconds.
import { state, api, emit } from "./core.js";
import { loadModels, createModelActions } from "./model-control.js";

export async function loadHealth() {
  const results = await Promise.allSettled([api("/health"), api("/v1/runtimes"), api("/v1/inference/containers"), api("/v1/host/resources")]);
  const coreOk = results[0].status === "fulfilled";
  let runtime = "Unavailable";
  if (results[1].status === "fulfilled") {
    const runtimes = await results[1].value.json();
    const ok = runtimes.filter(r => r.health === "available");
    runtime = ok.length ? ok.map(r => String(r.kind).toUpperCase()).join(", ") : "No runtime";
  }
  state.containers = results[2].status === "fulfilled" ? await results[2].value.json() : [];
  const host = results[3].status === "fulfilled" ? await results[3].value.json() : null;
  const runtimeOk = runtime !== "Unavailable" && runtime !== "No runtime";
  state.health = { coreOk, runtime, runtimeOk, host, label: coreOk ? (runtimeOk ? "Healthy" : "Degraded") : "Offline" };
  emit("health-updated"); emit("models-updated");
}

export async function loadComponents() {
  state.components = await (await api("/v1/components")).json();
  emit("components-updated");
}

export async function loadSystem() { await Promise.allSettled([loadHealth(), loadComponents()]); }

export const modelActions = createModelActions(async () => { await loadModels().catch(() => {}); await loadHealth().catch(() => {}); });

export function startPolling() {
  stopPolling();
  state.healthTimer = setInterval(() => loadSystem().catch(() => {}), 10000);
}
export function stopPolling() { if (state.healthTimer) { clearInterval(state.healthTimer); state.healthTimer = null; } }