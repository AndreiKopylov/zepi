import assert from "node:assert/strict";

// chmod is a no-op on Windows, so private-file modes cannot be asserted there.
async function assertPrivateMode(path) {
  if (process.platform === "win32") return;
  assert.equal((await stat(path)).mode & 0o777, 0o600);
}
import { test } from "node:test";
import { mkdtemp, mkdir, writeFile, readFile, rm, stat, readdir } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { browserEnvironment } from "../../src/browser/config.mjs";
import { createPiSettings, checkPiUpdate, bundledVersion } from "../../src/pi/settings.mjs";

async function fixture(t) {
  const root = await mkdtemp(join(tmpdir(), "zepi-pi-settings-"));
  t.after(() => rm(root, {recursive:true, force:true}));
  const target = join(root, "target"), source = join(root, "source");
  await mkdir(target); await mkdir(source);
  const put = (dir, name, value) => writeFile(join(dir, name), JSON.stringify(value));
  const get = (dir, name) => readFile(join(dir, name), "utf8").then(JSON.parse);
  const config = {providers:{"zepi-fixture":{api:"openai-completions",baseUrl:"https://example.invalid/v1",models:[{id:"test-model",name:"Test",reasoning:false,contextWindow:32000,maxTokens:2048}]}}};
  await put(target, "models.json", config);
  await put(target, "settings.json", {defaultProvider:"zepi-fixture",defaultModel:"test-model",defaultThinkingLevel:"off",customSetting:{retain:true}});
  return {target,source,put,get,config,bridge:createPiSettings(target,source)};
}

test("catalog refresh leaves models.json untouched even when absent", async t => {
  const f=await fixture(t);
  const old=process.env.PI_OFFLINE;
  process.env.PI_OFFLINE="1";
  t.after(()=>{ if(old===undefined) delete process.env.PI_OFFLINE; else process.env.PI_OFFLINE=old; });
  const path=join(f.target,"models.json");
  const original=await readFile(path,"utf8");
  await f.bridge.execute({operation:"status",refreshModels:true});
  assert.equal(await readFile(path,"utf8"),original);
  await stat(join(f.target,".zepi-catalog-refresh"));
  await rm(path);
  await f.bridge.execute({operation:"status",refreshModels:true});
  await assert.rejects(stat(path),{code:"ENOENT"});
});

test("subagent shell choices follow resolved pi defaults, not the host platform", async t => {
  const {bridge} = await fixture(t);
  let expected = null;
  for (const [tools, shells] of [
    [["-bash", "+powershell"], ["powershell"]],
    [["bash"], ["bash"]],
    [["bash", "powershell"], ["bash", "powershell"]],
    [["power*"], ["powershell"]],
    [[], []],
  ]) {
    const status = await bridge.execute({operation:"tool-defaults", tools, expected});
    assert.deepEqual(status.subagents.tools.filter(t => t === "bash" || t === "powershell"), shells);
    expected = tools;
  }
});

test("subagent settings share Markdown roles, check revisions and validate limits and thinking", async t => {
  const {bridge, target} = await fixture(t);
  const initial = (await bridge.status()).subagents;
  assert.equal(initial.policy.strategy, "auto");
  assert.ok(!initial.tools.includes("subagent"));
  assert.ok(initial.tools.includes("bash"));
  const worker = initial.roles.find(r => r.name === "worker");
  const save = {operation:"subagent-save", expected:null, value:{...worker, enabled:false,
    model:"zepi-fixture/test-model", thinking:"off", tools:["read", "mcp:docs"]}};
  const updated = (await bridge.execute(save)).subagents.roles.find(r => r.name === "worker");
  assert.equal(updated.enabled, false);
  assert.deepEqual(updated.tools, save.value.tools);
  assert.match(await readFile(join(target, "agents", "worker.md"), "utf8"), /enabled: false/);
  await assert.rejects(bridge.execute(save), /changed while/);
  await assert.rejects(bridge.execute({...save, expected:updated.revision, value:{...save.value, enabled:true, thinking:"high"}}), /Unsupported thinking/);
  const reset = await bridge.execute({operation:"subagent-remove", name:"worker", expected:updated.revision});
  assert.deepEqual(reset.subagents.roles.find(r => r.name === "worker"), worker);
  const value = {strategy:"manual", parallel:1, depth:2};
  const policy = {operation:"subagent-policy", expected:null, value};
  await assert.rejects(bridge.execute({...policy, value:{...value, parallel:0}}), /Invalid delegation/);
  const saved = (await bridge.execute(policy)).subagents.policy;
  assert.equal(saved.strategy, "manual");
  assert.equal(saved.depth, undefined);
  await assert.rejects(bridge.execute(policy), /changed while/);
});

test("subagent roles and policy save max thinking only for models that support it", async t => {
  const f = await fixture(t);
  f.config.providers["zepi-fixture"].models.push({id:"reasoner", name:"Reasoner", reasoning:true,
    thinkingLevelMap:{off:null, minimal:null, low:null, medium:null, high:"high", xhigh:null, max:"max"}});
  await f.put(f.target, "models.json", f.config);
  const initial = await f.bridge.status();
  const worker = initial.subagents.roles.find(r => r.name === "worker");
  const role = {...worker, model:"zepi-fixture/reasoner", thinking:"max", tools:["read"]};
  const savedWorker = (await f.bridge.execute({operation:"subagent-save", expected:null, value:role})).subagents.roles.find(r => r.name === "worker");
  assert.equal(savedWorker.thinking, "max");
  assert.equal((await f.bridge.status()).subagents.roles.find(r => r.name === "worker").thinking, "max");
  assert.match(await readFile(join(f.target, "agents", "worker.md"), "utf8"), /thinking: max/);
  const policy = {strategy:"auto", parallel:2, model:"zepi-fixture/reasoner", thinking:"max"};
  const savedPolicy = (await f.bridge.execute({operation:"subagent-policy", expected:null, value:policy})).subagents.policy;
  assert.equal(savedPolicy.thinking, "max");
  assert.equal((await f.bridge.status()).subagents.policy.thinking, "max");
  assert.equal((await f.get(f.target, "subagents.json")).thinking, "max");
  await assert.rejects(f.bridge.execute({operation:"subagent-save", expected:savedWorker.revision, value:{...role, model:"zepi-fixture/test-model"}}), /Unsupported thinking/);
  await assert.rejects(f.bridge.execute({operation:"subagent-policy", expected:savedPolicy.revision, value:{...policy, model:"zepi-fixture/test-model"}}), /Unsupported thinking/);
  await assert.rejects(f.bridge.execute({operation:"subagent-policy", expected:savedPolicy.revision, value:{strategy:"auto", parallel:2, thinking:"ultra"}}), /Invalid delegation/);
  await assert.rejects(f.bridge.execute({operation:"subagent-save", expected:savedWorker.revision, value:{...role, model:undefined, thinking:"ultra"}}), /Invalid agent thinking/);
});

test("defaults roundtrip uses pi model validation and preserves unrelated settings", async t => {
  const f=await fixture(t);
  const result=await f.bridge.execute({operation:"defaults",provider:"zepi-fixture",model:"test-model",thinking:"off"});
  assert.equal(result.version,"1.11.0");
  assert.equal(result.defaultModel,"test-model");
  assert.deepEqual((await f.get(f.target,"settings.json")).customSetting,{retain:true});
  const before=await readFile(join(f.target,"settings.json"),"utf8");
  await assert.rejects(f.bridge.execute({operation:"defaults",provider:"zepi-fixture",model:"missing",thinking:"off"}));
  assert.equal(await readFile(join(f.target,"settings.json"),"utf8"),before);
});

test("theme picker saves installed themes without overwriting concurrent edits", async t => {
  const f = await fixture(t);
  const dir = join(f.target, "themes");
  await mkdir(dir);
  for (const name of ["zepi-dark", "zepi-light", "custom"]) {
    await f.put(dir, name + ".json", {name, colors: {text: "#abcdef"}});
  }
  await f.put(dir, "notes.txt", {});
  const auto = "zepi-light/zepi-dark";
  assert.deepEqual((await f.bridge.status()).themes, [auto, "custom", "zepi-dark", "zepi-light"]);
  const select = (theme, expected = null) => f.bridge.execute({operation: "theme", theme, expected});
  assert.equal((await select("custom")).theme, "custom");
  await assert.rejects(select("../settings", "custom"), /not found/);
  await assert.rejects(select(auto), /changed while/);
  assert.equal((await select(auto, "custom")).theme, auto);
  const saved = await f.get(f.target, "settings.json");
  assert.equal(saved.theme, auto);
  assert.deepEqual(saved.customSetting, {retain: true});
});

test('tool defaults preserve modifiers, explicit empty lists and concurrent edits', async t => {
  const f = await fixture(t);
  assert.equal((await f.bridge.status()).defaultTools, null);
  const tools = ['+codemode','-edit','+custom_tool','mcp__fixture__*'];
  assert.deepEqual((await f.bridge.execute({operation:'tool-defaults',tools,expected:null})).defaultTools,tools);
  assert.equal((await f.get(f.target,'settings.json')).customSetting.retain,true);
  await assert.rejects(f.bridge.execute({operation:'tool-defaults',tools:[],expected:null}),/changed while/);
  for (const invalid of [['bad name'],['+'],[''], 'read', Array(257).fill('read')]) {
    await assert.rejects(f.bridge.execute({operation:'tool-defaults',tools:invalid,expected:tools}));
    assert.deepEqual((await f.bridge.status()).defaultTools,tools);
  }
  assert.deepEqual((await f.bridge.execute({operation:'tool-defaults',tools:[],expected:tools})).defaultTools,[]);
  assert.equal((await f.bridge.execute({operation:'tool-defaults',tools:null,expected:[]})).defaultTools,null);
  assert.equal(Object.hasOwn(await f.get(f.target,'settings.json'),'defaultTools'),false);
});

test('HTTP proxy settings hide credentials, preserve unrelated fields and reject stale saves', async t => {
  const f = await fixture(t);
  const original = await f.get(f.target, 'settings.json');
  const initial = (await f.bridge.status()).httpProxy;
  assert.equal(initial.configured, false);
  const proxy = 'http://fixture-user:fixture-secret@127.0.0.1:19002';
  const saved = await f.bridge.execute({operation:'http-proxy', proxy, expected:initial.revision});
  assert.equal(saved.httpProxy.configured, true);
  assert.ok(!JSON.stringify(saved).includes('fixture-secret'));
  assert.ok(!JSON.stringify(saved).includes('fixture-user'));
  assert.deepEqual(await f.get(f.target,'settings.json'), {...original, httpProxy:proxy});
  await assert.rejects(f.bridge.execute({operation:'http-proxy', proxy:null, expected:initial.revision}), /changed while/);
  for (const invalid of ['', 10, 'socks5://localhost:8080', 'https://host.invalid/path', 'http://host.invalid/?secret=fixture-secret', 'malformed fixture-secret']) {
    await assert.rejects(f.bridge.execute({operation:'http-proxy',proxy:invalid,expected:saved.httpProxy.revision}), error => !error.message.includes('fixture-secret'));
    assert.equal((await f.get(f.target,'settings.json')).httpProxy,proxy);
  }
  const removed = await f.bridge.execute({operation:'http-proxy',proxy:null,expected:saved.httpProxy.revision});
  assert.equal(removed.httpProxy.configured,false);
  assert.deepEqual(await f.get(f.target,'settings.json'),original);
  await assertPrivateMode(join(f.target,'settings.json'));
});

test("auth responses contain metadata only; edits preserve other providers, OAuth and env mappings", async t => {
  const f=await fixture(t);
  const oauth={type:"oauth",access:"private-access-fixture",refresh:"private-refresh-fixture",expires:9999999999999};
  await f.put(f.target,"auth.json",{"zepi-fixture":{type:"api_key",key:"old-key-fixture",env:{FOO:"retain-env-fixture"}},anthropic:oauth});
  const result=await f.bridge.execute({operation:"key",provider:"zepi-fixture",key:"new-key-fixture"});
  for(const secret of ["new-key-fixture","private-access-fixture","private-refresh-fixture","retain-env-fixture"]) assert.ok(!JSON.stringify(result).includes(secret));
  const auth=await f.get(f.target,"auth.json");
  assert.deepEqual(auth.anthropic,oauth);
  assert.deepEqual(auth["zepi-fixture"],{type:"api_key",key:"new-key-fixture",env:{FOO:"retain-env-fixture"}});
  await assertPrivateMode(join(f.target,"auth.json"));
  await f.bridge.execute({operation:"remove-key",provider:"zepi-fixture"});
  assert.deepEqual(await f.get(f.target,"auth.json"),{anthropic:oauth});
});

test("built-in provider models are visible only with configured API or OAuth credentials", async t => {
  const f = await fixture(t);
  const env = process.env.OPENAI_API_KEY;
  delete process.env.OPENAI_API_KEY;
  t.after(() => {
    if (env === undefined) delete process.env.OPENAI_API_KEY;
    else process.env.OPENAI_API_KEY = env;
  });
  const openai = status => status.providers.find(p => p.id === "openai");
  const codex = status => status.providers.find(p => p.id === "openai-codex");
  const initial = await f.bridge.status();
  assert.equal(openai(initial), undefined);
  assert.equal(codex(initial), undefined);
  assert.deepEqual(initial.keyProviders.find(p => p.id === "openai"), {id: "openai", name: "OpenAI"});
  assert.ok(!initial.keyProviders.some(p => p.id === "openai-codex"));
  assert.deepEqual(initial.oauthProviders.find(p => p.id === "openai"), {id: "openai", name: "OpenAI"});
  assert.deepEqual(initial.oauthProviders.find(p => p.id === "openai-codex"), {id: "openai-codex", name: "OpenAI Codex"});
  assert.ok(!initial.oauthProviders.some(p => p.id === "azure"));
  assert.ok(initial.providers.some(p => p.id === "zepi-fixture" && p.custom));

  const withKey = await f.bridge.execute({operation: "key", provider: "openai", key: "fixture-api-key"});
  assert.equal(openai(withKey).credential, "api_key");
  assert.ok(!withKey.keyProviders.some(p => p.id === "openai"));
  assert.ok(!withKey.oauthProviders.some(p => p.id === "openai"));
  const model = openai(withKey).models[0].id;
  const ref = `openai/${model}`;
  const original = await f.get(f.target, "settings.json");
  await f.put(f.target, "settings.json", {...original, enabledModels: [ref]});
  const removed = await f.bridge.execute({operation: "remove-key", provider: "openai"});
  assert.equal(openai(removed), undefined);
  assert.ok(removed.keyProviders.some(p => p.id === "openai"));
  assert.ok(removed.oauthProviders.some(p => p.id === "openai"));
  assert.deepEqual(removed.enabledModels, [ref]);
  const edited = await f.bridge.execute({operation: "enabled-models", enabled: ["zepi-fixture/test-model"]});
  assert.deepEqual(edited.enabledModels, ["zepi-fixture/test-model", ref]);

  process.env.OPENAI_API_KEY = "fixture-environment-key";
  await f.put(f.target, "auth.json", {"openai-codex": {type: "oauth", access: "fixture-access", refresh: "fixture-refresh", expires: 9999999999999}});
  const connected = await f.bridge.status();
  assert.equal(openai(connected).credentialSource, "environment");
  assert.deepEqual(openai(connected).models.filter(m => m.enabled).map(m => m.id), [model]);
  assert.equal(codex(connected).credential, "oauth");
  assert.ok(!connected.oauthProviders.some(p => p.id === "openai" || p.id === "openai-codex"));
  assert.doesNotMatch(JSON.stringify(connected), /fixture-(?:environment-key|access|refresh)/);
});

test("custom model editing preserves pi advanced parameters and other models", async t => {
  const f=await fixture(t);
  f.config.providers["zepi-fixture"].headers={"X-Test":"retain"};
  await f.put(f.target,"models.json",f.config);
  await f.bridge.execute({operation:"custom-model",provider:"zepi-fixture",baseUrl:"https://example.invalid/v2",api:"openai-completions",model:"test-model",name:"Updated"});
  await f.bridge.execute({operation:"custom-model",provider:"zepi-fixture",baseUrl:"https://example.invalid/v2",api:"openai-completions",model:"second-model"});
  const provider=(await f.get(f.target,"models.json")).providers["zepi-fixture"];
  assert.equal(provider.models.length,2);
  assert.equal(provider.models[0].contextWindow,32000);
  assert.deepEqual(provider.headers,{"X-Test":"retain"});
  const before=await readFile(join(f.target,"models.json"),"utf8");
  await assert.rejects(f.bridge.execute({operation:"custom-model",provider:"zepi-fixture",baseUrl:"file:///tmp/test",api:"openai-completions",model:"bad"}));
  assert.equal(await readFile(join(f.target,"models.json"),"utf8"),before);
});

test("connections project metadata only and save keeps advanced model parameters", async t => {
  const f=await fixture(t);
  const advanced={id:"sr-one",name:"Existing name",reasoning:true,contextWindow:64000,maxTokens:4096,input:["text","image"]};
  const classifier={id:"sr-one",type:"classifier",api:"typesafe-system-one",contextWindow:32768};
  f.config.providers.sr={api:"openai-completions",baseUrl:"https://example.invalid/v1",headers:{"x-fixture":"private-header"},models:[advanced,{id:"removed"},classifier]};
  await f.put(f.target,"models.json",f.config);
  await f.put(f.target,"auth.json",{sr:{type:"api_key",key:"saved-private-key"}});
  const initial=await f.bridge.status();
  const sr=initial.customConnections.find(c=>c.id==="sr");
  assert.deepEqual(sr.models,[{id:"sr-one",name:"Existing name"},{id:"removed",name:"removed"}]);
  assert.equal(sr.credentialConfigured,true);
  assert.doesNotMatch(JSON.stringify(sr),/private|headers|input|reasoning/);
  const request={operation:"custom-connection",provider:"sr",baseUrl:"https://example.invalid/v2",api:"openai-completions",key:"",models:[" sr-one，new-one\nnew-two ","new-one"],expectedRevision:sr.revision};
  const result=await f.bridge.execute(request);
  const config=await f.get(f.target,"models.json");
  assert.deepEqual(config.providers.sr.models,[advanced,{id:"new-one",name:"new-one"},{id:"new-two",name:"new-two"},classifier]);
  assert.deepEqual(config.providers["zepi-fixture"],f.config.providers["zepi-fixture"]);
  assert.deepEqual(config.providers.sr.headers,{"x-fixture":"private-header"});
  assert.equal((await f.get(f.target,"auth.json")).sr.key,"saved-private-key");
  assert.equal(result.defaultModel,"test-model");
  const saved=await readFile(join(f.target,"models.json"),"utf8");
  await assert.rejects(f.bridge.execute(request),/changed while/);
  assert.equal(await readFile(join(f.target,"models.json"),"utf8"),saved);
  const defaultConnection=result.customConnections.find(c=>c.id==="zepi-fixture");
  await assert.rejects(f.bridge.execute({...request,provider:"zepi-fixture",baseUrl:"https://example.invalid/v1",models:["other"],expectedRevision:defaultConnection.revision}),/global default/);
  assert.equal(await readFile(join(f.target,"models.json"),"utf8"),saved);
  await f.bridge.execute({...request,expectedRevision:result.customConnections.find(c=>c.id==="sr").revision,models:["sr-one","new-one","new-two"],key:"replacement-key"});
  assert.equal((await f.get(f.target,"auth.json")).sr.key,"replacement-key");
  assert.equal((await createPiSettings(f.target).status()).customConnections.find(c=>c.id==="sr").models.length,3);
});

test("enabled models write a pi allowlist and clear back to all", async t => {
  const f=await fixture(t);
  f.config.providers["zepi-fixture"].models.push({id:"other",name:"Other"});
  await f.put(f.target,"models.json",f.config);
  const enabled = (status) => status.providers.find(p=>p.id==="zepi-fixture").models.filter(m=>m.enabled).map(m=>m.id);
  assert.deepEqual(enabled(await f.bridge.status()),["test-model","other"]);
  let result=await f.bridge.execute({operation:"enabled-models",enabled:["zepi-fixture/other"]});
  assert.deepEqual(enabled(result),["other"]);
  assert.deepEqual(result.enabledModels,["zepi-fixture/other"]);
  assert.deepEqual((await f.get(f.target,"settings.json")).enabledModels,["zepi-fixture/other"]);
  const saved=await readFile(join(f.target,"settings.json"),"utf8");
  await assert.rejects(f.bridge.execute({operation:"enabled-models",enabled:["zepi-fixture/missing"]}));
  assert.equal(await readFile(join(f.target,"settings.json"),"utf8"),saved);
  result=await f.bridge.execute({operation:"enabled-models",all:true});
  assert.deepEqual(enabled(result),["test-model","other"]);
  assert.equal(Object.hasOwn(await f.get(f.target,"settings.json"),"enabledModels"),false);
});

test("removing a connection keeps the default provider and drops its key", async t => {
  const f=await fixture(t);
  f.config.providers.extra={api:"openai-completions",baseUrl:"https://example.invalid/v1",models:[{id:"extra-model"}]};
  await f.put(f.target,"models.json",f.config);
  await f.put(f.target,"auth.json",{extra:{type:"api_key",key:"extra-key"}});
  const initial=await f.bridge.status();
  const extra=initial.customConnections.find(c=>c.id==="extra");
  await assert.rejects(f.bridge.execute({operation:"remove-connection",provider:"zepi-fixture",expectedRevision:initial.customConnections.find(c=>c.id==="zepi-fixture").revision}),/global default/);
  await assert.rejects(f.bridge.execute({operation:"remove-connection",provider:"extra",expectedRevision:"stale"}),/changed while/);
  await writeFile(join(f.target,"auth.json"),"{broken");
  await assert.rejects(f.bridge.execute({operation:"remove-connection",provider:"extra",expectedRevision:extra.revision}));
  assert.deepEqual((await f.get(f.target,"models.json")).providers.extra,f.config.providers.extra);
  await f.put(f.target,"auth.json",{extra:{type:"api_key",key:"extra-key"}});
  const result=await f.bridge.execute({operation:"remove-connection",provider:"extra",expectedRevision:extra.revision});
  assert.equal(result.customConnections.some(c=>c.id==="extra"),false);
  assert.equal((await f.get(f.target,"models.json")).providers.extra,undefined);
  assert.equal((await f.get(f.target,"auth.json")).extra,undefined);
});

test("connection model listing is read-only, bounded and never follows redirects", async t => {
  const {createServer}=await import("node:http");
  const {fetchConnectionModels,connectionEndpoint}=await import("../../src/pi/custom-models.mjs");
  const f=await fixture(t);
  let mode="success",redirected=0; const requests=[];
  const target=createServer((req,res)=>{redirected++;res.end("{}");});
  await new Promise(resolve=>target.listen(0,"127.0.0.1",resolve));
  const server=createServer((req,res)=>{
    requests.push({url:req.url,authorization:req.headers.authorization,key:req.headers["x-api-key"]});
    if(mode==="redirect"){res.writeHead(302,{Location:`http://127.0.0.1:${target.address().port}/stolen`});res.end();}
    else if(mode==="401"){res.writeHead(401);res.end("private-key");}
    else if(mode==="bad")res.end("{bad");
    else if(mode==="timeout")setTimeout(()=>res.end("{}"),100);
    else res.end(JSON.stringify({data:[{id:"a"},{id:"a"},{id:"b",name:"Second"}],has_more:mode==="page"}));
  });
  await new Promise(resolve=>server.listen(0,"127.0.0.1",resolve));
  t.after(()=>{server.closeAllConnections();target.closeAllConnections();server.close();target.close();});
  const baseUrl=`http://127.0.0.1:${server.address().port}/v1`;
  f.config.providers.sr={baseUrl:"https://example.invalid/v1",api:"openai-completions",
    headers:{"x-api-key":"stored-header"},models:[{id:"old"}]};
  await f.put(f.target,"models.json",f.config);
  await f.put(f.target,"auth.json",{sr:{type:"api_key",key:"stored-key"}});
  const before=await readFile(join(f.target,"models.json"),"utf8");
  const request={operation:"list-connection-models",provider:"sr",baseUrl,api:"openai-completions",key:"private-key"};
  assert.deepEqual(await f.bridge.execute(request),{candidates:[{id:"a"},{id:"b",name:"Second"}],incomplete:false});
  assert.deepEqual(requests[0],{url:"/v1/models",authorization:"Bearer private-key",key:undefined});
  mode="page"; assert.equal((await f.bridge.execute({...request,api:"anthropic-messages"})).incomplete,true);
  assert.equal(requests[1].key,"private-key");
  await f.bridge.execute({...request,key:""});
  assert.deepEqual(requests[2],{url:"/v1/models",authorization:undefined,key:undefined});
  const sr=(await f.bridge.status()).customConnections.find(c=>c.id==="sr");
  await assert.rejects(f.bridge.execute({...request,operation:"custom-connection",models:["old"],expectedRevision:sr.revision}),/new provider ID/);
  for (mode of ["401","bad","redirect"]) await assert.rejects(f.bridge.execute(request),error=>!error.message.includes("private-key"));
  mode="timeout"; await assert.rejects(fetchConnectionModels(connectionEndpoint(baseUrl,"openai-completions"),"openai-completions","private-key",undefined,undefined,15),/timed out/);
  assert.equal(redirected,0); assert.equal(await readFile(join(f.target,"models.json"),"utf8"),before);
  for(const url of ["ftp://example.org","https://u:p@example.org","https://example.org?key=x","https://example.org#x"]) await assert.rejects(f.bridge.execute({...request,baseUrl:url}));
});

test("connection model discovery carries provider specs and drops non-chat models", async t => {
  const {createServer} = await import("node:http");
  const {modelSpec} = await import("../../src/pi/custom-models.mjs");
  const f = await fixture(t);
  const server = createServer((req,res) => {
    res.end(JSON.stringify({data: [
      {id:"chat", object:"model", type:"llm", context_length:512000, name:"Chat"},
      {id:"vision", type:"llm", context_length:128000,
        architecture:{input_modalities:["text","image"]},
        reasoning:{supported_efforts:["high","max"], mandatory:true}},
      {id:"embed", type:"embedding", context_length:8000},
      {id:"classifier", type:"decision"},
    ]}));
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  t.after(() => { server.closeAllConnections(); server.close(); });
  const baseUrl = `http://127.0.0.1:${server.address().port}/v1`;
  const result = await f.bridge.execute({operation:"list-connection-models", provider:"fixture-gateway", baseUrl, api:"openai-completions"});
  assert.deepEqual(result.candidates.map(c => c.id), ["chat", "vision"], "chat models only");
  assert.equal(result.candidates[0].contextWindow, 512000);
  const vision = result.candidates[1];
  assert.deepEqual(vision.input, ["text", "image"]);
  assert.equal(vision.reasoning, true);
  assert.deepEqual(vision.thinkingLevelMap, {off:null, minimal:null, low:null, medium:null, high:"high", xhigh:null, max:"max"});
  assert.deepEqual(modelSpec({type:"llm"}), {}, "nothing invented when the provider stays silent");
});

test("concurrent saves in separate settings instances keep both connections", async t => {
  const f = await fixture(t);
  await Promise.all(["first", "second"].map(provider => createPiSettings(f.target).execute({
    operation:"custom-model", provider, model:"demo", api:"openai-completions", baseUrl:"https://example.invalid/v1",
  })));
  assert.deepEqual(Object.keys((await f.get(f.target, "models.json")).providers).sort(), ["first", "second", "zepi-fixture"]);
});

test("auth-only import cannot bind a credential to an existing custom server", async t => {
  const f = await fixture(t);
  const auth = key => ({"zepi-fixture":{type:"api_key", key}});
  await f.put(f.source, "auth.json", auth("fixture-new"));
  await f.put(f.target, "auth.json", auth("fixture-old"));
  await assert.rejects(f.bridge.execute({operation:"import"}), /Cannot verify the server/);
  assert.deepEqual(await f.get(f.target, "auth.json"), auth("fixture-old"));
  assert.deepEqual(await f.get(f.target, "models.json"), f.config);
});

test("import merges models and all auth without mutating the source or dropping target settings", async t => {
  const f=await fixture(t);
  const image={id:"source-model",type:"image",api:"openrouter-images"};
  const sourceModel={providers:{"zepi-fixture":{api:"openai-completions",baseUrl:"https://example.invalid/v1",models:[{id:"source-model",reasoning:false},image]}}};
  const oauth={type:"oauth",access:"fixture-access",refresh:"fixture-refresh",expires:9999999999999};
  await f.put(f.source,"models.json",sourceModel);
  await f.put(f.source,"settings.json",{defaultProvider:"zepi-fixture",defaultModel:"source-model",defaultThinkingLevel:"off"});
  await f.put(f.source,"auth.json",{anthropic:oauth,"zepi-fixture":{type:"api_key",key:"ENV_FIXTURE"}});
  await f.put(f.target,"auth.json",{openai:{type:"api_key",key:"keep-key"}});
  const before=await Promise.all(["models.json","settings.json","auth.json"].map(n=>readFile(join(f.source,n),"utf8")));
  const result=await f.bridge.execute({operation:"import"});
  assert.equal(result.defaultModel,"source-model");
  assert.deepEqual((await f.get(f.target,"models.json")).providers["zepi-fixture"].models.find(m=>m.type==="image"),image);
  assert.equal(result.providers.find(p=>p.id==="zepi-fixture").models.length,2);
  await f.bridge.execute({operation:"import"});
  assert.deepEqual((await f.get(f.target,"auth.json")).anthropic,oauth);
  assert.equal((await f.get(f.target,"auth.json")).openai.key,"keep-key");
  assert.equal((await f.get(f.target,"settings.json")).customSetting.retain,true);
  assert.deepEqual(await Promise.all(["models.json","settings.json","auth.json"].map(n=>readFile(join(f.source,n),"utf8"))),before);
  assert.deepEqual((await readdir(f.source)).sort(),["auth.json","models.json","settings.json"]);
});

test("invalid import validates all inputs before changing destination files", async t => {
  const f=await fixture(t);
  await f.put(f.target,"auth.json",{openai:{type:"api_key",key:"keep-key"}});
  await f.put(f.source,"settings.json",{defaultProvider:"zepi-fixture",defaultModel:"missing"});
  const before=await Promise.all(["models.json","settings.json","auth.json"].map(n=>readFile(join(f.target,n),"utf8")));
  await assert.rejects(f.bridge.execute({operation:"import"}));
  assert.deepEqual(await Promise.all(["models.json","settings.json","auth.json"].map(n=>readFile(join(f.target,n),"utf8"))),before);
  assert.deepEqual(await readdir(f.source),["settings.json"]);
  await f.put(f.source,"settings.json",{});
  await writeFile(join(f.target,"settings.json"),"{invalid-json");
  const models=await readFile(join(f.target,"models.json"),"utf8");
  await assert.rejects(f.bridge.execute({operation:"import"}));
  assert.equal(await readFile(join(f.target,"models.json"),"utf8"),models);
});

test("update detection compares registry versions without installing packages", async () => {
  const response=version=>async (url,options)=>{
    assert.equal(url,"https://registry.npmjs.org/@earendil-works%2fpi-coding-agent/latest");
    assert.equal(options.redirect,"error");
    return {ok:true,json:async()=>({name:"@earendil-works/pi-coding-agent",version})};
  };
  assert.equal((await checkPiUpdate(response(bundledVersion))).status,"up_to_date");
  const nextVersion = bundledVersion.split('.').map((part, index) => index === 2 ? Number(part) + 1 : part).join('.');
  assert.equal((await checkPiUpdate(response(nextVersion))).status,"update_available");
  assert.equal((await checkPiUpdate(response("0.99.9"))).status,"ahead");
  const failed=await checkPiUpdate(async()=>{throw new Error("private-network-error")});
  assert.equal(failed.status,"error"); assert.ok(!JSON.stringify(failed).includes("private-network-error"));
});

test("browser settings are global and validated", async t => {
  const f = await fixture(t);
  const saved = await f.bridge.execute({operation:'browser-set', backend:'browse', browseTools:'execute', browseCli:'  C:\\tools\\browse\\  '});
  assert.equal(saved.browser.backend, 'browse');
  assert.equal(saved.browser.browseTools, 'execute');
  assert.equal(saved.browser.browseCli, 'C:\\tools\\browse\\');
  assert.equal(saved.browser.browseDir, join(dirname(f.target), 'browse'));
  assert.equal((await browserEnvironment(f.target)).browseDir, saved.browser.browseDir);
  await assert.rejects(f.bridge.execute({operation:'browser-set', backend:'chromium'}));
  assert.deepEqual((await f.get(f.target,'settings.json')).zepi.browser,
    {backend:'browse', browseTools:'execute', browseCli:'C:\\tools\\browse\\'});
  const customDir = join(f.target, 'custom-browse');
  const custom = await f.bridge.execute({operation:'browser-set', browseDir:customDir});
  assert.equal(custom.browser.browseDir, customDir);
  assert.equal((await browserEnvironment(f.target)).browseDir, customDir);
  await assertPrivateMode(join(f.target,"settings.json"));
});
