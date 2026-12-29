import { constants } from "node:fs";
import { copyFile, mkdir, mkdtemp, readFile, rm } from "node:fs/promises";
import { extname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { getChangelogPath } from "../node_modules/@earendil-works/pi-coding-agent/dist/config.js";
import type { AgentSession } from "@earendil-works/pi-coding-agent";

export async function exportPiSession(pi: AgentSession, argument: string, agentDir: string) {
  const directory = join(agentDir, "exports");
  await mkdir(directory, {recursive: true});
  const quoted = /^(["'])([\s\S]*)\1$/.exec(argument);
  const requested = quoted?.[2] ?? argument;
  const destination = requested
    ? resolve(pi.sessionManager.getCwd(), requested)
    : join(directory, `${pi.sessionId}-${Date.now()}.html`);
  const extension = extname(destination).toLowerCase();
  if (extension !== ".html" && extension !== ".jsonl") throw new Error("Export path must end in .html or .jsonl.");
  const temporary = await mkdtemp(join(directory, ".export-"));
  try {
    const output = join(temporary, `session${extension}`);
    if (extension === ".jsonl") pi.exportToJsonl(output);
    else await pi.exportToHtml(output);
    // Do not overwrite source files or earlier exports. COPYFILE_EXCL also
    // closes the existence-check race and rejects an existing symlink target.
    await copyFile(output, destination, constants.COPYFILE_EXCL);
    const href = pathToFileURL(destination).href;
    const shown = destination.replace(/[\\[\]]/g, "\\$&");
    return `Session exported to [${shown}](<${href}>).`;
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "EEXIST") throw new Error("Export destination already exists. Choose a new filename.");
    throw error;
  } finally { await rm(temporary, {recursive: true, force: true}); }
}

export async function piChangelog() {
  const source = await readFile(getChangelogPath(), "utf8");
  const sections = source.split(/(?=^## )/m);
  return sections.slice(0, 4).join("").trim();
}
