// Sidebar: navigation highlight, recent chats (one link per conversation),
// model status button + menu, account menu, collapse.
import { $, state, api, on, notice } from "./core.js";
import { containerOf, isRunning, modelState, selectedModel } from "./model-control.js";
import { modelActions } from "./system.js";
import { isNavigationItemActive } from "./navigation-state.mjs";

const pageRoot = $("page");
const activePage = pageRoot?.dataset.page || "chat";
const activeChat = () => pageRoot?.dataset.conversationId || null;

export async function loadConversations() {
  state.conversations = await (await api("/v1/conversations")).json();
  renderConversations();
}

export function renderConversations() {
  const root = $("conversation-list"); root.replaceChildren();
  for (const c of state.conversations) {
    const link = document.createElement("a");
    link.href = "/chat/" + encodeURIComponent(c.id);
    link.className = "conversation-item" + (activePage === "chat" && c.id === activeChat() ? " active" : "");
    link.textContent = c.title; link.title = c.title;
    root.append(link);
  }
}

function renderNav() {
  document.querySelectorAll("a.nav-item[data-link]").forEach(a => {
    const isNew = a.id === "new-chat";
    a.classList.toggle("active", isNavigationItemActive({
      link: a.dataset.link,
      page: activePage,
      isNewChat: isNew,
      conversationId: activeChat(),
    }));
  });
}

function renderHealthPill() {
  const h = state.health;
  $("core-dot").className = "status-dot " + (h.coreOk ? (h.runtimeOk ? "" : "warn") : "bad");
  $("core-health").textContent = h.label || "…";
}

function renderModelControls() {
  const model = selectedModel(), st = model ? modelState(model) : { key: "off", label: "Model off", tone: "idle" };
  const name = model ? model.name : "No model imported";
  $("model-status-label").textContent = st.label; $("model-status-name").textContent = name;
  $("model-dot").className = "status-dot " + st.tone; $("popover-dot").className = "status-dot " + st.tone;
  $("popover-state-label").textContent = st.label; $("popover-model-name").textContent = name;
  const toggle = $("model-toggle");
  toggle.textContent = st.key === "on" ? "Turn off" : st.key === "waiting" || st.key === "starting" ? "Please wait…" : "Turn on";
  toggle.disabled = !model || state.busy || st.key === "starting";
  toggle.className = st.key === "on" ? "secondary-button wide" : "primary wide";
  const list = $("popover-models"); list.replaceChildren();
  for (const m of state.models) {
    const b = document.createElement("button"); b.type = "button";
    b.className = "popover-model" + (m.id === state.selectedModel ? " active" : "");
    b.setAttribute("role", "menuitemradio"); b.setAttribute("aria-checked", String(m.id === state.selectedModel));
    const n = document.createElement("span"); n.textContent = m.name;
    const c = document.createElement("span"); c.className = "popover-check";
    c.textContent = isRunning(containerOf(m)) ? "● on" : m.id === state.selectedModel ? "✓" : "";
    b.append(n, c);
    b.addEventListener("click", () => { closePopovers(); modelActions.change(m.id).catch(e => notice(e.message)); });
    list.append(b);
  }
  if (!state.models.length) { const e = document.createElement("p"); e.className = "popover-empty"; e.textContent = "No models imported yet."; list.append(e); }
}

function closePopovers() {
  for (const id of ["model-popover", "account-popover"]) $(id).classList.add("hidden");
  $("model-button").setAttribute("aria-expanded", "false"); $("account-menu").setAttribute("aria-expanded", "false");
}
function togglePopover(id, button) {
  const open = $(id).classList.contains("hidden"); closePopovers();
  if (open) { $(id).classList.remove("hidden"); button.setAttribute("aria-expanded", "true"); }
}

export function initSidebar({ onSignOut }) {
  on("conversations-changed", () => loadConversations().catch(e => notice(e.message)));
  on("health-updated", renderHealthPill);
  on("models-updated", renderModelControls);
  const showIdentity = identity => {
    if (!identity) return;
    $("account-name").textContent = identity.display_name; $("account-status").textContent = identity.username;
    $("account-popover-name").textContent = identity.display_name; $("account-popover-user").textContent = "@" + identity.username;
    $("account-avatar").textContent = (identity.display_name || "Q").trim().charAt(0).toUpperCase() || "Q";
  };
  on("identity", showIdentity); showIdentity(state.identity);

  $("model-button").addEventListener("click", e => { e.stopPropagation(); togglePopover("model-popover", $("model-button")); });
  $("account-menu").addEventListener("click", e => { e.stopPropagation(); togglePopover("account-popover", $("account-menu")); });
  document.querySelectorAll(".popover").forEach(p => p.addEventListener("click", e => e.stopPropagation()));
  document.addEventListener("click", closePopovers);
  document.addEventListener("keydown", e => { if (e.key === "Escape") closePopovers(); });
  $("model-toggle").addEventListener("click", () => { closePopovers(); modelActions.toggle().catch(e => notice(e.message)); });
  $("popover-manage").addEventListener("click", closePopovers);
  $("disconnect").addEventListener("click", () => { closePopovers(); onSignOut(); });
  $("refresh-chats").addEventListener("click", () => loadConversations().catch(e => notice(e.message)));
  $("collapse-sidebar").addEventListener("click", () => { $("sidebar").classList.add("collapsed"); $("open-sidebar").classList.remove("hidden"); });
  $("open-sidebar").addEventListener("click", () => { $("sidebar").classList.remove("collapsed"); $("open-sidebar").classList.add("hidden"); });
  renderNav(); renderHealthPill(); renderModelControls();
}
