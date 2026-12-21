import assert from "node:assert/strict";
import { mkdtemp, readFile, readdir, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { browseStatus, checkBrowseUpdate, ensureBrowseMcp, ensureRelayMode, removeBrowseMcp, writeBrowseMcp } from "../src/browser/browse.mjs";
import { createExtensionCenter } from "../src/pi/extensions.mjs";

async function fixture(t) {
  const dir = await mkdtemp(join(tmpdir(), "zepi-browse-mcp-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  await writeFile(join(dir, "cli.mjs"), "");
  return { dir, path: join(dir, "mcp.json") };
}

test("missing browse relay reports an incomplete installation without recording the new mode", async t => {
  const { dir } = await fixture(t);
  const manifest = join(dir, "browse.json");
  await writeFile(manifest, JSON.stringify({ relayTools: "plain" }));
  await assert.rejects(ensureRelayMode(dir, "execute"), { code: "ENOENT" });
  assert.equal(JSON.parse(await readFile(manifest, "utf8")).relayTools, "plain");
  await writeFile(join(dir, "bun.exe"), "existing");
  assert.deepEqual((await browseStatus(dir)).missing, ["cli.mjs", "browse.exe"]);
  await writeFile(join(dir, "cli.mjs"), "existing");
  assert.deepEqual((await checkBrowseUpdate(dir)).missing, ["browse.exe"]);
  assert.equal((await browseStatus(dir)).installed, false);
});

test("browse never rewrites an unreadable MCP configuration", async t => {
  const { dir, path } = await fixture(t);
  for (const original of ['{"mcpServers":{"corp":{"url":"http://localhost/mcp"},}}', '[]', '{"mcpServers":[]}']) {
    await writeFile(path, original);
    assert.equal(await ensureBrowseMcp(dir, dir, "plain"), false);
    await assert.rejects(writeBrowseMcp(dir, dir, "plain"), /mcp\.json.*not changed/);
    await assert.rejects(removeBrowseMcp(dir), /mcp\.json.*not changed/);
    assert.equal(await readFile(path, "utf8"), original);
  }
});

test("browse self-heal creates a missing config and preserves existing servers", async t => {
  const { dir, path } = await fixture(t);
  assert.equal(await ensureBrowseMcp(dir, dir, "plain"), true);
  const { mcpServers: { browse } } = JSON.parse(await readFile(path, "utf8"));
  assert.deepEqual(browse.args, [join(dir, "cli.mjs"), "mcp"]);
  assert.equal(await ensureBrowseMcp(dir, dir, "execute"), false);
  const config = { autoEnableCodemode: false, mcpServers: { corp: { url: "http://localhost/mcp" } } };
  await writeFile(path, JSON.stringify(config));
  assert.equal(await ensureBrowseMcp(dir, dir, "plain"), true);
  assert.deepEqual(JSON.parse(await readFile(path, "utf8")), { ...config, mcpServers: { ...config.mcpServers, browse } });
});

test("concurrent browser and MCP edits preserve both changes without using a shared temp file", async t => {
  const { dir, path } = await fixture(t);
  await writeFile(path, JSON.stringify({autoEnableCodemode: false, mcpServers: {keep: {command: "node"}}}));
  await writeFile(`${path}.tmp`, "leave untouched");
  const center = createExtensionCenter(dir);
  await Promise.all([
    ensureBrowseMcp(dir, dir, "plain"),
    center.execute({operation: "mcp-add", text: JSON.stringify({docs: {command: "node"}})}),
  ]);
  const saved = JSON.parse(await readFile(path, "utf8"));
  assert.deepEqual(Object.keys(saved.mcpServers).sort(), ["browse", "docs", "keep"]);
  assert.equal(saved.autoEnableCodemode, false);
  assert.equal(await readFile(`${path}.tmp`, "utf8"), "leave untouched");
  assert.deepEqual((await readdir(dir)).filter(name => name.startsWith("mcp.json.")), ["mcp.json.tmp"]);
  if (process.platform !== "win32") assert.equal((await stat(path)).mode & 0o777, 0o600);
});
