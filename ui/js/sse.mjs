// Incremental Server-Sent Events parser shared by the chat UI and tests.
export function createSseParser(onEvent) {
  if (typeof onEvent !== "function") throw new TypeError("onEvent must be a function");

  const decoder = new TextDecoder();
  let buffer = "";
  let dataLines = [];
  let eventType = "";

  function dispatch() {
    if (dataLines.length) {
      onEvent({ event: eventType || "message", data: dataLines.join("\n") });
    }
    dataLines = [];
    eventType = "";
  }

  function consumeLine(line) {
    if (line === "") {
      dispatch();
      return;
    }
    if (line.startsWith(":")) return;

    const separator = line.indexOf(":");
    const field = separator < 0 ? line : line.slice(0, separator);
    let value = separator < 0 ? "" : line.slice(separator + 1);
    if (value.startsWith(" ")) value = value.slice(1);

    if (field === "data") dataLines.push(value);
    else if (field === "event") eventType = value;
  }

  function drain(final = false) {
    while (true) {
      const match = /[\\r\\n]/.exec(buffer);
      if (!match) break;

      const index = match.index;
      const separator = buffer[index];
      if (separator === "\\r" && index === buffer.length - 1 && !final) break;

      const line = buffer.slice(0, index);
      const width = separator === "\\r" && buffer[index + 1] === "\\n" ? 2 : 1;
      buffer = buffer.slice(index + width);
      consumeLine(line);
    }

    if (final) {
      if (buffer.length) consumeLine(buffer);
      buffer = "";
      dispatch();
    }
  }

  return {
    push(bytes) {
      buffer += decoder.decode(bytes, { stream: true });
      drain();
    },
    finish() {
      buffer += decoder.decode();
      drain(true);
    },
  };
}
