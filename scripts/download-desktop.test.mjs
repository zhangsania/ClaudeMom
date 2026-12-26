import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdtemp, readFile, readdir, rm } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { desktopRelease, saveDesktopPackage } from "./download-desktop.mjs";

test("pins the requested Desktop version and platform without falling back", () => {
  assert.match(desktopRelease("5.11492.5", "win32-x64").filename, /-5\.11492\.5-full\.nupkg$/);
  assert.match(desktopRelease("5.11492.5", "darwin-arm64").url.pathname, /\/arm64\/5\.11492\.5\//);
  assert.match(desktopRelease("18.19841.1", "win32-x64").url.pathname, /\/win32\/x64\/18\.19841\.1\/Claude-[a-f0-9]{40}\.msix$/);
  assert.match(desktopRelease("18.19841.1", "darwin-arm64").url.pathname, /\/darwin\/universal\/18\.19841\.1\/Claude-[a-f0-9]{40}\.zip$/);
  assert.throws(() => desktopRelease("0.0.0", "win32-x64"), /No pinned/);
  assert.throws(() => desktopRelease("5.11492.5", "darwin-x64"), /No pinned/);
});

test("Desktop 19.39161.7 selects matching archives and pins Code 2.1.354 on Windows", () => {
  const version = "19.39161.7";
  const win = desktopRelease(version, "win32-x64");
  const mac = desktopRelease(version, "darwin-arm64");
  const build = "8886f361d995f1da5d3c7526d77094a0002371a4";
  assert.equal(win.url.pathname, `/releases/win32/x64/${version}/Claude-${build}.msix`);
  assert.equal(mac.url.pathname, `/releases/darwin/universal/${version}/Claude-${build}.zip`);
  assert.equal(win.code.version, "2.1.354");
  assert.equal(win.code.sdk, "0.3.354");
  assert.equal(win.code.sha256, "3c0bcad9fa80dc5c31343815bd265e524e1b0e1287d127e1da342611ee663047");
  assert.equal(win.code.payloadSha256, "93abcc68fac0d2ae8fd38ad83a4e87318b899e441faf9ab1403632f380bd874f");
  assert.equal(desktopRelease("19.39161.4", "win32-x64").code.version, "2.1.353");
  assert.throws(() => desktopRelease(version, "win32-arm64"), /No pinned/);
});

test("only publishes verified bytes and never overwrites an existing file", async () => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "desktop-download-test-"));
  const bytes = Buffer.from("synthetic package");
  const release = {
    url: new URL("https://fixture.invalid/package.zip"),
    filename: "package.zip",
    bytes: bytes.length,
    sha256: createHash("sha256").update(bytes).digest("hex"),
  };
  const fixture = (body, status = 200) => async (url, options) => {
    assert.equal(url.href, release.url.href);
    assert.equal(options.redirect, "error");
    return new Response(body, { status });
  };
  try {
    await assert.rejects(saveDesktopPackage(release, dir, fixture(null, 404)), /HTTP 404/);
    await assert.rejects(saveDesktopPackage(release, dir, fixture(Buffer.alloc(bytes.length))), /SHA-256/);
    await assert.rejects(saveDesktopPackage(release, dir, fixture(Buffer.alloc(bytes.length + 1))), /larger/);
    assert.deepEqual(await readdir(dir), []);
    const file = await saveDesktopPackage(release, dir, fixture(bytes));
    assert.deepEqual(await readFile(file), bytes);
    await assert.rejects(saveDesktopPackage(release, dir, fixture(bytes)), { code: "EEXIST" });
    assert.deepEqual(await readFile(file), bytes);
    assert.deepEqual(await readdir(dir), [release.filename]);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});
