import { type Stream } from "@agentclientprotocol/sdk";
import type { AgentSession } from "@earendil-works/pi-coding-agent";
import { PiAcpAgent } from "./agent.js";
import { type PiAcpDeps } from "./deps.js";
export { PiAcpAgent } from "./agent.js";
export interface RunAcpOptions {
    deps?: Partial<PiAcpDeps>;
    stream?: Stream;
    copySession?: (source: string, directory: string, messageId: string | null | undefined, signal: AbortSignal,
        pi: AgentSession | undefined, checkSource: () => void, sourceTitle?: string) => Promise<{id: string; title: string; draft?: string} | undefined>;
}
export declare function runAcp(options?: RunAcpOptions): Promise<{
    connection: import("@agentclientprotocol/sdk").AgentConnection;
    agent: PiAcpAgent;
}>;
//# sourceMappingURL=server.d.ts.map