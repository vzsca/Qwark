import { api } from "/assets/js/core.js";

const $ = id => document.getElementById(id);
const MAX_BYTES = 2 * 1024 * 1024;
const kib = value => (Number(value) / 1024).toFixed(1) + " KB";

function row(title, meta, button) {
  const item = document.createElement("div");
  item.className = "library-item";
  const text = document.createElement("div");
  const strong = document.createElement("strong");
  strong.textContent = title;
  const small = document.createElement("p");
  small.className = "muted";
  small.textContent = meta;
  text.append(strong, small);
  item.append(text);
  if (button) item.append(button);
  return item;
}

async function loadDocuments() {
  const root = $("library-list");
  try {
    const documents = await (await api("/v1/library/documents")).json();
    root.replaceChildren();
    if (!documents.length) {
      root.innerHTML = '<p class="muted">No documents yet.</p>';
      return;
    }
    for (const doc of documents) {
      const remove = document.createElement("button");
      remove.type = "button";
      remove.className = "secondary-button";
      remove.textContent = "Delete";
      remove.addEventListener("click", async () => {
        remove.disabled = true;
        try {
          await api("/v1/library/documents/" + encodeURIComponent(doc.id), { method: "DELETE" });
          await loadDocuments();
        } catch (error) {
          $("library-message").textContent = "Could not delete: " + error.message;
          remove.disabled = false;
        }
      });
      root.append(row(doc.title, kib(doc.size_bytes) + " · " + doc.chunk_count + " passages", remove));
    }
  } catch (error) {
    root.textContent = "Could not load documents: " + error.message;
  }
}

async function addDocument() {
  const message = $("library-message");
  let title = $("library-title").value.trim();
  let text = $("library-text").value;
  const file = $("library-file").files[0];
  try {
    if (file) {
      if (file.size > MAX_BYTES) throw Error("The file exceeds the 2 MiB limit.");
      text = await file.text();
      if (!title) title = file.name;
    }
    if (!title) throw Error("Enter a title.");
    if (!text.trim()) throw Error("Choose a file or paste some text.");
    $("library-add").disabled = true;
    await api("/v1/library/documents", { method: "POST", body: JSON.stringify({ title, text }) });
    $("library-title").value = "";
    $("library-text").value = "";
    $("library-file").value = "";
    message.textContent = "Document imported.";
    await loadDocuments();
  } catch (error) {
    message.textContent = "Could not import: " + error.message;
  } finally {
    $("library-add").disabled = false;
  }
}

async function search() {
  const root = $("library-results");
  const query = $("library-query").value.trim();
  root.replaceChildren();
  if (!query) return;
  try {
    const hits = await (await api("/v1/library/search", { method: "POST", body: JSON.stringify({ query, limit: 5 }) })).json();
    if (!hits.length) {
      root.innerHTML = '<p class="muted">No matching passages.</p>';
      return;
    }
    for (const hit of hits) root.append(row(hit.title, hit.text.slice(0, 400)));
  } catch (error) {
    root.textContent = "Search failed: " + error.message;
  }
}

export async function mount() {
  $("library-add").addEventListener("click", addDocument);
  $("library-search").addEventListener("click", search);
  $("library-query").addEventListener("keydown", event => { if (event.key === "Enter") search(); });
  await loadDocuments();
}
