import assert from "node:assert/strict";
import test from "node:test";
import { isNavigationItemActive } from "../../ui/js/navigation-state.mjs";

test("highlights the new-chat item on an empty chat page", () => {
  assert.equal(isNavigationItemActive({
    link: "chat",
    page: "chat",
    isNewChat: true,
    conversationId: null,
  }), true);
});

test("does not highlight new-chat when a conversation is open", () => {
  assert.equal(isNavigationItemActive({
    link: "chat",
    page: "chat",
    isNewChat: true,
    conversationId: "conversation-123",
  }), false);
});

test("does not highlight other chat links on an empty chat page", () => {
  assert.equal(isNavigationItemActive({
    link: "chat",
    page: "chat",
    isNewChat: false,
    conversationId: null,
  }), false);
});

test("highlights a matching non-chat navigation item", () => {
  assert.equal(isNavigationItemActive({
    link: "models",
    page: "models",
    isNewChat: false,
    conversationId: null,
  }), true);
});

test("does not highlight a navigation item for a different page", () => {
  assert.equal(isNavigationItemActive({
    link: "dashboard",
    page: "chat",
    isNewChat: false,
    conversationId: null,
  }), false);
});
