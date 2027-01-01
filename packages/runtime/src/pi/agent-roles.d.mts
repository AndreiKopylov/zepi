export interface AgentRole {
  name: string;
  description: string;
  tools: string[];
  enabled?: boolean;
  model?: string;
  thinking?: "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max";
  systemPrompt: string;
}
export const zepiDefaultTools: string[];
export function createToolNameMatcher(names: string[]): (name: string) => boolean;
export const builtins: AgentRole[];
export function validName(name:string): boolean;
export function validAgentToolSelector(value:string): boolean;
export function parseAgentRole(source:string): AgentRole;
export function roleSource(role:AgentRole): string;
export function discoverAgentRoles(dir:string): Promise<{roles:AgentRole[]; errors:string[]; revisions:Map<string,string>}>;
export function revision(source:string|undefined): string|null;
export function changeRole(dir:string,name:string,expected:string|null,source:string|null,signal?:AbortSignal): Promise<void>;
export interface Delegation {strategy:'off'|'manual'|'auto'|'proactive'; parallel:number; model?:string; thinking?:AgentRole['thinking']}
export function delegationConfig(dir:string): Promise<Delegation>;
