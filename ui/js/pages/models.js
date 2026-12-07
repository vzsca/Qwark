// Models: import GGUF files, turn models on/off.
import { $, state, api, on, bytes, notice } from "../core.js";
import { containerOf, modelState, selectModel, loadModels } from "../model-control.js";
import { modelActions } from "../system.js";

const offs = [];
const el = (tag, cls, text) => { const e = document.createElement(tag); if (cls) e.className = cls; if (text !== undefined) e.textContent = text; return e; };

function render() {
  const root = $("models-list"); if (!root) return;
  root.replaceChildren();
  if (!state.models.length) {
    const empty = el("div", "empty-state compact");
    empty.append(el("div", "empty-icon", "◈"), el("h2", "", "No models imported"), el("p", "", "Import a GGUF file to make it available for local inference."));
    root.append(empty);
  }
  for (const model of state.models) {
    const st = modelState(model), running = st.key === "on", selected = model.id === state.selectedModel;
    const card = el("article", "model-card");
    const head = el("div", "model-card-head"), title = el("div", "model-card-title");
    title.append(el("strong", "", model.name), el("span", "", String(model.format || "GGUF").toUpperCase() + " · " + bytes(model.size_bytes)));
    head.append(el("div", "model-card-icon", "◈"), title);
    const status = el("div", "model-card-status");
    status.append(el("span", "status-dot " + st.tone), el("span", "", selected ? st.label + " · selected" : st.label));
    const meta = el("p", "model-card-meta", "SHA-256 " + (model.sha256 ? model.sha256.slice(0, 16) + "…" : "not available"));
    const actions = el("div", "model-card-actions");
    const pick = el("button", "secondary-button", selected ? "Selected" : "Select"); pick.disabled = selected;
    pick.addEventListener("click", () => selectModel(model.id));
    const run = el("button", running ? "secondary-button" : "primary", running ? "Turn off" : "Turn on"); run.disabled = state.busy;
    run.addEventListener("click", () => { selectModel(model.id); modelActions.toggle().catch(e => notice(e.message)); });
    actions.append(pick, run); card.append(head, status, meta, actions); root.append(card);
  }
}

async function importModel(event) {
  event.preventDefault();
  const input = $("model-file"), file = input.files[0], status = $("model-import-status"), submit = $("model-import-submit");
  if (!file) return;
  if (!/\.gguf$/i.test(file.name)) { status.textContent = "Only .gguf files are supported."; return; }
  const form = new FormData(); form.append("name", file.name.replace(/\.gguf$/i, "").slice(0, 256)); form.append("file", file, file.name);
  submit.disabled = true; status.textContent = "Importing " + file.name + " (" + bytes(file.size) + ")… this can take a while.";
  try {
    const model = await (await api("/v1/models/import", { method: "POST", body: form })).json();
    status.textContent = "Imported " + model.name + "."; input.value = ""; $("model-file-label").textContent = "Choose GGUF file";
    await loadModels(); selectModel(model.id);
  } catch (error) { status.textContent = "Import failed: " + error.message; }
  finally { submit.disabled = false; }
}

export async function mount() {
  offs.push(on("models-updated", render));
  $("model-import-form").addEventListener("submit", importModel);
  $("model-file").addEventListener("change", () => { const f = $("model-file").files[0]; $("model-file-label").textContent = f ? f.name : "Choose GGUF file"; });
  $("refresh-models").addEventListener("click", () => loadModels().catch(e => notice(e.message)));
  render();
}
export function unmount() { while (offs.length) offs.pop()(); }