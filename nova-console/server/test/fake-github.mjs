// Stands in for GitHub in tests, so that signing in can be tried without keys. Never part of the console.
import { createHash, randomBytes } from "node:crypto";
import { createServer } from "node:http";

/** Accounts by number. The next person to sign in is `server.next`. */
export const accounts = {
  1: { id: 1, login: "ada", name: "Ada Obi", avatar_url: null, email: "ada@example.com" },
  2: { id: 2, login: "bola", name: null, avatar_url: null, email: "bola@example.com" },
};

export function fakeGithub(port, { clientId = "test-id", clientSecret = "test-secret" } = {}) {
  const codes = new Map(), tokens = new Map();
  const server = createServer(async (request, response) => {
    const url = new URL(request.url, "http://localhost");
    const send = (status, body) => {
      response.writeHead(status, { "content-type": "application/json" }).end(JSON.stringify(body));
    };
    if (url.pathname.startsWith("/next/")) {
      server.next = Number(url.pathname.slice(6));
      return send(200, accounts[server.next] ?? null);
    }
    if (url.pathname === "/login/oauth/authorize") {
      const back = new URL(url.searchParams.get("redirect_uri"));
      if (url.searchParams.get("client_id") !== clientId) return send(404, {});
      const code = randomBytes(8).toString("hex");
      codes.set(code, { account: server.next, challenge: url.searchParams.get("code_challenge") });
      back.searchParams.set("code", code);
      back.searchParams.set("state", url.searchParams.get("state"));
      return response.writeHead(302, { location: back.href }).end();
    }
    if (url.pathname === "/login/oauth/access_token") {
      let body = "";
      for await (const chunk of request) body += chunk;
      const { client_id, client_secret, code, code_verifier } = JSON.parse(body);
      const found = codes.get(code);
      codes.delete(code);
      const challenge = createHash("sha256").update(code_verifier ?? "").digest("base64url");
      if (client_id !== clientId || client_secret !== clientSecret || found?.challenge !== challenge) {
        return send(200, { error: "bad_verification_code" });
      }
      const token = randomBytes(8).toString("hex");
      tokens.set(token, found.account);
      return send(200, { access_token: token, token_type: "bearer" });
    }
    const account = accounts[tokens.get(request.headers.authorization?.replace("Bearer ", ""))];
    if (!account) return send(401, {});
    const { email, ...profile } = account;
    if (url.pathname === "/user") return send(200, profile);
    if (url.pathname === "/user/emails") return send(200, [{ email, primary: true, verified: true }]);
    send(404, {});
  });
  server.next = 1;
  return new Promise((resolve) => server.listen(port, "127.0.0.1", () => resolve(server)));
}
