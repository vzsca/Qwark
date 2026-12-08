import { api } from "/assets/js/core.js";

export async function mount() {
  const root = document.getElementById("tools-list");
  try {
    const items = await (await api("/v1/components")).json();
    const availableTools = items.filter(item => item.kind === "tool" || item.type === "tool");
    if (!availableTools.length) {
      root.innerHTML = '<div class="empty-state"><h2>No tools installed</h2><p>Install a tool component to see it here.</p></div>';
      return;
    }

    for (const item of availableTools) {
      const card = document.createElement("article");
      card.className = "component-card";
      const heading = document.createElement("h3");
      heading.textContent = item.name || item.id;
      const description = document.createElement("p");
      description.textContent = item.description || "Controlled capability";
      card.append(heading, description);
      root.append(card);
    }
  } catch (error) {
    root.textContent = error.message;
  }
}
