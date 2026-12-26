import test from "node:test";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { EventEmitter } from "node:events";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import https from "node:https";
import os from "node:os";
import path from "node:path";
import { Readable } from "node:stream";
import { createAssetMirror, VERSION, PINS, ORIGIN, mirrorOptions } from "./desktop-mirror.mjs";

const pin = bytes => [createHash("sha256").update(bytes).digest("hex"), bytes.length];
const asset = Buffer.from("export default 'fixture';");
const member = "/assets/v1/fixture.js";
const record = pin(asset);
const manifest = Buffer.from(JSON.stringify({ version: VERSION, platform: "win32", files: { [member]: record } }));
const index = pin(manifest);

async function fixture(t, override) {
  const cacheDir = await mkdtemp(path.join(os.tmpdir(), "mirror-check-"));
  t.after(() => rm(cacheDir, { recursive: true, force: true }));
  const requests = [];
  const get = async (name, size) => {
    requests.push({ name, size });
    if (override) return override(name);
    if (name === "win32.json") return manifest;
    assert.equal(name, "objects/" + record[0]);
    return asset;
  };
  const create = (options = {}) => createAssetMirror({
    cacheDir, get, pins: { win32: index }, platform: "win32", ...options,
  });
  return { requests, create, read: create(), file: path.join(cacheDir, "mirror", VERSION, record[0]) };
}

test("the static origin accepts only its own CA and never inherits request headers", () => {
  const options = mirrorOptions();
  assert.equal(ORIGIN, "https://download.yueziyue.uk:8443/yclaude");
  assert.equal(options.rejectUnauthorized, true);
  assert.equal(options.agent, false);
  assert.match(options.ca.toString(), /^-----BEGIN CERTIFICATE-----/);
  assert.deepEqual(options.headers, { "accept-encoding": "identity" });
  assert.notEqual(PINS.win32[0], PINS.darwin[0]);
});

test("parallel cache misses use one pinned index and one digest-only request", async t => {
  const { requests, read, create } = await fixture(t);
  for (const bytes of await Promise.all(Array.from({ length: 12 }, () => read(member)))) {
    assert.deepEqual(bytes, asset);
  }
  assert.deepEqual(requests, [{ name: "win32.json", size: manifest.length }, { name: "objects/" + record[0], size: asset.length }]);
  assert.deepEqual(await create()(member), asset);
  assert.equal(requests.length, 2);
});

test("unknown paths, credentials in queries and traversal never become mirror URLs", async t => {
  const { requests, read, create } = await fixture(t);
  assert.equal(await create({ platform: "linux" })(member), null);
  for (const name of [member + "?token=test", "/assets/../api", "//fixture.invalid/", "/api/account", "__proto__"]) {
    assert.equal(await read(name), null);
  }
  assert.equal(requests.length, 1);
  assert.equal(requests[0].name, "win32.json");
});

test("a damaged cache entry is replaced only with verified bytes", async t => {
  const { create, read, file, requests } = await fixture(t);
  await read(member);
  await writeFile(file, Buffer.alloc(asset.length));
  assert.deepEqual(await create()(member), asset);
  assert.equal(requests.length, 3);
});

test("wrong index or object checksum never yields content", async t => {
  for (const corruptIndex of [true, false]) {
    const { read } = await fixture(t, name => {
      if (name === "win32.json") return corruptIndex ? Buffer.alloc(manifest.length) : manifest;
      return Buffer.alloc(asset.length);
    });
    await assert.rejects(read(member), /checksum/);
  }
});

test("network failures and mixed platform records cannot fall back to a different host", async t => {
  const { read, requests, create } = await fixture(t, () => { throw new Error("offline"); });
  await assert.rejects(read(member), /offline/);
  assert.equal(requests.length, 1);
  const wrong = create({ platform: "darwin", pins: { darwin: index }, get: () => manifest });
  await assert.rejects(wrong(member), /version mismatch/);
});

test("HTTP fetch stops at a redirect, error, cookie, compression or wrong length", async t => {
  const { create } = await fixture(t);
  const calls = [];
  let failure;
  t.mock.method(https, "get", (url, options, receive) => {
    calls.push(url);
    assert.equal(options.rejectUnauthorized, true);
    assert.deepEqual(options.headers, { "accept-encoding": "identity" });
    const isManifest = url.endsWith("/win32.json");
    const data = isManifest ? manifest : asset;
    const { status = 200, headers = {}, body = data } = isManifest ? {} : failure;
    const response = Readable.from([body]);
    response.statusCode = status;
    response.headers = { "content-length": String(data.length), ...headers };
    queueMicrotask(() => receive(response));
    return new EventEmitter();
  });
  const read = create({ get: undefined });
  const failures = [
    { status: 302, headers: { location: "https://fixture.invalid/" } },
    { status: 404 }, { status: 502 },
    { headers: { "set-cookie": ["test=fixture"] } },
    { headers: { "content-encoding": "gzip" } },
    { headers: { "content-length": "0" } },
    { body: asset.subarray(1) },
    { body: Buffer.concat([asset, asset]) },
  ];
  for (failure of failures) {
    await assert.rejects(read(member), /Unexpected asset mirror response|checksum|Oversize/);
  }
  failure = {};
  assert.deepEqual(await read(member), asset);
  const root = ORIGIN + "/static/" + VERSION + "/";
  assert.deepEqual(calls, [root + "win32.json",
    ...Array(failures.length + 1).fill(root + "objects/" + record[0])]);
});
