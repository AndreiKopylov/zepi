import { execFile, spawn } from "node:child_process";
import { once } from "node:events";
import { promisify } from "node:util";
import { readFile, writeFile, mkdir, rm, copyFile, access, stat, mkdtemp } from "node:fs/promises";
import { createHash } from "node:crypto";
import { basename, join } from "node:path";
import { writeJsonAtomically } from "../fs/atomic-json.mjs";
import { powerShellLiteral } from "../fs/powershell.mjs";
import { withMcpConfigLock } from "../mcp/config-lock.mjs";

const exec = promisify(execFile);
const BUN_VERSION = "1.4.4";
// sha256 hex of bun-windows-x64.zip 1.4.4: cd2c0fccc78f3ede1f50ca827a15f063eda13d4d150a3d0674f4f6e323d864a5
const BUN_SHA256 = "sha256-zSwPzMePPt4fUMqCehXwY+2hPU0VCj0GdPT24yPYZKU=";
const EXTENSION_URL = "https://chromewebstore.google.com/detail/mfnicocicmmlkpjnaffgihfjhdgjkdjg";

const npmRelease = async (name, version = "latest") => {
  const res = await fetch(`https://registry.npmjs.org/${name}/${encodeURIComponent(version)}`);
  if (!res.ok) throw new Error(`npm registry unreachable for ${name}.`);
  const d = await res.json();
  if (!d.version || !d.dist?.tarball || !d.dist?.integrity?.startsWith("sha512-"))
    throw new Error(`npm metadata for ${name} is incomplete.`);
  return { version: d.version, tarball: d.dist.tarball, integrity: d.dist.integrity };
};

// The artifact must match what its source serves for that exact version before anything is installed.
export async function verifyDownload(name, file, sri) {
  const [algorithm, expected] = sri.split("-");
  const actual = createHash(algorithm).update(await readFile(file)).digest("base64");
  if (actual !== expected) {
    await rm(file, { force: true });
    throw new Error(`${name} failed integrity verification. Download it again.`);
  }
}
const download = (url, dest) => exec("curl", ["-fsSL", "--retry", "2", "-o", dest, url], { timeout: 600000 });
const systemTar = join(process.env.SystemRoot ?? "C:\\Windows", "System32", "tar.exe");
const extractTgz = async (tgz, dest) => { await mkdir(dest, { recursive: true }); await exec(systemTar, ["-xzf", tgz, "-C", dest]); };
const extractZip = async (zip, dest) => {
  await mkdir(dest, { recursive: true });
  await exec("powershell", ["-NoProfile", "-Command",
    `Expand-Archive -LiteralPath ${powerShellLiteral(zip)} -DestinationPath ${powerShellLiteral(dest)} -Force`], { timeout: 300000 });
};

const readManifest = dir => readFile(join(dir, "browse.json"), "utf8").then(t => JSON.parse(t)).catch(() => null);

async function stopBrowse(dir) {
  // Windows locks running exe files; stop this folder's relay/cli before overwriting.
  const win = powerShellLiteral(dir.replace(/\//g, "\\"));
  const ps = `Get-Process | Where-Object { $_.Path -and $_.Path.StartsWith(${win}, [System.StringComparison]::OrdinalIgnoreCase) } | Stop-Process -Force -ErrorAction SilentlyContinue`;
  await exec("powershell", ["-NoProfile", "-Command", ps]).catch(() => {});
  await exec("taskkill", ["/F", "/IM", "browse.exe"]).catch(() => {});
}

const parts = {
  bun: "bun.exe",
  cli: "cli.mjs",
  relay: join("node_modules", "@opencode", "browse-windows-x64", "bin", "browse.exe"),
};

async function missingParts(dir) {
  const missing = [];
  for (const [part, path] of Object.entries(parts)) {
    const file = await stat(join(dir, path)).catch(error => {
      if (error.code !== "ENOENT") throw error;
    });
    if (!file?.isFile() || !file.size) missing.push(part);
  }
  return missing;
}

function incomplete(dir, missing) {
  return { installed: false, dir, missing: missing.map(part => basename(parts[part])), extensionUrl: EXTENSION_URL };
}

async function fetchParts(dir, want, repair = false) {
  if (!repair && (want.bun || want.relay || want.cli)) await stopBrowse(dir);
  const tmp = await mkdtemp(join(dir, ".download-"));
  const manifest = (await readManifest(dir)) ?? {};
  const save = () => writeJsonAtomically(join(dir, "browse.json"), manifest);
  try {
    if (want.bun) {
      const zip = join(tmp, "bun.zip");
      await download(`https://github.com/oven-sh/bun/releases/download/bun-v${BUN_VERSION}/bun-windows-x64.zip`, zip);
      await verifyDownload(`bun ${BUN_VERSION}`, zip, BUN_SHA256);
      await extractZip(zip, tmp);
      await copyFile(join(tmp, "bun-windows-x64", "bun.exe"), join(dir, "bun.exe"));
      manifest.bun = BUN_VERSION;
      await save();
    }
    if (want.relay) {
      const meta = await npmRelease("@opencode/browse-windows-x64", repair ? manifest.relay ?? manifest.cli : undefined);
      const tgz = join(tmp, "relay.tgz");
      await download(meta.tarball, tgz);
      await verifyDownload(`@opencode/browse-windows-x64@${meta.version}`, tgz, meta.integrity);
      await extractTgz(tgz, join(tmp, "relay"));
      const dest = join(dir, "node_modules", "@opencode", "browse-windows-x64");
      await mkdir(join(dest, "bin"), { recursive: true });
      await copyFile(join(tmp, "relay", "package", "bin", "browse.exe"), join(dest, "bin", "browse.exe"));
      await copyFile(join(tmp, "relay", "package", "package.json"), join(dest, "package.json"));
      manifest.relay = meta.version;
      await save();
    }
    if (want.cli) {
      const meta = await npmRelease("@opencode/browse", repair ? manifest.cli ?? manifest.relay : undefined);
      const tgz = join(tmp, "cli.tgz");
      await download(meta.tarball, tgz);
      await verifyDownload(`@opencode/browse@${meta.version}`, tgz, meta.integrity);
      await extractTgz(tgz, join(tmp, "cli"));
      await copyFile(join(tmp, "cli", "package", "dist", "cli.mjs"), join(dir, "cli.mjs"));
      manifest.cli = meta.version;
    }
    const missing = await missingParts(dir);
    if (missing.length) throw new Error("Missing files: " + incomplete(dir, missing).missing.join(", ") + ". Check antivirus quarantine.");
    manifest.installedAt = new Date().toISOString();
    await save();
    return manifest;
  } catch (error) {
    if (error.code === "ENOENT") throw new Error("A browser file disappeared during installation. Check antivirus quarantine. " + error.message);
    throw error;
  } finally {
    await rm(tmp, { recursive: true, force: true });
  }
}

export async function installBrowse(dir) {
  await mkdir(dir, { recursive: true });
  return fetchParts(dir, { bun: true, relay: true, cli: true });
}

export async function repairBrowse(dir) {
  const missing = await missingParts(dir);
  return fetchParts(dir, Object.fromEntries(missing.map(part => [part, true])), true);
}

export async function checkBrowseUpdate(dir) {
  const missing = await missingParts(dir);
  if (missing.length) return incomplete(dir, missing);
  const manifest = await readManifest(dir);
  if (!manifest) throw new Error("browse is not installed in this folder.");
  const [cli, relay] = await Promise.all([npmRelease("@opencode/browse"), npmRelease("@opencode/browse-windows-x64")]);
  return { current: manifest.cli, latest: cli.version, updateAvailable: cli.version !== manifest.cli || relay.version !== manifest.relay };
}

export async function updateBrowse(dir) {
  const manifest = await readManifest(dir);
  if (!manifest) throw new Error("browse is not installed in this folder.");
  const [cli, relay] = await Promise.all([npmRelease("@opencode/browse"), npmRelease("@opencode/browse-windows-x64")]);
  return fetchParts(dir, { bun: false, cli: cli.version !== manifest.cli, relay: relay.version !== manifest.relay });
}

export async function restartBrowseRelay(dir) {
  await stopBrowse(dir);
}

// The relay bakes OPENCODE_BROWSER_TOOLS at startup; `browse restart` re-reads it from env.
// Also revives a dead relay (endpoint unreachable) on session start, with a restart backoff.
let lastRelayRestart = 0;
async function relayAlive() {
  try {
    await fetch("http://127.0.0.1:19988/", { signal: AbortSignal.timeout(1500) });
    return true; // any HTTP response means the relay is up
  } catch { return false; }
}
async function startRelay(dir, command, env) {
  const relay = join(dir, parts.relay);
  const child = spawn(relay, [command], { detached: true, stdio: "ignore", env });
  await once(child, "spawn");
  child.unref();
}

export async function ensureRelayMode(dir, tools) {
  const manifest = await readManifest(dir);
  if (!manifest) return;
  const modeChanged = manifest.relayTools !== tools;
  const alive = await relayAlive();
  if (!modeChanged && alive) return;
  if (!alive && Date.now() - lastRelayRestart < 30_000) return; // crash-loop guard
  lastRelayRestart = Date.now();
  await startRelay(dir, modeChanged ? "restart" : "serve", { ...process.env, OPENCODE_BROWSER_TOOLS: tools });
  if (modeChanged) {
    manifest.relayTools = tools;
    await writeFile(join(dir, "browse.json"), JSON.stringify(manifest, null, 2) + "\n");
  }
}

export async function browseStatus(dir, tools = "plain") {
  const manifest = await readManifest(dir);
  const missing = await missingParts(dir);
  if (missing.length && (manifest || missing.length < Object.keys(parts).length)) return incomplete(dir, missing);
  if (!manifest) return { installed: false, extensionUrl: EXTENSION_URL };
  const env = { ...process.env, OPENCODE_BROWSER_TOOLS: tools };
  // Keep a persistent relay (detached) so the extension can connect beyond this call;
  // a relay tied to a short-lived cli process exits before the extension reconnects.
  try {
    await startRelay(dir, "serve", env);
  } catch (error) {
    if (error.code === "ENOENT") return incomplete(dir, ["relay"]);
    throw error;
  }
  const read = async () => {
    const { stdout } = await exec(join(dir, "bun.exe"), [join(dir, "cli.mjs"), "status", "--json"], { timeout: 20000, env });
    return JSON.parse(stdout);
  };
  // The paired extension's service worker needs a few seconds to reconnect to a fresh
  // relay; wait (bounded) for it instead of reporting a stale "not connected".
  let live = null;
  for (let i = 0; i < 8; i++) {
    try { live = await read(); } catch { /* relay starting */ }
    if (live?.["extension"]?.["connected"] === true) break;
    await new Promise(resolve => setTimeout(resolve, 1000));
  }
  return { installed: true, dir, versions: manifest, live, extensionUrl: EXTENSION_URL };
}

export function pairBrowse(dir) {
  return new Promise((resolve, reject) => {
    const child = spawn(join(dir, "bun.exe"), [join(dir, "cli.mjs"), "pair"], { stdio: ["ignore", "pipe", "pipe"] });
    let out = "";
    const timer = setTimeout(() => { child.kill(); reject(new Error("Pairing did not produce a code in time.")); }, 20000);
    child.stdout.on("data", chunk => {
      out += chunk;
      const m = out.match(/Pairing code:\s*([A-Z0-9-]+)/);
      if (m) { clearTimeout(timer); child.stdout.removeAllListeners("data"); child.unref(); resolve(m[1]); }
    });
    child.on("error", e => { clearTimeout(timer); reject(e); });
    child.on("exit", code => { if (code) { clearTimeout(timer); reject(new Error("browse pair exited: " + code)); } });
  });
}

export async function setBrowseSettings(dir, changes) {
  const { stdout } = await exec(join(dir, "bun.exe"), [join(dir, "cli.mjs"), "settings", `--set=${JSON.stringify(changes)}`], { timeout: 30000 });
  return JSON.parse(stdout);
}

async function readMcpConfig(path) {
  try {
    const value = JSON.parse(await readFile(path, "utf8"));
    const servers = value?.mcpServers ?? {};
    if (value && typeof value === "object" && !Array.isArray(value)
        && typeof servers === "object" && !Array.isArray(servers)) return value;
  } catch (error) {
    if (error.code === "ENOENT") return {};
  }
  throw new Error("Unable to read mcp.json. It was not changed.");
}

async function addBrowseMcp(directory, dir, tools, onlyMissing) {
  const path = join(directory, "mcp.json");
  return withMcpConfigLock(path, async () => {
    const value = await readMcpConfig(path).catch(error => {
      if (onlyMissing) return null;
      throw error;
    });
    if (!value || (onlyMissing && value.mcpServers?.browse)) return false;
    value.mcpServers ??= {};
    value.mcpServers.browse = {
      command: join(dir, "bun.exe"),
      args: [join(dir, "cli.mjs"), "mcp"],
      env: { OPENCODE_BROWSER_TOOLS: tools === "execute" ? "execute" : "plain" },
      exposure: "direct",
    };
    await writeJsonAtomically(path, value);
    return true;
  });
}

export async function writeBrowseMcp(directory, dir, tools) {
  await addBrowseMcp(directory, dir, tools, false);
}

export async function ensureBrowseMcp(directory, dir, tools) {
  try { await access(join(dir, "cli.mjs")); } catch { return false; }
  return addBrowseMcp(directory, dir, tools, true).catch(error => {
    if (error.code === "ELOCKED") return false;
    throw error;
  });
}

export async function removeBrowseMcp(directory) {
  const path = join(directory, "mcp.json");
  await withMcpConfigLock(path, async () => {
    const value = await readMcpConfig(path);
    if (!value.mcpServers?.browse) return;
    delete value.mcpServers.browse;
    await writeJsonAtomically(path, value);
  });
}