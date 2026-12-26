import { createHash, randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import { mkdir, readFile, rename, unlink, writeFile } from "node:fs/promises";
import https from "node:https";
import path from "node:path";

export const VERSION = "19.39161.7";
export const ORIGIN = "https://download.yueziyue.uk:8443/yclaude";
export const PINS = {
  win32: ["42cb5650b8b69d6fa5be377ad62f418fe6d66215e2863018edd57d9e478457ec", 779298],
  darwin: ["6e34a14a0d2543b7e8e81d8fb4c0b2635ad9734e5fca19e51b3f473168730ee6", 779299],
};

const sha256 = (data) => createHash("sha256").update(data).digest("hex");
const isDigest = (value) => typeof value === "string" && /^[0-9a-f]{64}$/.test(value);
const maxBytes = 64 * 1024 * 1024;

export function mirrorOptions() {
  return {
    ca: readFileSync(new URL("./mirror-ca.pem", import.meta.url)),
    rejectUnauthorized: true,
    agent: false,
    headers: { "accept-encoding": "identity" },
    signal: AbortSignal.timeout(20000),
  };
}

function fetchFile(relative, length) {
  // Neither HTTP headers, path segments nor query strings originate from the browser.
  const url = ORIGIN + "/static/" + VERSION + "/" + relative;
  return new Promise((resolve, reject) => {
    const request = https.get(url, mirrorOptions(), (response) => {
      const headers = response.headers;
      if (response.statusCode !== 200 || Number(headers["content-length"]) !== length ||
          headers.location || headers["set-cookie"] || headers["content-encoding"]) {
        response.destroy();
        reject(new Error("Unexpected asset mirror response"));
        return;
      }
      let received = 0;
      const chunks = [];
      response.on("data", (chunk) => {
        received += chunk.length;
        if (received > length) response.destroy(new Error("Oversize asset"));
        else chunks.push(chunk);
      });
      response.on("error", reject);
      response.on("end", () => resolve(Buffer.concat(chunks)));
    });
    request.on("error", reject);
  });
}

export function createAssetMirror({ cacheDir, platform = process.platform, pins = PINS, get = fetchFile }) {
  const directory = path.join(cacheDir, "mirror", VERSION);
  const pending = new Map();
  let index;

  async function load(relative, [digest, size]) {
    const dest = path.join(directory, digest);
    const verified = (data) => data.length === size && sha256(data) === digest;
    try {
      const cached = await readFile(dest);
      if (verified(cached)) return cached;
    } catch { /* First load or a cache eviction. */ }
    const bytes = await get(relative, size);
    if (!verified(bytes)) throw new Error("Asset mirror checksum mismatch");
    const temp = dest + "." + randomUUID();
    try {
      await mkdir(directory, { recursive: true });
      await writeFile(temp, bytes, { flag: "wx", mode: 0o600 });
      await rename(temp, dest);
    } catch {
      await unlink(temp).catch(() => {});
    }
    return bytes;
  }

  function readVerified(relative, pin) {
    const [digest, size] = pin;
    if (!isDigest(digest) || !Number.isSafeInteger(size) || size < 0 || size > maxBytes) {
      throw new Error("Invalid asset mirror entry");
    }
    if (!pending.has(digest)) {
      if (pending.size >= 12) throw new Error("Too many concurrent asset downloads");
      pending.set(digest, load(relative, pin).finally(() => pending.delete(digest)));
    }
    return pending.get(digest);
  }

  return async (pathname) => {
    if (!Object.hasOwn(pins, platform)) return null;
    if (!index) {
      const raw = await readVerified(platform + ".json", pins[platform]);
      const doc = JSON.parse(raw);
      if (doc.version !== VERSION || doc.platform !== platform || !doc.files) {
        throw new Error("Asset mirror version mismatch");
      }
      index = doc.files;
    }
    if (!Object.hasOwn(index, pathname)) return null;
    const pin = index[pathname];
    return readVerified("objects/" + pin[0], pin);
  };
}
