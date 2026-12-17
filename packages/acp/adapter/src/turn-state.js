// Zepi-owned turn evidence. pi remains unchanged; only its public journal API is used.
import {assistantMessages} from "./usage.js";

export const TURN_RECORD = "zepi.turn.v1";

export function savedTurnState(entries) {
    // Inspect the selected branch, never a result from a sibling branch. Sidecars,
    // usage records and UI notifications do not change a turn's terminal state.
    const boundary = entries.findLastIndex(entry => entry.type === "custom" && entry.customType === TURN_RECORD);
    if (boundary >= 0 && entries[boundary].data?.status === "running") {
        // A pi message or plugin command result is earlier than ACP cleanup and
        // settlement. An unfinished boundary wins over all intermediate results.
        const data = entries[boundary].data;
        return {version: 1, id: typeof data.id === "string" ? data.id : undefined, status: "interrupted"};
    }
    for (const entry of [...entries].reverse()) {
        if (entry.type === "custom" && entry.customType === TURN_RECORD) {
            const data = entry.data;
            if (data?.version !== 1 || typeof data.id !== "string" ||
                !["running", "completed", "cancelled", "failed"].includes(data.status))
                return {version: 1, status: "interrupted"};
            return {...data, status: data.status === "running" ? "interrupted" : data.status};
        }
        if (entry.type === "custom" && ["zepi.command.v1", "zepi.command.result.v1"].includes(entry.customType)) {
            return {version: 1, id: entry.id, status: entry.data?.status === "completed" ? "completed"
                : entry.data?.status === "cancelled" ? "cancelled" : "failed"};
        }
        if (entry.type === "custom" && entry.customType === "zepi.command.input.v1")
            return {version: 1, id: entry.id, status: "interrupted"};
        if (entry.type === "message") {
            // A message can precede tools or cleanup. Legacy history has no ACP
            // settlement evidence; retain failure/cancellation, otherwise unknown.
            const reason = entry.message?.stopReason;
            return {version: 1, id: entry.id, status: reason === "error" ? "failed"
                : reason === "aborted" ? "cancelled" : "interrupted"};
        }
    }
    return {version: 1, status: "idle"};
}

export function settledTurnState(id, outcome, messages = []) {
    const state = {version: 1, id, status: terminalTurnStatus(outcome)};
    if (state.status !== "completed") return state;

    let tokens = 0;
    let elapsedMs = 0;
    for (const {usage, durationMs} of assistantMessages(messages)) {
        const output = usage?.output;
        if (!Number.isSafeInteger(output) || output <= 0 || !Number.isFinite(durationMs) || durationMs <= 0) continue;
        tokens += output;
        elapsedMs += durationMs;
    }
    const rate = Math.round(tokens * 1000 / elapsedMs);
    if (tokens > 0 && Number.isFinite(elapsedMs) && Number.isSafeInteger(rate)) state.modelTokensPerSecond = rate;
    return state;
}

export function lastCompletedRate(entries) {
    for (let i = entries.length - 1; i >= 0; i--) {
        const entry = entries[i];
        if (entry.type === "custom" && entry.customType === TURN_RECORD && entry.data?.status === "completed"
            && Number.isSafeInteger(entry.data.modelTokensPerSecond)) return entry.data.modelTokensPerSecond;
    }
    return undefined;
}

export function terminalTurnStatus(outcome) {
    if (!("response" in outcome)) return "failed";
    return outcome.response.stopReason === "end_turn" ? "completed"
        : outcome.response.stopReason === "cancelled" ? "cancelled" : "failed";
}
