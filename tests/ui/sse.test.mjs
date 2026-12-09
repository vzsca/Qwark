import assert from "node:assert/strict";
import test from "node:test";
import { createSseParser } from "../../ui/js/sse.mjs";

const encoder = new TextEncoder();
const bytes = value => encoder.encode(value);

test("parses fragmented LF events and preserves split UTF-8 characters", () => {
  const events = [];
  const parser = createSseParser(event => events.push(event));
  parser.push(bytes("data: {\"content\":\"caf"));
  const accent = bytes("é");
  parser.push(accent.slice(0, 1));
  parser.push(accent.slice(1));
  parser.push(bytes("\"}\n\ndata: [DONE]\n\n"));
  parser.finish();

  assert.deepEqual(events, [
    { event: "message", data: "{\"content\":\"café\"}" },
    { event: "message", data: "[DONE]" },
  ]);
});

test("handles CRLF split across chunks, comments, and multiline data", () => {
  const events = [];
  const parser = createSseParser(event => events.push(event));
  parser.push(bytes(": keepalive\r"));
  parser.push(bytes("\nevent: completion\r\ndata: first\r"));
  parser.push(bytes("\ndata: second\r\n\r\n"));
  parser.finish();

  assert.deepEqual(events, [
    { event: "completion", data: "first\nsecond" },
  ]);
});

test("dispatches a final event even when the stream omits its trailing blank line", () => {
  const events = [];
  const parser = createSseParser(event => events.push(event));
  parser.push(bytes("data: final payload"));
  parser.finish();

  assert.deepEqual(events, [
    { event: "message", data: "final payload" },
  ]);
});

test("ignores fields unrelated to event dispatch", () => {
  const events = [];
  const parser = createSseParser(event => events.push(event));
  parser.push(bytes("id: 42\nretry: 1000\ndata: ok\n\n"));
  parser.finish();

  assert.deepEqual(events, [
    { event: "message", data: "ok" },
  ]);
});

test("handles a split UTF-8 BOM, CR-only line endings, and empty data events", () => {
  const events = [];
  const parser = createSseParser(event => events.push(event));
  const bom = bytes("\uFEFF");
  parser.push(bom.slice(0, 1));
  parser.push(bom.slice(1));
  parser.push(bytes("event: notice\rdata:\r\rdata: next\r\r"));
  parser.finish();

  assert.deepEqual(events, [
    { event: "notice", data: "" },
    { event: "message", data: "next" },
  ]);
});
