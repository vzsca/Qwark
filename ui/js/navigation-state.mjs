export function isNavigationItemActive({ link, page, isNewChat, conversationId }) {
  return link === page && (page !== "chat" || (isNewChat && !conversationId));
}
