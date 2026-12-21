import type { AgentSession, ToolInfo, ToolDefinition } from "@earendil-works/pi-coding-agent";

import {createToolNameMatcher, validAgentToolSelector} from "../../runtime/src/pi/agent-roles.mjs";
const mcpPath = "<inline:agentprism-pi-acp-mcp>";
const discovery = new Map([['codemode', 'builtin:codemode'], ['tool_search', 'builtin:tool-search']]);
const isShell = (name: string) => name === "bash" || name === "powershell";

export function availableAgentTools(tools: ToolInfo[]): ToolInfo[] {
  return tools.filter(tool => isShell(tool.name)
    ? tool.sourceInfo.path === "builtin:" + tool.name || tool.sourceInfo.source === "sdk" ||
      (tool.name === "bash" && tool.sourceInfo.path === "<inline:agentprism-pi-acp-control>")
    : discovery.get(tool.name) === tool.sourceInfo.path || tool.sourceInfo.source !== "builtin"
    && !tool.sourceInfo.path.startsWith("builtin:") && !tool.sourceInfo.path.startsWith("<builtin:")
    && tool.sourceInfo.path !== "<inline:agentprism-pi-acp-control>");
}

export function inheritedAgentTools(session: AgentSession): string[] {
  const active = new Set(session.getActiveToolNames());
  return availableAgentTools(session.getAllTools())
    .filter(tool => tool.exposure !== "hidden" &&
      (active.has(tool.name) || tool.exposure === "codemode" || tool.exposure === "deferred"))
    .map(tool => tool.name);
}

/** Resolve against the current pi registry, including extensions loaded on reload. */
export function resolveAgentTools(selectors: string[] | undefined, tools: ToolInfo[], requireMatches = true): string[] {
  const available = availableAgentTools(tools);
  if (!selectors) return available.map(tool => tool.name);
  const result = new Set<string>();
  for (const selector of selectors) {
    if (!validAgentToolSelector(selector)) throw new Error(`Invalid agent tool selector: ${selector}.`);
    const matches = available.filter(tool => {
      if (selector === "extensions") return !tool.sourceInfo.path.startsWith("<") && !tool.sourceInfo.path.startsWith('builtin:');
      if (selector === "mcp") return tool.sourceInfo.path === mcpPath;
      if (selector === "browser") return tool.sourceInfo.path === mcpPath && tool.name.startsWith("mcp__browse__");
      if (selector.startsWith("mcp:")) return tool.sourceInfo.path === mcpPath && tool.name.startsWith(`mcp__${selector.slice(4)}__`);
      if (selector === "read") return ["read", "find", "grep", "ls"].includes(tool.name) && tool.sourceInfo.source === "sdk";
      return tool.name === selector.replace(/^tool:/, "");
    });
    if (requireMatches && !matches.length && (selector.startsWith("tool:") || selector.startsWith("mcp:"))) {
      throw new Error(`Agent tool ${selector} is unavailable. Enable its plugin or MCP server in Extensions, or update the role.`);
    }
    matches.forEach(tool => result.add(tool.name));
  }
  return [...result];
}

/** pi owns declarations and discovery; the role restricts every way of calling a tool. */
export function installAgentToolPolicy(session: AgentSession, selectors: string[]|undefined, filter: (tool:ToolInfo)=>boolean, inherited?: string[]) {
  const parentTools = selectors?.includes("inherit") ? new Set(inherited ?? []) : undefined;
  const allTools = session.getAllTools.bind(session);
  let allowed = new Set<string>();
  let previous = new Map<string,string>();
  const exposures = new WeakMap<ToolDefinition, ToolDefinition['exposure']>();
  const pending = new Set<string>();
  let defaults = new Set<string>();
  let refreshing=false;
  let lastActive = new Set<string>();
  type McpDefinition = ToolDefinition & {zepiMcpExposure?:string; zepiMcpAutoEnableCodemode?:boolean};
  const definition = (name:string) => session.getToolDefinition(name) as McpDefinition|undefined;
  const readDefaults=()=>{
    const next=new Set((session.settingsManager.getDefaultTools()??[])
      .filter(name=>!name.startsWith('-')).map(name=>name.replace(/^\+/,'')));
    for(const name of next)if(!defaults.has(name)&&!definition(name))pending.add(name);
    defaults=next;
  };
  const refresh = (reset = false) => {
    if(refreshing)return;
    refreshing=true;
    try {
      const currentActive = new Set(session.getActiveToolNames());
      if ([...lastActive].some(name => allowed.has(name) && !currentActive.has(name))) pending.clear();
      const known=allTools();
      // Tool definitions belong to the SDK/resource-loader inputs. Exposure is
      // the public pi control for both model declarations and nested discovery.
      for(const info of known) {
        const tool=definition(info.name);if(!tool)continue;
        if(exposures.has(tool))tool.exposure=exposures.get(tool);
        else exposures.set(tool,tool.exposure);
      }
      const tools=allTools();
      allowed = parentTools
        ? new Set(availableAgentTools(tools).map(tool => tool.name).filter(name => parentTools.has(name)))
        : new Set(resolveAgentTools(selectors, tools, reset));
      const configured = createToolNameMatcher([...defaults]);
      for (const tool of tools) {
        if (!filter(tool) || (!parentTools && isShell(tool.name) && !configured(tool.name))) {
          allowed.delete(tool.name);
        }
      }
      const automatic=new Set<string>();
      for(const tool of tools.filter(tool=>allowed.has(tool.name))) {
        const config=definition(tool.name);
        const exposure=config?.zepiMcpExposure??tool.exposure;
        if(exposure==='codemode'&&config?.zepiMcpAutoEnableCodemode!==false)automatic.add('codemode');
        if(exposure==='deferred')automatic.add('tool_search');
      }
      for(const name of automatic) {
        if(tools.some(tool=>tool.name===name&&tool.sourceInfo.path===discovery.get(name)))allowed.add(name);
        else automatic.delete(name);
      }
      const active=new Set(session.getActiveToolNames().filter(name=>allowed.has(name)));
      for(const tool of tools) {
        const config=definition(tool.name);
        if(!allowed.has(tool.name)) {if(config)config.exposure='hidden';continue;}
        if(!['direct','model-only'].includes(tool.exposure))continue;
        if(tool.name === 'subagent' && previous.get(tool.name) === 'hidden') active.add(tool.name);
        if(pending.has(tool.name)){active.add(tool.name);pending.delete(tool.name);}
        if(!selectors || !reset&&['direct','model-only'].includes(previous.get(tool.name)??''))continue;
        if(parentTools || tool.sourceInfo.source==='sdk'||selectors.includes(`tool:${tool.name}`)||config?.defaultActive!==false)active.add(tool.name);
      }
      for(const name of automatic)active.add(name);
      previous=new Map(tools.map(tool=>[tool.name,allowed.has(tool.name) ? tool.exposure : 'hidden']));
      session.setActiveToolsByName([...active]);
      lastActive = new Set(session.getActiveToolNames());
    } finally {refreshing=false;}
  };
  // Observe public prompt/command and tool-call boundaries. Never replace the
  // extension runtime's internal refreshTools/setActiveTools implementation.
  const policy={allows:(name:string)=>allowed.has(name),changed:()=>{readDefaults();refresh();},
    registered:()=>refresh(),reset:()=>{readDefaults();refresh(true);}};
  Object.defineProperty(session,Symbol.for('zepi.pi.tools'),{value:policy});
  // pi 1.6 registers MCP tools in the background; the strict role check runs at the
  // first prompt, inside the adapter's MCP turn boundary (see server.ts).
  readDefaults();refresh(false);
  return policy;
}
