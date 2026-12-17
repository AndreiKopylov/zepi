export declare const TURN_RECORD: "zepi.turn.v1";
export interface TurnState {
    version: number;
    id?: string;
    status: "idle" | "running" | "completed" | "failed" | "cancelled" | "interrupted";
    modelTokensPerSecond?: number;
}
type TurnOutcome = {response: {stopReason: string}} | {error: unknown};
export declare function savedTurnState(entries: readonly unknown[]): TurnState;
export declare function lastCompletedRate(entries: readonly unknown[]): number | undefined;
export declare function settledTurnState(id: string, outcome: TurnOutcome, messages?: readonly unknown[]): TurnState;
export declare function terminalTurnStatus(outcome: TurnOutcome): TurnState["status"];
