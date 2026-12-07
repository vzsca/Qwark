// Model catalogue and inference lifecycle (turn on / off / change model).
import { state, api, postJson, notice, emit } from "./core.js";
import { requestApproval } from "./approval.js";

export function containerOf(model) { return model ? state.containers.find(c => c.id === state.modelContainers[model.id]) : null; }
const text = c => String(c.state) + " " + String(c.status);
export const isRunning = c => !!c && /running|up/i.test(text(c)) && !/exited|stopped/i.test(text(c));
export const isStarting = c => !!c && /starting|created|restarting/i.test(text(c));
export const selectedModel = () => state.models.find(m => m.id === state.selectedModel) || null;

export function modelState(model) {
  if (state.busy) return { key: "waiting", label: "Waiting", tone: "warn" };
  const c = containerOf(model);
  if (isRunning(c)) return { key: "on", label: "Model on", tone: "" };
  if (isStarting(c)) return { key: "starting", label: "Starting", tone: "warn" };
  return { key: "off", label: "Model off", tone: "idle" };
}

export function selectModel(id) {
  state.selectedModel = id;
  try { localStorage.setItem("qwark.model", id); } catch {}
  emit("models-updated");
}

function ensureSelection() {
  if (state.models.some(m => m.id === state.selectedModel)) return;
  const running = state.models.find(m => isRunning(containerOf(m)));
  let saved = null; try { saved = localStorage.getItem("qwark.model"); } catch {}
  state.selectedModel = (running || state.models.find(m => m.id === saved) || state.models[0] || {}).id || null;
}

export async function loadModels() {
  state.models = await (await api("/v1/models")).json();
  const entries = await Promise.all(state.models.map(async model => {
    try { return [model.id, await (await api("/v1/models/" + encodeURIComponent(model.id) + "/container")).json()]; }
    catch { return [model.id, null]; }
  }));
  state.modelContainers = Object.fromEntries(entries.filter(([, id]) => id));
  ensureSelection();
  emit("models-updated");
}

async function approved(title, requestPath, requestBody, executePath, executeBody) {
  const approval = await postJson(requestPath, requestBody);
  let result = null;
  const done = await requestApproval(approval, title, async () => { result = await postJson(executePath(approval), executeBody(approval)); });
  return done ? (result || {}) : null;
}

async function stopModel(model) {
  const id = state.modelContainers[model.id];
  if (!id) return true;
  return (await approved("Turn off " + model.name, "/v1/inference/containers/" + id + "/stop/requests", undefined,
    () => "/v1/inference/containers/" + id + "/stop/execute", a => ({ approval_id: a.id }))) !== null;
}

async function startModel(model) {
  let id = state.modelContainers[model.id];
  if (!id) {
    const created = await approved("Prepare " + model.name, "/v1/inference/requests", { model_id: model.id },
      a => "/v1/inference/requests/" + a.id + "/execute", () => ({ model_id: model.id }));
    if (!created) return false;
    await loadModels();
    id = state.modelContainers[model.id] || created.container_id;
    if (!id) throw Error("The inference container was not created.");
    state.modelContainers[model.id] = id;
  }
  return (await approved("Turn on " + model.name, "/v1/inference/containers/" + id + "/start/requests", undefined,
    () => "/v1/inference/containers/" + id + "/start/execute", a => ({ approval_id: a.id }))) !== null;
}

async function withBusy(task, refresh) {
  state.busy = true; emit("models-updated"); notice("", false);
  try { await task(); }
  finally { state.busy = false; await refresh(); }
}

// `refresh` reloads models and health; injected to avoid a circular import with system.js.
export function createModelActions(refresh) {
  return {
    toggle: async () => {
      const model = selectedModel();
      if (!model || state.busy) return;
      await withBusy(async () => { if (isRunning(containerOf(model))) await stopModel(model); else await startModel(model); }, refresh);
    },
    change: async id => {
      const previous = selectedModel();
      if (id === state.selectedModel) return;
      if (!previous || !isRunning(containerOf(previous))) { selectModel(id); return; }
      await withBusy(async () => {
        if (!await stopModel(previous)) return;
        await loadModels(); selectModel(id);
        await startModel(selectedModel());
      }, refresh);
    },
  };
}