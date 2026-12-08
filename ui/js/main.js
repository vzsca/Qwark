// Entry point: authenticate, initialize shared services, then mount the current document page.
import { $, on, notice, setTitle } from "./core.js";
import { initAuth, showApp } from "./auth.js";
import { initApproval } from "./approval.js";
import { initSidebar, loadConversations } from "./sidebar.js";
import { loadModels } from "./model-control.js";
import { loadSystem, startPolling, stopPolling } from "./system.js";

let sidebarReady = false;
let pageMounted = false;

async function mountCurrentPage() {
  if (pageMounted) return;
  const root = $("page");
  const page = root?.dataset.page;
  if (!page || !/^[a-z-]+$/.test(page)) throw Error("Unknown Qwark page.");
  const titles = { chat: "Chat", dashboard: "Dashboard", models: "Models", "skills-tools": "Skills & tools", status: "Qwark Health", settings: "Settings", library: "Library", skills: "Skills", tools: "Tools" };
  setTitle(titles[page] || "Qwark");
  const module = await import(["dashboard","settings","library","skills","tools"].includes(page) ? `/pages-assets/js/pages/${page}.js` : `./pages/${page}.js`);
  await module.mount(root, { id: root.dataset.conversationId || null });
  pageMounted = true;
}

const auth = initAuth(async () => {
  showApp();
  if (!sidebarReady) {
    sidebarReady = true;
    initSidebar({ onSignOut: () => { stopPolling(); auth.signOut(); } });
  }
  try { await Promise.all([loadModels(), loadConversations(), loadSystem()]); }
  catch (error) { notice(error.message); }
  startPolling();
  try { await mountCurrentPage(); }
  catch (error) { notice(error.message); }
});

on("session-expired", () => { stopPolling(); auth.expired(); });
initApproval();
auth.start();
