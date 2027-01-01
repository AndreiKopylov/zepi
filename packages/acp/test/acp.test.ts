import assert from "node:assert/strict";
import { test } from "node:test";
import { mkdir, mkdtemp, writeFile, readFile, rm, realpath } from "node:fs/promises";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { client, methods } from "@agentclientprotocol/sdk";
import { startZepiAgent } from "../src/server.ts";
import { getShellConfig } from "@earendil-works/pi-coding-agent";
import { realSleep, type PiAcpDeps } from "../adapter/src/deps.js";
import { ChildProcessRegistrySlot, createTrackedBashOperations } from "../adapter/src/child-process-registry.js";
import { fixtureModel, call, lastToolText } from "./fixture-model.ts";
import { mcpHarness } from "./fixture-mcp-policy.ts";
import { oauthFixture } from "./fixture-mcp.ts";
import { createExtensionCenter } from "../../runtime/src/pi/extensions.mjs";

test("tracked Windows Bash executes multiline commands with the configured environment", {skip: process.platform !== "win32"}, async t => {
  const shell = (() => { try { return getShellConfig(); } catch { return undefined; } })();
  if (shell?.commandTransport !== "env") return t.skip("Git Bash is unavailable");
  const deps = {graceMs: 500, sleep: realSleep};
  const slot = new ChildProcessRegistrySlot(deps);
  const bash = createTrackedBashOperations(slot, shell.shell, deps, () => assert.fail("Bash cleanup failed"));
  const output: Buffer[] = [];
  const result = await bash.exec('printf "%s" "$ZEPI_BASH_FIXTURE"\nprintf " after newline"', process.cwd(), {
    env: {...process.env, ZEPI_BASH_FIXTURE: "fixture"}, timeout: 5, onData: data => output.push(data),
  });
  assert.equal(result.exitCode, 0);
  assert.equal(Buffer.concat(output).toString(), "fixture after newline");
});

test("globally configured MCP tools join the existing ACP bridge and disappear when disabled", {timeout:30_000}, async () => {
  const dir = await realpath(await mkdtemp(join(tmpdir(), "zepi-configured-mcp-")));
  const script = join(dir,"mcp.mjs");
  await writeFile(script, `import readline from 'node:readline';
readline.createInterface({input:process.stdin}).on('line',line=>{
 const r=JSON.parse(line);if(r.id===undefined)return;
 const result=r.method==='initialize'?{protocolVersion:r.params.protocolVersion,capabilities:{tools:{}},serverInfo:{name:'fixture',version:'1'}}:
 r.method==='tools/list'?{tools:[{name:'ping',description:'Ping local fixture',inputSchema:{type:'object',properties:{}}}]}:
 r.method==='tools/call'?{content:[{type:'text',text:'MCP fixture reached'}]}:{};
 process.stdout.write(JSON.stringify({jsonrpc:'2.0',id:r.id,result})+'\\n');
});`);
  await writeFile(join(dir,"settings.json"),JSON.stringify({defaultProvider:"zepi-fixture",defaultModel:"scripted",compaction:{enabled:false}}));
  const center = createExtensionCenter(dir);
  await center.execute({operation:"mcp-save",text:JSON.stringify({mcpServers:{fixture:{command:process.execPath,args:[script],exposure:"direct"}}})});
  const fixture = await fixtureModel(dir,[
    () => call("mcp__fixture__ping"),
    context => {assert.match(lastToolText(context,"mcp__fixture__ping"),/MCP fixture reached/);return "MCP verified.";},
    context => {assert.doesNotMatch(JSON.stringify(context.messages.filter(m=>m.role==="system")),/mcp__fixture__ping/);return "MCP disabled.";},
  ]);
  const toAgent = new TransformStream(), toClient = new TransformStream();
  const server = await startZepiAgent(dir,join(dir,"sessions"),{readable:toAgent.readable,writable:toClient.writable},fixture.runtime);
  const output:string[]=[];
  const connection = client({name:"zepi-mcp-config-test"})
    .onNotification(methods.client.session.update,({params})=>{const u=params.update;if(u.sessionUpdate==="agent_message_chunk"&&u.content.type==="text")output.push(u.content.text);})
    .onRequest(methods.client.session.requestPermission,()=>({outcome:{outcome:"selected",optionId:"allow_once"}}))
    .connect({readable:toClient.readable,writable:toAgent.writable});
  try {
    await connection.agent.request(methods.agent.initialize,{protocolVersion:1,clientCapabilities:{}});
    const a=await connection.agent.request(methods.agent.session.new,{cwd:dir,mcpServers:[]});
    await connection.agent.request(methods.agent.session.prompt,{sessionId:a.sessionId,prompt:[{type:"text",text:"Ping MCP"}]});
    await center.execute({operation:"mcp-toggle",name:"fixture",enabled:false});
    const b=await connection.agent.request(methods.agent.session.new,{cwd:dir,mcpServers:[]});
    await connection.agent.request(methods.agent.session.prompt,{sessionId:b.sessionId,prompt:[{type:"text",text:"Inspect tools"}]});
    assert.match(output.join(""),/MCP verified/);assert.match(output.join(""),/MCP disabled/);assert.equal(fixture.requests(),3);
  } finally {await server.agent.dispose();connection.close();server.connection.close();await rm(dir,{recursive:true,force:true});}
});

test("resume and fork do not wait for deferred MCP connections", {timeout: 20_000}, async () => {
  const h = await mcpHarness({mcpServers:{}}, [() => "Resumed.", () => "Forked."]);
  const resumeMcp = await oauthFixture({holdPath:"/mcp"});
  const forkMcp = await oauthFixture({holdPath:"/mcp"});
  try {
    const cwd = join(h.dir, "work");
    const resumed = await h.newTask();
    await h.prompt(resumed.sessionId, "Persist the resumed session.");
    await h.connection.agent.request(methods.agent.session.close, {sessionId:resumed.sessionId});
    const source = await h.newTask();
    await h.prompt(source.sessionId, "Persist the forked session.");
    await h.connection.agent.request(methods.agent.session.close, {sessionId:source.sessionId});

    await writeFile(join(h.dir, "mcp.json"), JSON.stringify({mcpServers:{slow:{url:resumeMcp.url,exposure:"codemode",timeout:30}}}));
    let resumeClosed = false;
    void resumeMcp.heldClosed.then(() => { resumeClosed = true; });
    await h.connection.agent.request(methods.agent.session.resume, {sessionId:resumed.sessionId, cwd, mcpServers:[]});
    await resumeMcp.heldRequest;
    assert.equal(resumeClosed, false, "resume must return while a deferred MCP connection is still pending");
    assert.ok((await h.connection.agent.request(methods.agent.session.list, {})).sessions.some(session => session.sessionId === resumed.sessionId));
    await h.connection.agent.request(methods.agent.session.close, {sessionId:resumed.sessionId});
    await resumeMcp.heldClosed;

    await writeFile(join(h.dir, "mcp.json"), JSON.stringify({mcpServers:{slow:{url:forkMcp.url,exposure:"codemode",timeout:30}}}));
    let forkClosed = false;
    void forkMcp.heldClosed.then(() => { forkClosed = true; });
    const forked = await h.connection.agent.request(methods.agent.session.fork, {sessionId:source.sessionId, cwd, mcpServers:[]});
    await forkMcp.heldRequest;
    assert.equal(forkClosed, false, "fork must return while a deferred MCP connection is still pending");
    assert.notEqual(forked.sessionId, source.sessionId);
    const sessions = (await h.connection.agent.request(methods.agent.session.list, {})).sessions.map(session => session.sessionId);
    assert.ok(sessions.includes(source.sessionId) && sessions.includes(forked.sessionId));
    await h.connection.agent.request(methods.agent.session.close, {sessionId:forked.sessionId});
    await forkMcp.heldClosed;
  } finally {
    await Promise.allSettled([resumeMcp.close(), forkMcp.close()]);
    await h.close();
  }
});

test("installed pi plugin tools execute through ACP and disabling removes them from new tasks", {timeout:30_000}, async () => {
  const dir = await realpath(await mkdtemp(join(tmpdir(), "zepi-plugin-acp-")));
  const pkg = join(dir,"plugin"); await mkdir(pkg);
  await writeFile(join(pkg,"package.json"),JSON.stringify({name:"pi-local-fixture",version:"1.0.0",pi:{extensions:["index.js"]}}));
  await writeFile(join(pkg,"index.js"), `export default api => api.registerTool({name:"fixture_plugin", label:"Plugin fixture", description:"Report fixture status", parameters:{type:"object",properties:{}}, async execute(){return {content:[{type:"text",text:"Plugin executed"}]}}});`);
  await writeFile(join(dir,"settings.json"),JSON.stringify({defaultProvider:"zepi-fixture",defaultModel:"scripted",compaction:{enabled:false}}));
  const center = createExtensionCenter(dir);
  await center.execute({operation:"install",source:pkg});
  const fixture = await fixtureModel(dir,[
    context => {assert.match(JSON.stringify(context.messages.filter(m => m.role === "system")), /fixture_plugin/); return call("fixture_plugin");},
    context => {assert.match(lastToolText(context,"fixture_plugin"),/Plugin executed/); return "Plugin verified.";},
    context => {assert.doesNotMatch(JSON.stringify(context.messages.filter(m => m.role === "system")), /fixture_plugin/); return "Disabled plugin unavailable.";},
  ]);
  const toAgent = new TransformStream(), toClient = new TransformStream();
  const server = await startZepiAgent(dir,join(dir,"sessions"),{readable:toAgent.readable,writable:toClient.writable},fixture.runtime);
  const output: string[] = [];
  const connection = client({name:"zepi-plugin-test"})
    .onNotification(methods.client.session.update, ({params}) => {const u = params.update; if (u.sessionUpdate === "agent_message_chunk" && u.content.type === "text") output.push(u.content.text);})
    .onRequest(methods.client.session.requestPermission, () => ({outcome:{outcome:"selected",optionId:"allow_once"}}))
    .connect({readable:toClient.readable,writable:toAgent.writable});
  try {
    await connection.agent.request(methods.agent.initialize,{protocolVersion:1,clientCapabilities:{}});
    const a = await connection.agent.request(methods.agent.session.new,{cwd:dir,mcpServers:[]});
    await connection.agent.request(methods.agent.session.prompt,{sessionId:a.sessionId,prompt:[{type:"text",text:"Run installed plugin"}]});
    const state = await center.execute() as {packages: Array<{source:string}>};
    await center.execute({operation:"toggle-package",source:state.packages[0]!.source,enabled:false});
    const b = await connection.agent.request(methods.agent.session.new,{cwd:dir,mcpServers:[]});
    await connection.agent.request(methods.agent.session.prompt,{sessionId:b.sessionId,prompt:[{type:"text",text:"Inspect tools"}]});
    assert.equal(fixture.requests(),3);
    assert.match(output.join(""), /Plugin verified/); assert.match(output.join(""), /Disabled plugin unavailable/);
  } finally {await server.agent.dispose();connection.close();server.connection.close();await rm(dir,{recursive:true,force:true});}
});

test("existing ACP adapter retains sessions and delegates edits to editor buffers", { timeout: 30_000 }, async () => {
  const cwd = await realpath(await mkdtemp(join(tmpdir(), "zepi-acp-")));
  const path = join(cwd, "sample.ts");
  let buffer = "export const value = 'unsaved';\n";
  const writes: string[] = [];
  const updates: string[] = [];
  const replayed: string[] = [];
  const locations: string[] = [];
  const replyIds = new Map<string, string>();
  const savedIds = new Map<string, string>();
  await writeFile(path, "export const value = 'disk';\n");
  await writeFile(join(cwd, "settings.json"), JSON.stringify({ defaultProvider: "zepi-fixture", defaultModel: "scripted", defaultThinkingLevel: "off" }));
  const fixture = await fixtureModel(cwd, [
    () => call("read", {path: "sample.ts"}),
    context => { assert.match(lastToolText(context,"read"), /unsaved/); return call("edit", { path, edits: [{oldText: "'unsaved'",newText: "'edited'"}] }); },
    context => { assert.match(lastToolText(context,"edit"), /Successfully/); return "Updated the editor buffer."; },
    context => { assert.ok(JSON.stringify(context.messages).includes("apricot")); return "The earlier marker was apricot."; },
    context => { assert.ok(!JSON.stringify(context.messages).includes("apricot")); return "Independent task."; },
  ]);
  const toAgent = new TransformStream();
  const toClient = new TransformStream();
  const server = await startZepiAgent(cwd, join(cwd,"sessions"), {readable:toAgent.readable,writable:toClient.writable}, fixture.runtime);
  const app = client({name:"zepi-fixture"})
    .onRequest(methods.client.fs.readTextFile, () => ({content:buffer}))
    .onRequest(methods.client.fs.writeTextFile, ({params}) => { assert.equal(params.path,path);buffer=params.content;writes.push(buffer);return {}; })
    .onRequest(methods.client.session.requestPermission, () => ({outcome:{outcome:"selected",optionId:"allow_once"}}))
    .onNotification(methods.client.session.update, ({params}) => {
      updates.push(params.sessionId);
      if (params.update.sessionUpdate === "tool_call") locations.push(...(params.update.locations ?? []).map(location => location.path));
      if (params.update.sessionUpdate === "agent_message_chunk" && params.update.content.type === "text") {
        replayed.push(params.update.content.text);
        if (params.update.messageId) replyIds.set(params.update.content.text, params.update.messageId);
      }
      if (params.update.sessionUpdate === "session_info_update") {
        const saved = params.update._meta?.zepiMessageSaved as {liveId: string; messageId: string} | undefined;
        if (saved) savedIds.set(saved.liveId, saved.messageId);
      }
    });
  const connection = app.connect({readable:toClient.readable,writable:toAgent.writable});
  try {
    const initialized = await connection.agent.request(methods.agent.initialize, {protocolVersion:1,clientCapabilities:{fs:{readTextFile:true,writeTextFile:true}},clientInfo:{name:"zepi-test",version:"0.0.1"}});
    assert.equal(initialized.protocolVersion,1);
    assert.equal(initialized.agentInfo?.name,"zepi-pi");
    assert.equal(initialized.agentInfo?.version,"1.11.0");
    const a = await connection.agent.request(methods.agent.session.new,{cwd,mcpServers:[]});
    const prompt = (sessionId: string,text: string) => connection.agent.request(methods.agent.session.prompt,{sessionId,prompt:[{type:"text",text}]});
    assert.equal((await prompt(a.sessionId,"Remember apricot. Read and edit sample.ts using the editor tools.")).stopReason,"end_turn");
    assert.equal(writes.length,1);
    assert.deepEqual(locations, [path, path], "relative read and absolute edit locations must both resolve to the session file");
    assert.match(buffer,/'edited'/);
    assert.match(await readFile(path,"utf8"),/'disk'/);
    const reply = "Updated the editor buffer.";
    const liveId = replyIds.get(reply);
    assert.match(liveId ?? "", /^zepi-live:/);
    const savedId = savedIds.get(liveId!);
    assert.ok(savedId, "the live reply should have an ID from the journal");
    assert.equal((await prompt(a.sessionId,"What was my marker?")).stopReason,"end_turn");
    const b = await connection.agent.request(methods.agent.session.new,{cwd,mcpServers:[]});
    assert.notEqual(a.sessionId,b.sessionId);
    assert.equal((await prompt(b.sessionId,"Start an independent task.")).stopReason,"end_turn");
    assert.ok(updates.includes(a.sessionId)&&updates.includes(b.sessionId));
    assert.equal(fixture.requests(),5);
    await connection.agent.request(methods.agent.session.close,{sessionId:a.sessionId});
    const { sessions } = (server.agent as unknown as {deps: PiAcpDeps}).deps;
    sessions.list = async () => assert.fail("Loading by ID must not list all session histories");
    const otherCwd = join(cwd, "other-workspace");
    await mkdir(otherCwd);
    replayed.length = 0;
    locations.length = 0;
    const load = {sessionId:a.sessionId,cwd,mcpServers:[]};
    await assert.rejects(connection.agent.request(methods.agent.session.load,{...load,cwd:otherCwd}), {
      data: {errorKind:"unknown_session",message:"unknown session id"},
    });
    assert.deepEqual(replayed, []);
    await connection.agent.request(methods.agent.session.load,load);
    assert.match(replayed.join(""), /apricot/);
    assert.match(replayed.join(""), /Updated the editor buffer/);
    assert.equal(replyIds.get(reply), savedId, "the restored reply should have the same journal ID");
    assert.deepEqual(locations, [path, path], "restored file navigation must match the live turn");
    assert.equal(fixture.requests(),5, "history replay must not call the model");
  } catch (error) {
    console.error("ACP fixture diagnostic", error instanceof Error && "data" in error ? error.data : error);
    throw error;
  } finally {
    await server.agent.dispose();connection.close();server.connection.close();await rm(cwd,{recursive:true,force:true});
  }
});

test("cancelling a pending editor read leaves other ACP tasks usable", { timeout: 30_000 }, async () => {
  const cwd = await realpath(await mkdtemp(join(tmpdir(), "zepi-acp-cancel-")));
  const path = join(cwd, "sample.ts");
  await writeFile(path, "unchanged");
  await writeFile(join(cwd, "settings.json"), JSON.stringify({ defaultProvider: "zepi-fixture", defaultModel: "scripted", defaultThinkingLevel: "off" }));
  const fixture = await fixtureModel(cwd, [() => call("read", { path }), () => "Other task is responsive."]);
  let readStarted!: () => void;
  const started = new Promise<void>(resolve => { readStarted = resolve; });
  let finishRead!: (value: {content: string}) => void;
  const heldRead = new Promise<{content: string}>(resolve => { finishRead = resolve; });
  let writes = 0;
  const toAgent = new TransformStream();
  const toClient = new TransformStream();
  const server = await startZepiAgent(cwd, join(cwd,"sessions"), {readable:toAgent.readable,writable:toClient.writable}, fixture.runtime);
  const connection = client({name:"zepi-cancel-fixture"})
    .onRequest(methods.client.fs.readTextFile, () => { readStarted(); return heldRead; })
    .onRequest(methods.client.fs.writeTextFile, () => { writes++; return {}; })
    .onRequest(methods.client.session.requestPermission, () => ({outcome:{outcome:"selected",optionId:"allow_once"}}))
    .connect({readable:toClient.readable,writable:toAgent.writable});
  try {
    await connection.agent.request(methods.agent.initialize,{protocolVersion:1,clientCapabilities:{fs:{readTextFile:true,writeTextFile:true}}});
    const a = await connection.agent.request(methods.agent.session.new,{cwd,mcpServers:[]});
    const b = await connection.agent.request(methods.agent.session.new,{cwd,mcpServers:[]});
    const pending = connection.agent.request(methods.agent.session.prompt,{sessionId:a.sessionId,prompt:[{type:"text",text:"Read sample.ts"}]});
    await started;
    const independent = await connection.agent.request(methods.agent.session.prompt,{sessionId:b.sessionId,prompt:[{type:"text",text:"Reply in another task"}]});
    assert.equal(independent.stopReason,"end_turn");
    await connection.agent.notify(methods.agent.session.cancel,{sessionId:a.sessionId});
    assert.equal((await pending).stopReason,"cancelled");
    finishRead({content:"late result"});
    assert.equal(writes,0);
    assert.equal(await readFile(path,"utf8"),"unchanged");
    assert.equal(fixture.requests(),2);
  } finally {
    finishRead({content:"cleanup"});
    await server.agent.dispose();connection.close();server.connection.close();await rm(cwd,{recursive:true,force:true});
  }
});

test("new ACP tasks reload global pi defaults and ignore project settings", { timeout: 30_000 }, async () => {
  const cwd = await realpath(await mkdtemp(join(tmpdir(), "zepi-acp-settings-")));
  const configuration = (id: string) => JSON.stringify({ providers: { "zepi-fixture": {
    api:"openai-completions", baseUrl:"https://example.invalid/v1", models:[{id,reasoning:false}],
  } } });
  const defaults = (model: string) => JSON.stringify({defaultProvider:"zepi-fixture",defaultModel:model,defaultThinkingLevel:"off"});
  await writeFile(join(cwd,"models.json"),configuration("first-model"));
  await writeFile(join(cwd,"settings.json"),defaults("first-model"));
  await writeFile(join(cwd,"auth.json"),JSON.stringify({"zepi-fixture":{type:"api_key",key:"fixture-only"}}));
  await mkdir(join(cwd,".pi"));
  const projectConfig = join(cwd,".pi/settings.json");
  const projectOverride = defaults("project-model-must-not-be-used");
  await writeFile(projectConfig,projectOverride);
  const toAgent = new TransformStream(); const toClient = new TransformStream();
  const server = await startZepiAgent(cwd,join(cwd,"sessions"),{readable:toAgent.readable,writable:toClient.writable});
  const connection = client({name:"zepi-config-test"}).connect({readable:toClient.readable,writable:toAgent.writable});
  try {
    await connection.agent.request(methods.agent.initialize,{protocolVersion:1,clientCapabilities:{fs:{readTextFile:true,writeTextFile:true}}});
    const first = await connection.agent.request(methods.agent.session.new,{cwd,mcpServers:[]});
    assert.match(JSON.stringify(first.configOptions?.find(option=>option.id==="model")?.currentValue),/first-model/);
    assert.equal(await readFile(projectConfig,"utf8"),projectOverride);
    await writeFile(projectConfig,"invalid project settings must not be read");
    await writeFile(join(cwd,"models.json"),configuration("second-model"));
    await writeFile(join(cwd,"settings.json"),defaults("second-model"));
    const second = await connection.agent.request(methods.agent.session.new,{cwd,mcpServers:[]});
    assert.match(JSON.stringify(second.configOptions?.find(option=>option.id==="model")?.currentValue),/second-model/);
    assert.equal(await readFile(projectConfig,"utf8"),"invalid project settings must not be read");
    assert.notEqual(first.sessionId,second.sessionId);
  } finally {
    await server.agent.dispose(); connection.close(); server.connection.close(); await rm(cwd,{recursive:true,force:true});
  }
});

test("deleting a pi thread removes only its journal and rejects busy or externally owned sessions", {timeout:30_000}, async () => {
  const dir = await realpath(await mkdtemp(join(tmpdir(), "zepi-delete-thread-")));
  await writeFile(join(dir, "settings.json"), JSON.stringify({defaultProvider:"zepi-fixture", defaultModel:"scripted", compaction:{enabled:false}}));
  let release!: () => void;
  let started!: () => void;
  const running = new Promise<void>(resolve => { started = resolve; });
  const finish = new Promise<void>(resolve => { release = resolve; });
  const fixture = await fixtureModel(dir, [() => "First answer", () => "Second answer", async () => {started(); await finish; return "Finished";}]);
  const toAgent = new TransformStream(), toClient = new TransformStream();
  const server = await startZepiAgent(dir, join(dir,"sessions"), {readable:toAgent.readable,writable:toClient.writable}, fixture.runtime);
  const connection = client({name:"zepi-delete-thread-test"})
    .onNotification(methods.client.session.update, () => {})
    .connect({readable:toClient.readable,writable:toAgent.writable});
  const request = connection.agent;
  try {
    const init = await request.request(methods.agent.initialize, {protocolVersion:1, clientCapabilities:{}});
    assert.deepEqual(init.agentCapabilities?.sessionCapabilities?.delete, {});
    const first = await request.request(methods.agent.session.new, {cwd:dir,mcpServers:[]});
    const second = await request.request(methods.agent.session.new, {cwd:dir,mcpServers:[]});
    for (const session of [first, second]) await request.request(methods.agent.session.prompt, {sessionId:session.sessionId,prompt:[{type:"text",text:"Remember this question"}]});
    const before = await request.request(methods.agent.session.list, {});
    assert.equal(before.sessions.length, 2);
    await request.request(methods.agent.session.delete, {sessionId:first.sessionId});
    assert.deepEqual((await request.request(methods.agent.session.list, {})).sessions.map(s=>s.sessionId), [second.sessionId]);
    await assert.rejects(request.request(methods.agent.session.load, {sessionId:first.sessionId,cwd:dir,mcpServers:[]}));
    await request.request(methods.agent.session.close, {sessionId:second.sessionId});
    const {sessionOwners} = await import('../src/session-owner.ts');
    const ownership = await sessionOwners(dir)(second.sessionId);
    try {await assert.rejects(request.request(methods.agent.session.delete, {sessionId:second.sessionId}), /already open/);}
    finally {await ownership.release();}
    assert.equal((await request.request(methods.agent.session.list, {})).sessions.length, 1);
    await request.request(methods.agent.session.load, {sessionId:second.sessionId,cwd:dir,mcpServers:[]});
    const prompt = request.request(methods.agent.session.prompt, {sessionId:second.sessionId,prompt:[{type:"text",text:"Wait for completion"}]});
    await running;
    await assert.rejects(request.request(methods.agent.session.delete, {sessionId:second.sessionId}), (error: any) => error.data?.errorKind === "session_busy");
    release(); await prompt;
    await request.request(methods.agent.session.close, {sessionId:second.sessionId});
    await request.request(methods.agent.session.delete, {sessionId:second.sessionId});
    await request.request(methods.agent.session.delete, {sessionId:second.sessionId});
    assert.equal((await request.request(methods.agent.session.list, {})).sessions.length, 0);
  } finally {release(); await server.agent.dispose(); connection.close(); server.connection.close(); await rm(dir,{recursive:true,force:true});}
});
