// Chat page. One URL per conversation: /chat/<id>. "/" is a new, empty chat;
// the conversation is created when the first message is sent.
import { $, state, api, notice, setTitle, emit, postJson } from "../core.js";
import { containerOf, isRunning, selectedModel } from "../model-control.js";

let activeId = null, requestId = null, generating = false, controller = null, loadTicket = 0;

function setEmpty(empty) { $("chat-content").classList.toggle("empty", empty); $("welcome").classList.toggle("hidden", !empty); }

function addMessage(role, content) {
  setEmpty(false);
  const row = document.createElement("article"); row.className = "message " + role;
  const badge = document.createElement("div"); badge.className = "message-badge"; badge.textContent = role === "user" ? "YOU" : "Q";
  const body = document.createElement("div"); body.className = "message-content"; body.textContent = content;
  row.append(badge, body); $("messages").append(row);
  $("messages").scrollTop = $("messages").scrollHeight;
  return body;
}

function setGenerating(value) { generating = value; $("send-message").disabled = value; $("cancel-generation").classList.toggle("hidden", !value); }

async function stopGeneration() {
  if (requestId) { try { await api("/v1/chat/requests/" + encodeURIComponent(requestId), { method: "DELETE" }); } catch {} }
  controller?.abort();
}

async function load(id) {
  const ticket = ++loadTicket;
  if (generating) await stopGeneration();
  activeId = null; $("messages").replaceChildren(); notice("", false);
  if (!id) { setEmpty(true); setTitle("Chat"); $("message-input")?.focus(); return; }
  try {
    const data = await (await api("/v1/conversations/" + encodeURIComponent(id))).json();
    if (ticket !== loadTicket) return;
    activeId = id; setTitle(data.conversation.title);
    setEmpty(data.messages.length === 0);
    for (const m of data.messages) addMessage(m.role === "user" ? "user" : "assistant", m.content);
  } catch (error) {
    if (ticket !== loadTicket) return;
    const message = "This conversation could not be opened: " + error.message;
    location.replace("/?error=" + encodeURIComponent(message.slice(0, 500))); return;
  }
}

function titleFrom(content) { return content.replace(/\s+/g, " ").trim().slice(0, 60) || "New conversation"; }

async function sendMessage(content) {
  const model = selectedModel();
  if (!model) { notice("Import a GGUF model in Models before starting a conversation."); return; }
  if (!isRunning(containerOf(model))) { notice("The model is off. Turn it on from the model button at the bottom left."); return; }
  notice("", false);
  if (!activeId) {
    const conversation = await postJson("/v1/conversations", { title: titleFrom(content) });
    activeId = conversation.id; setTitle(conversation.title);
    $("page").dataset.conversationId = activeId;
    history.replaceState({}, "", "/chat/" + encodeURIComponent(activeId));
    emit("conversations-changed");
  }
  addMessage("user", content);
  const output = addMessage("assistant", "");
  $("message-input").value = ""; $("message-input").style.height = "auto";
  setGenerating(true); controller = new AbortController();
  try {
    const response = await api("/v1/conversations/" + encodeURIComponent(activeId) + "/messages", { method: "POST", body: JSON.stringify({ model_id: model.id, content }), signal: controller.signal });
    requestId = response.headers.get("x-qwark-request-id");
    const reader = response.body.getReader(), decoder = new TextDecoder(); let buffer = "";
    while (true) {
      const part = await reader.read(); if (part.done) break;
      buffer += decoder.decode(part.value, { stream: true });
      let boundary;
      while ((boundary = /\r?\n\r?\n/.exec(buffer)) !== null) {
        const block = buffer.slice(0, boundary.index);
        buffer = buffer.slice(boundary.index + boundary[0].length);
        const data = block.split("\n").filter(x => x.startsWith("data:")).map(x => x.slice(5).trim()).join("\n");
        if (!data) continue;
        let e;
        try { e = JSON.parse(data); }
        catch { continue; }
        if (e.type === "token") output.textContent += e.content;
        if (e.type === "error") notice(e.message);
        if (e.type === "cancelled") notice("Generation stopped.");
        $("messages").scrollTop = $("messages").scrollHeight;
      }
    }
    if (!output.textContent && $("notice").classList.contains("hidden")) notice("Inference returned an empty response.");
    emit("conversations-changed");
  } catch (error) { if (error.name !== "AbortError") notice(error.message); }
  finally { requestId = null; controller = null; setGenerating(false); }
}

function cancelOnPageHide() {
  if (requestId && state.csrf) {
    void fetch("/v1/chat/requests/" + encodeURIComponent(requestId), {
      method: "DELETE",
      headers: { "X-QWARK-CSRF": state.csrf },
      credentials: "same-origin",
      keepalive: true,
    }).catch(() => {});
  }
  controller?.abort();
}

export async function mount(root, params) {
  window.addEventListener("pagehide", cancelOnPageHide, { once: true });
  $("composer").addEventListener("submit", e => { e.preventDefault(); const content = $("message-input").value.trim(); if (content && !generating) sendMessage(content).catch(err => notice(err.message)); });
  $("message-input").addEventListener("keydown", e => { if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); $("composer").requestSubmit(); } });
  $("message-input").addEventListener("input", () => { const t = $("message-input"); t.style.height = "auto"; t.style.height = Math.min(t.scrollHeight, 180) + "px"; });
  $("cancel-generation").addEventListener("click", () => stopGeneration());
  await load(params.id);
  const url = new URL(location.href);
  const errorMessage = url.searchParams.get("error");
  if (errorMessage) {
    notice(errorMessage.slice(0, 500));
    url.searchParams.delete("error");
    history.replaceState({}, "", url.pathname + url.search + url.hash);
  }
}

export async function unmount() { loadTicket++; if (generating) await stopGeneration(); activeId = null; }