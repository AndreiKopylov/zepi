import type { BeforeAgentStartEvent, Extension } from "@earendil-works/pi-coding-agent";

export function accessPolicy(delegation = () => ""): Extension {
  const path = "<inline:zepi-access>";
  return {
    path, resolvedPath: path, sourceInfo: { path, source: "inline", scope: "user", origin: "top-level" },
    handlers: new Map([["before_agent_start", [async (raw: unknown) => {
      const event = raw as BeforeAgentStartEvent;
      const instructions = delegation();
      if (instructions) event.systemPromptOptions.appendSystemPrompt += "\n" + instructions;
      event.systemPromptOptions.appendSystemPrompt += "\nZepi chat and the composer use the pi theme, separate from the Zed editor theme. In Settings > AI > Appearance, choose Color theme or use Edit Theme JSON to open the active theme in Zepi (the current light or dark variant in Automatic mode). Use Open Themes Folder and Refresh to add themes.";
      if (process.platform === "win32") {
        event.systemPromptOptions.appendSystemPrompt += '\nZepi browse is optional. Prefer browse MCP tools when available. In Settings > Browser, use Install browse if absent or Generate pairing code to connect another Chromium browser via the browse extension (Options > Pair with a code). If CLI is needed, verify both files in the configured browse folder shown there, then use PowerShell: & "$dir\\bun.exe" "$dir\\cli.mjs" status. Never launch cli.mjs directly.';
      }
      event.systemPromptOptions.appendSystemPrompt += "\nFile references in replies and subagent reports must be clickable Markdown links, not inline code or plain text. Use the complete filename including its extension in the label and the exact project-relative path in the target (file:/// URL for external files). Never abbreviate either with ... or …, even in lists or repeated references.\nFor a specific location, include #L<line> or #L<start>-L<end> in the target. Give each separate range its own link. Preserve these links when summarizing subagent findings. If a path is incomplete, verify it before linking; do not guess.\nExample: [WidgetStore.cs:4-7](src/Widgets/WidgetStore.cs#L4-L7), [WidgetStore.cs:16-22](src/Widgets/WidgetStore.cs#L16-L22), [SaveWidgetCommand.cs:9](src/Widgets/SaveWidgetCommand.cs#L9).";
    }]]]),
    tools: new Map(), messageRenderers: new Map(), commands: new Map(), flags: new Map(), shortcuts: new Map(),
  };
}