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

/**
 * `files` can be changed. Those in `lacking` are listed and not there, and those in `short` arrive without their end. As many as `spoiled` says arrive with one wrong bit. With `keepMs`, each is deleted that long after it was stored, as rules of a bucket do.
 * `mode` is "normal", "down", "refusing", or "slow", which sends little at a time. It is "lacking" if it lists files and
 * then doesn't have them, "cut" if its lists end in the middle, "forgetful" if it accepts files and doesn't keep them,
 * and "page" if it sends a page of something else instead of a file, and says that all is well.
 */
export async function fakeStorage(port, secret, bucket) {
  const storage = { files: new Map(), mode: "normal", lacking: new Set(), short: new Set(), spoiled: 0, asked: [], changed: [], pageSize: 1000, keepMs: Infinity };
  const stored = new Map();
  const deleteOld = () => {
    for (const [name, at] of stored) if (Date.now() - at > storage.keepMs) stored.delete(name), storage.files.delete(name);
  };
  const rules = setInterval(deleteOld, 100);
  const server = createServer(async (request, answer) => {
    const url = new URL(request.url, "http://storage");
    // As AWS does it, whose answer names the key that signed.
    const keyId = /Credential=([^/]+)/.exec(request.headers.authorization ?? "")?.[1];
    const fail = (answer, status, code) => answer.writeHead(status).end(`<?xml version="1.0"?><Error><Code>${code}</Code><AWSAccessKeyId>${keyId}</AWSAccessKeyId></Error>`);
    storage.asked.push(`${request.method} ${request.url}`);
    if (storage.mode === "down") return fail(answer, 503, "ServiceUnavailable");
    if (storage.mode === "refusing" || !isSigned(request, url, secret)) return fail(answer, 403, "SignatureDoesNotMatch");
    const [, asked, ...rest] = url.pathname.split("/"), name = rest.join("/");
    if (asked !== bucket) return fail(answer, 404, "NoSuchBucket");
    deleteOld();
    if (request.method === "PUT") {
      // Another rule of the bucket: nobody replaces a backup.
      if (storage.files.has(name)) return fail(answer, 409, "ObjectLockedByBucketPolicy");
      const source = request.headers["x-amz-copy-source"];
      if (source !== undefined) {
        const file = storage.files.get(source.replace(`/${bucket}/`, ""));
        if (!file || !/SignedHeaders=[^,]*x-amz-copy-source/.test(request.headers.authorization)) return fail(answer, 404, "NoSuchKey");
        storage.changed.push(name);
        storage.files.set(name, file);
        stored.set(name, Date.now());
        return answer.end(`<?xml version="1.0"?><CopyObjectResult><ETag>"1"</ETag></CopyObjectResult>`);
      }
      const parts = [];
      for await (const part of request) parts.push(part);
      if (storage.mode === "forgetful") return answer.end();
      storage.changed.push(name);
      storage.files.set(name, Buffer.concat(parts));
      stored.set(name, Date.now());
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
      const list = `<?xml version="1.0"?><ListBucketResult><IsTruncated>${shown.length < names.length}</IsTruncated>${entries.join("")}</ListBucketResult>`;
      return answer.end(storage.mode === "cut" ? list.slice(0, 70) : list);
    }
    let file = storage.mode === "lacking" || storage.lacking.has(name) ? undefined : storage.files.get(name);
    if (!file) return fail(answer, 404, "NoSuchKey");
    if (storage.short.has(name)) file = file.subarray(0, -1);
    if (storage.mode === "page") return answer.end("<html>Try again later</html>");
    if (storage.spoiled > 0) {
      storage.spoiled--;
      return answer.end(Buffer.from(file).map((byte, at) => (at === file.length >> 1 ? byte ^ 1 : byte)));
    }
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
  storage.close = () => (clearInterval(rules), server.close(), server.closeAllConnections());
  return storage;
}
