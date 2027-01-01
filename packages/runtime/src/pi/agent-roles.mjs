import { mkdir, readFile, readdir, rename, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { createHash, randomUUID } from "node:crypto";
import {createToolNameMatcher, parseFrontmatter} from "./embed.mjs";
import lockfile from "proper-lockfile";

export class RoleError extends Error {}
export const revision = source => source === undefined ? null : createHash("sha256").update(source).digest("hex");
export const zepiDefaultTools = ["read", "edit", "write", "find", "grep", "ls", "bash"];
const piTools = [...zepiDefaultTools, "powershell", "codemode"];
const groups = ["browser", "extensions", "mcp"];

export {createToolNameMatcher};
export function validAgentToolSelector(value) {
  return value === "subagent" || value === "inherit" || piTools.includes(value) || groups.includes(value) || /^(?:tool|mcp):[A-Za-z0-9_.-]+$/.test(value);
}

export const builtins = [
  {name: "scout", description: "Inspect code and gather references", tools: ["read"], systemPrompt: "Inspect the assigned code. Return verified findings with file references. Do not modify files."},
  {name: "reviewer", description: "Review correctness and risks", tools: ["read"], systemPrompt: "Review the assigned changes. Prioritize actionable defects with file references. Separate verified defects from suggestions."},
  {name: "worker", description: "Implement changes in native editor buffers", tools: ["inherit"], systemPrompt: "Complete the assigned implementation. Read before editing. Preserve user edits; if a write conflicts, re-read and reconcile. Verify changes with the available tools."},
  {name: "verifier", description: "Verify current buffers in a test browser", tools: ["read", "browser"], systemPrompt: "Verify the assigned behavior using current buffers and browser observations. Report criteria and actual observations. Stop test resources when finished. Do not claim unobserved success."},
];
export const validName = (name) => /^[a-z][a-z0-9_-]{0,63}$/.test(name);
export function parseAgentRole(source) {
  const {frontmatter: f, body} = parseFrontmatter(source);
  if (typeof f.name !== "string" || !validName(f.name)) throw new RoleError("Agent name must use lowercase letters, numbers, underscores or hyphens.");
  if (typeof f.description !== "string" || !f.description.trim()) throw new RoleError("Agent description is required.");
  const selected = f.tools === undefined ? ["read"] : typeof f.tools === "string" ? f.tools.split(",").map(v => v.trim()) : f.tools;
  if (!Array.isArray(selected) || !selected.length || selected.some(t => typeof t !== "string" || !validAgentToolSelector(t))) {
    throw new RoleError(`Agent tools must be a nonempty list of inherit, ${[...piTools, ...groups].join(", ")}, tool:<name>, or mcp:<server>.`);
  }
  if (selected.includes("inherit") && selected.length !== 1) throw new RoleError("Use inherit alone or choose explicit tools.");
  if (f.model !== undefined && (typeof f.model !== "string" || !f.model.trim())) throw new RoleError("Agent model must be a configured provider/model ID.");
  if (f.thinking !== undefined && !["off", "minimal", "low", "medium", "high", "xhigh", "max"].includes(f.thinking)) throw new RoleError("Invalid agent thinking level.");
  if (f.enabled !== undefined && typeof f.enabled !== "boolean") throw new RoleError("Invalid agent enabled flag.");
  if (!body.trim()) throw new RoleError("Agent instructions are required below the frontmatter.");
  return {...(f.enabled === false ? {enabled:false} : {}), name: f.name, description: f.description, tools: [...new Set(selected)], model: f.model,
    thinking: f.thinking, systemPrompt: body.trim()};
}
export async function discoverAgentRoles(agentDir) {
  const roles = new Map(builtins.map(role => [role.name, {...role, tools: [...role.tools]}]));
  const errors = [];
  const revisions = new Map();
  const directory = join(agentDir, "agents");
  for (const file of await readdir(directory, {withFileTypes: true}).catch(error => {
    if (error.code === "ENOENT") return [];
    throw error;
  })) {
    if (!file.isFile() || !file.name.endsWith(".md")) continue;
    try {
      const source = await readFile(join(directory, file.name), "utf8");
      const role = parseAgentRole(source);
      if (file.name !== `${role.name}.md`) throw new RoleError("Filename must match the agent name.");
      revisions.set(role.name, revision(source));
      roles.set(role.name, role);
    } catch (error) {
      roles.delete(file.name.slice(0, -3));
      errors.push(`${file.name}: ${error instanceof Error ? error.message : String(error)}`);
    }
  }
  return {roles: [...roles.values()], errors, revisions};
}
export function roleSource(role) {
  return `---\nname: ${role.name}\ndescription: ${JSON.stringify(role.description)}\ntools: [${role.tools.map(t => JSON.stringify(t)).join(", ")}]\n${role.enabled === false ? "enabled: false\n" : ""}${role.model ? `model: ${JSON.stringify(role.model)}\n` : ""}${role.thinking ? `thinking: ${role.thinking}\n` : ""}---\n${role.systemPrompt}\n`;
}

async function readOptional(path) {
  try { return await readFile(path, 'utf8'); }
  catch (error) { if (error.code !== 'ENOENT') throw error; }
}

async function changeFile(path, expected, source, signal) {
  const release = await lockfile.lock(path, {realpath:false, stale:10_000, retries:0})
    .catch(() => { throw new RoleError('Another edit is in progress. Try again.'); });
  const temporary = `${path}.${randomUUID()}.tmp`;
  try {
    if (revision(await readOptional(path)) !== expected) throw new RoleError('Configuration changed while the form was open. Refresh and retry.');
    signal?.throwIfAborted();
    if (source === null) return await rm(path);
    await writeFile(temporary, source, {flag:'wx', mode:0o600});
    signal?.throwIfAborted();
    await rename(temporary, path);
  } finally { await release(); await rm(temporary, {force:true}); }
}

export async function changeRole(dir, name, expected, source, signal) {
  if (typeof name !== 'string' || !validName(name)) throw new RoleError('Invalid agent name.');
  if (source !== null && parseAgentRole(source).name !== name) throw new RoleError('Agent name mismatch.');
  await mkdir(join(dir, 'agents'), {recursive:true, mode:0o700});
  await changeFile(join(dir, 'agents', `${name}.md`), expected, source, signal);
}

function policy(value) {
  const {strategy, parallel, model, thinking} = value;
  if (!['off','manual','auto','proactive'].includes(strategy) || !Number.isInteger(parallel) || parallel < 1 || parallel > 4 ||
      (model !== undefined && (typeof model !== 'string' || !model.trim())) ||
      (thinking !== undefined && !['off','minimal','low','medium','high','xhigh','max'].includes(thinking))) {
    throw new RoleError('Invalid delegation settings.');
  }
  return {strategy, parallel, model, thinking};
}

export async function delegationConfig(dir) {
  const source = await readOptional(join(dir, 'subagents.json'));
  if (source === undefined) return {strategy:'auto', parallel:4, revision:null};
  try { return {...policy(JSON.parse(source)), revision:revision(source)}; }
  catch { return {strategy:'off', parallel:4, invalid:true, revision:revision(source)}; }
}

export async function agentSettings(dir, defaults = zepiDefaultTools) {
  const {roles, errors, revisions} = await discoverAgentRoles(dir);
  const configured = piTools.filter(createToolNameMatcher(defaults)).map(name => name === "read" ? "tool:read" : name);
  return {policy:await delegationConfig(dir), tools:["inherit", ...configured, ...groups], errors,
    roles:roles.map(role => ({...role, builtin:builtins.some(r => r.name === role.name), revision:revisions.get(role.name) ?? null}))};
}

export async function updateAgentSettings(dir, request, providers) {
  const {operation, value, expected} = request;
  if (operation === 'subagent-remove') {
    if (!expected) throw new RoleError('No saved role to remove.');
    return changeRole(dir, request.name, expected, null);
  }
  const disabling = operation === 'subagent-policy' ? value.strategy === 'off' : value.enabled === false;
  if (value.model && !disabling) {
    const models = providers.flatMap(p => p.models.filter(m => `${p.id}/${m.id}` === value.model || m.id === value.model));
    if (models.length !== 1) throw new RoleError('Choose an available model or Inherit.');
    if (value.thinking && !models[0].thinkingLevels.includes(value.thinking)) throw new RoleError('Unsupported thinking level for this model.');
  }
  if (operation === 'subagent-policy') {
    return changeFile(join(dir, 'subagents.json'), expected, JSON.stringify(policy(value), null, 2) + '\n');
  }
  if (typeof value.name !== "string" || !validName(value.name) || typeof value.description !== 'string' || typeof value.systemPrompt !== 'string' || !Array.isArray(value.tools)) {
    throw new RoleError('Provide a lowercase role name, description, tools and instructions.');
  }
  if (value.enabled !== undefined && typeof value.enabled !== "boolean") throw new RoleError("Invalid agent enabled flag.");
  if (request.create && builtins.some(r => r.name === value.name)) throw new RoleError('This role already exists. Choose Edit.');
  await changeRole(dir, value.name, expected, roleSource(value));
}
