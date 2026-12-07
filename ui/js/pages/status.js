// Qwark Health: Core, runtime, inference and host resources.
import { $, state, on, bytes } from "../core.js";
import { loadHealth } from "../system.js";
import { modelState, selectedModel } from "../model-control.js";

const offs = [];

function render() {
  const h = state.health, set = (id, v) => { const el = $(id); if (el) el.textContent = v; };
  set("h-core", h.coreOk ? "Online" : "Offline");
  set("h-runtime", h.runtime);
  const model = selectedModel();
  set("h-inference", model ? modelState(model).label + " · " + model.name : "No model");
  if (h.host) {
    set("h-cpu", h.host.cpu_logical_threads + " threads" + (h.host.cpu_physical_cores ? " · " + h.host.cpu_physical_cores + " cores" : ""));
    set("h-memory", bytes(h.host.memory_used_bytes) + " / " + bytes(h.host.memory_total_bytes));
    const disk = (h.host.disks || []).slice().sort((x, y) => y.available_bytes - x.available_bytes)[0];
    set("h-storage", disk ? bytes(disk.available_bytes) + " free of " + bytes(disk.total_bytes) : "—");
  }
}

export async function mount() {
  offs.push(on("health-updated", render), on("models-updated", render));
  render();
  loadHealth().catch(() => {});
}
export function unmount() { while (offs.length) offs.pop()(); }