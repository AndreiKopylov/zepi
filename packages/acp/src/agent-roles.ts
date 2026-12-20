import { readFile, readdir } from "node:fs/promises";
import { join } from "node:path";
import type { ExtensionUIContext } from "@earendil-works/pi-coding-agent";
import {builtins, changeRole, discoverAgentRoles, parseAgentRole, revision, roleSource, validName} from "../../runtime/src/pi/agent-roles.mjs";
export {discoverAgentRoles, parseAgentRole, type AgentRole} from "../../runtime/src/pi/agent-roles.mjs";

export async function manageAgentRoles(agentDir: string, argument: string, ui?: ExtensionUIContext, signal?: AbortSignal) {
  const {roles, errors, revisions} = await discoverAgentRoles(agentDir);
  const directory = join(agentDir, "agents");
  const files: string[] = await readdir(directory, {encoding: "utf8"}).catch(error => {if (error.code === "ENOENT") return []; throw error;});
  const removalLabel = (name: string) => builtins.some(r => r.name === name) ? `Reset ${name}` : `Delete ${name}`;
  if (!argument && !ui) return [...roles.map(r => `- ${r.name}${r.enabled === false ? " (disabled)" : ""}: ${r.description} (${r.tools.join(", ")})`), ...errors].join("\n");
  const selected = argument || await ui?.select("Global agents", ["List agents", "Create agent", ...roles.map(r => `Edit ${r.name}`),
    ...roles.filter(r => files.includes(`${r.name}.md`)).map(r => removalLabel(r.name))]);
  if (!selected) return "Agent configuration cancelled.";
  if (selected === "List agents" || selected === "list") return [...roles.map(r => `- ${r.name}${r.enabled === false ? " (disabled)" : ""}: ${r.description} (${r.tools.join(", ")}; model: ${r.model || "inherit"}; thinking: ${r.thinking || "inherit"})`), ...errors].join("\n");
  if (!ui) throw new Error("Editing global agents requires the native agent form.");
  const removal = /^(delete|reset)\s+([a-z][a-z0-9_-]{0,63})$/i.exec(selected);
  if (removal) {
    const name = removal[2]!, path = join(directory, `${name}.md`);
    const isBuiltin = builtins.some(r => r.name === name);
    if (!files.includes(`${name}.md`)) throw new Error("This role has no custom configuration to remove.");
    const original = await readFile(path, "utf8");
    if (!await ui.confirm(`${isBuiltin ? "Reset" : "Delete"} agent ${name}?`, isBuiltin
      ? "Restore the built-in role for future delegations. Running agents keep their current configuration."
      : "Remove this global role from future delegations. Running agents and existing task history are preserved.")) return "Agent configuration cancelled.";
    signal?.throwIfAborted();
    await changeRole(agentDir, name, revision(original), null, signal);
    return `${isBuiltin ? "Reset" : "Deleted"} global agent ${name}. Running agents and task history are unchanged.`;
  }
  const role = roles.find(r => r.name === selected.replace(/^Edit /, ""));
  if (!role && selected !== "Create agent" && selected !== "new") throw new Error(`Unknown agent: ${selected}.`);
  const name = role?.name || await ui.input("Create a global agent", "lowercase-agent-name");
  if (!name) return "Agent configuration cancelled.";
  if (!validName(name)) throw new Error("Invalid agent name.");
  if (!role && roles.some(r => r.name === name)) throw new Error("This agent already exists. Choose Edit to change it.");
  const path = join(directory, `${name}.md`);
  const readCurrent = () => readFile(path, "utf8").catch(error => {if (error.code === "ENOENT") return undefined; throw error;});
  const original = await readCurrent();
  if (role && revision(original) !== (revisions.get(name) ?? null)) throw new Error("This agent changed while the menu was open. Reopen it to keep the latest changes.");
  if (!role && original !== undefined) throw new Error("This agent already exists. Repair its file before editing.");
  const source = await ui.editor(`Global agent · ${name}`, original ?? roleSource(role ?? {name, description: "Describe this agent", tools: ["read"], systemPrompt: "Describe the assigned role and expected result."}));
  if (source === undefined) return "Agent configuration cancelled.";
  const parsed = parseAgentRole(source);
  if (parsed.name !== name) throw new Error("Keep the agent name unchanged. Create a new agent to use another name.");
  signal?.throwIfAborted();
  await changeRole(agentDir, name, revision(original), source, signal);
  return `Saved global agent ${name}. New delegations use this configuration; running agents keep their current configuration.`;
}
