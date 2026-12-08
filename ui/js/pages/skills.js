import { api } from "/assets/js/core.js";

export async function mount() {
  const root = document.getElementById("skills-list");
  try {
    const items = await (await api("/v1/components")).json();
    const skills = items.filter(item => item.kind === "skill" || item.type === "skill");
    if (!skills.length) {
      root.innerHTML = '<div class="empty-state"><h2>No skills installed</h2><p>Install a skill component to see it here.</p></div>';
      return;
    }

    for (const item of skills) {
      const card = document.createElement("article");
      card.className = "component-card";
      const heading = document.createElement("h3");
      heading.textContent = item.name || item.id;
      const description = document.createElement("p");
      description.textContent = item.description || "Reusable workflow";
      card.append(heading, description);
      root.append(card);
    }
  } catch (error) {
    root.textContent = error.message;
  }
}
