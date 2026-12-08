// One-time confirmation dialog (the code is printed in the Core terminal).
import { $, state, api, notice } from "./core.js";

export function requestApproval(approval, title, execute) {
  return new Promise(resolve => {
    state.pendingAction = { approval, execute, resolve };
    $("approval-title").textContent = title;
    $("approval-summary").textContent = approval.summary || title;
    $("approval-code").value = ""; $("approval-error").textContent = "";
    $("approval-dialog").showModal();
    $("approval-code").focus();
  });
}

function abandon() {
  const pending = state.pendingAction;
  state.pendingAction = null;
  if (pending) {
    api("/v1/approvals/" + encodeURIComponent(pending.approval.id) + "/deny", { method: "POST" }).catch(() => {});
    pending.resolve(false);
  }
}

export function initApproval() {
  $("approval-form").addEventListener("submit", async event => {
    event.preventDefault();
    const pending = state.pendingAction;
    if (!pending) return;
    const submit = $("approval-submit");
    submit.disabled = true; $("approval-error").textContent = "";
    let approvalConsumed = false;
    try {
      await api("/v1/approvals/" + encodeURIComponent(pending.approval.id) + "/approve", { method: "POST", body: JSON.stringify({ confirmation_code: $("approval-code").value.trim() }) });
      approvalConsumed = true;
      await pending.execute();
      $("approval-dialog").close(); state.pendingAction = null; pending.resolve(true);
    } catch (error) {
      if (approvalConsumed) {
        $("approval-dialog").close();
        state.pendingAction = null;
        pending.resolve(false);
        notice("The approval was consumed, but the action failed. Retry the action to request a new approval. " + error.message);
      } else {
        $("approval-error").textContent = error.message;
      }
    } finally { submit.disabled = false; }
  });
  $("approval-dialog").addEventListener("cancel", abandon);
  $("approval-cancel").addEventListener("click", () => { $("approval-dialog").close(); abandon(); });
}