// Stands in for Cloudflare R2: keeps what is sent to it in memory, and answers only requests that are signed as S3
// expects it. The signature is calculated here on its own, from the description of AWS, so that a mistake in the
// console's isn't repeated.
import { createHash, createHmac } from "node:crypto";
import { once } from "node:events";
import { createServer } from "node:http";
import { setTimeout as sleep } from "node:timers/promises";

const hash = (text) => createHash("sha256").update(text).digest("hex");
const hmac = (key, text) => createHmac("sha256", key).update(text).digest();

function isSigned(request, url, secret) {
  const found = /Credential=([^/]+)\/(\d{8})\/([^/]+)\/s3\/aws4_request, SignedHeaders=([^,]+), Signature=([0-9a-f]{64})$/
    .exec(request.headers.authorization ?? "");
  if (!found) return false;
  const [, , day, region, names, signature] = found;
  const query = [...url.searchParams]
    .map((pair) => pair.map((text) => encodeURIComponent(text).replace(/[!'()*]/g, (letter) => `%${letter.charCodeAt(0).toString(16).toUpperCase()}`)).join("="))
    .sort()
    .join("&");
  const headers = names.split(";").map((name) => `${name}:${request.headers[name].trim()}\n`).join("");
  const canonical = [request.method, url.pathname, query, headers, names, request.headers["x-amz-content-sha256"]].join("\n");
  const text = ["AWS4-HMAC-SHA256", request.headers["x-amz-date"], `${day}/${region}/s3/aws4_request`, hash(canonical)].join("\n");
  const key = [region, "s3", "aws4_request"].reduce(hmac, hmac(`AWS4${secret}`, day));
  return hmac(key, text).toString("hex") === signature;
}

/** `files` can be changed. `mode` is "normal", "down", "refusing", or "slow", which sends little at a time. */
export async function fakeStorage(port, secret, bucket) {
  const storage = { files: new Map(), mode: "normal", asked: [], changed: [], pageSize: 1000 };
  const fail = (answer, status, code) => answer.writeHead(status).end(`<?xml version="1.0"?><Error><Code>${code}</Code></Error>`);
  const server = createServer(async (request, answer) => {
    const url = new URL(request.url, "http://storage");
    storage.asked.push(`${request.method} ${request.url}`);
    if (storage.mode === "down") return fail(answer, 503, "ServiceUnavailable");
    if (storage.mode === "refusing" || !isSigned(request, url, secret)) return fail(answer, 403, "SignatureDoesNotMatch");
    const [, asked, ...rest] = url.pathname.split("/"), name = rest.join("/");
    if (asked !== bucket) return fail(answer, 404, "NoSuchBucket");
    if (request.method === "PUT") {
      const parts = [];
      for await (const part of request) parts.push(part);
      storage.changed.push(name);
      storage.files.set(name, Buffer.concat(parts));
      return answer.end();
    }
    if (request.method !== "GET") {
      storage.changed.push(name);
      return fail(answer, 405, "MethodNotAllowed");
    }
    if (!name) {
      const names = [...storage.files.keys()].sort()
        .filter((name) => name.startsWith(url.searchParams.get("prefix")) && name > (url.searchParams.get("start-after") ?? ""));
      const shown = names.slice(0, storage.pageSize);
      const entries = shown.map((name) => `<Contents><Key>${name}</Key><Size>${storage.files.get(name).length}</Size></Contents>`);
      return answer.end(`<?xml version="1.0"?><ListBucketResult><IsTruncated>${shown.length < names.length}</IsTruncated>${entries.join("")}</ListBucketResult>`);
    }
    const file = storage.files.get(name);
    if (!file) return fail(answer, 404, "NoSuchKey");
    answer.writeHead(200, { "content-length": file.length });
    if (storage.mode !== "slow") return answer.end(file);
    for (let at = 0; at < file.length && !answer.destroyed; at += 1024) {
      answer.write(file.subarray(at, at + 1024));
      await sleep(20);
    }
    answer.end();
  });
  server.listen(port, "127.0.0.1");
  await once(server, "listening");
  storage.close = () => (server.close(), server.closeAllConnections());
  return storage;
}
