// Stands in for Claude, so that the assistant can be tested without a key and without costs.
import { once } from "node:events";
import { createServer } from "node:http";

/**
 * `answers` are sent one after another, and one that is a function answers the request itself. Without any, Claude is
 * busy. `asked` has everything that arrived.
 */
export async function fakeClaude(port) {
  const claude = { answers: [], asked: [] };
  const server = createServer(async (request, response) => {
    let text = "";
    for await (const part of request) text += part;
    claude.asked.push({ address: request.url, headers: request.headers, body: JSON.parse(text) });
    const answer = claude.answers.shift();
    if (typeof answer === "function") return answer(response);
    response.writeHead(answer ? 200 : 529, { "content-type": "application/json" });
    response.end(JSON.stringify(answer
      ? { stop_reason: "end_turn", content: [{ type: "text", text: JSON.stringify(answer) }] }
      : { type: "error", error: { type: "overloaded_error", message: "Overloaded" } }));
  });
  server.listen(port, "127.0.0.1");
  await once(server, "listening");
  claude.close = () => (server.close(), server.closeAllConnections());
  return claude;
}
