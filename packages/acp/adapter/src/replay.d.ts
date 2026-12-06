import type { SessionUpdate } from "@agentclientprotocol/sdk";
import type { SessionEntry } from "@earendil-works/pi-coding-agent";
export declare function commandOutputUpdate(entryId: string, data: {command: string; output: string; status: string}, supportsCompaction: boolean): SessionUpdate;
export declare function replayEntry(entry: SessionEntry, supportsCompaction?: boolean): SessionUpdate[];
//# sourceMappingURL=replay.d.ts.map