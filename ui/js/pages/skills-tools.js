// Skills & tools: components installed in Qwark (GET /v1/components).
import { $, state, on } from "../core.js";
import { loadComponents } from "../system.js";

let off = null;

function render() {
  for (const [kind, id, title, description] of [
    ["tool", "tools-list", "No tools installed", "Install a component with kind tool to see it here."],
    ["skill", "skills-list", "No skills installed", "Install a component with kind skill to see it here."],
  ]) {
    const root = $(id); if (!root) return;
    root.replaceChildren();
    const items = state.components.filter(c => String(c.kind).toLowerCase() === kind);
    if (!items.length) {
      const card = document.createElement("div"); card.className = "empty-state compact";
      const icon = document.createElement("div"); icon.className = "empty-icon"; icon.textContent = kind === "tool" ? "⌘" : "✳";
      const h = document.createElement("h2"); h.textContent = title;
      const p = document.createElement("p"); p.textContent = description;
      card.append(icon, h, p); root.append(card); continue;
    }
    for (const c of items) {
      const card = document.createElement("article"); card.className = "component-card";
      const h = document.createElement("strong"); h.textContent = c.name;
      const p = document.createElement("p"); p.textContent = c.description || "No description provided.";
      const meta = document.createElement("div"); meta.className = "component-meta";
      const v = document.createElement("span"); v.textContent = "v" + c.version;
      const runtime = document.createElement("span"); runtime.textContent = String(c.runtime || "").replaceAll("_", " ");
      meta.append(v, runtime); card.append(h, p, meta); root.append(card);
    }
  }
}

export async function mount() {
  off = on("components-updated", render);
  render();
  loadComponents().catch(() => {});
}
export function unmount() { off?.(); off = null; }