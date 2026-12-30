import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { test } from "node:test";
import { mkdtemp, mkdir, writeFile, readFile, readdir, rm, utimes } from "node:fs/promises";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { createExtensionCenter, configuredMcp, renewLease } from "../../src/pi/extensions.mjs";

test("pi package lifecycle preserves filters, queues changes while loaded, and manages individual skills", async () => {
  const dir = await mkdtemp(join(tmpdir(), "zepi-extension-center-"));
  const pkg = join(dir, "fixture-package"), agent = join(dir, "agent");
  await mkdir(pkg); await mkdir(agent);
  await writeFile(join(pkg, "package.json"), JSON.stringify({name:"pi-fixture",version:"1.0.0",pi:{extensions:["extension.js"],skills:["SKILL.md"]}}));
  await writeFile(join(pkg, "extension.js"), "export default () => {};\n");
  await writeFile(join(pkg, "SKILL.md"), "---\nname: fixture-skill\ndescription: Test installed skill\n---\nFixture instructions.\n");
  await writeFile(join(agent, "settings.json"), JSON.stringify({customSetting:{retain:true},defaultThinkingLevel:"high"}));
  const center = createExtensionCenter(agent);
  try {
    let state = await center.execute({operation:"install",source:pkg});
    assert.equal(state.packages.length, 1); assert.equal(state.packages[0].version, "1.0.0"); assert.equal(state.packages[0].name, "pi-fixture");
    const source = state.packages[0].source;
    const skill = state.skills.find(s => s.name === "fixture-skill"); assert.equal(skill.enabled, true);
    state = await center.execute({operation:"toggle-resource",kind:"skills",path:skill.path,enabled:false});
    assert.equal(state.skills.find(s => s.path === skill.path).enabled, false);
    state = await center.execute({operation:"toggle-package",source,enabled:false});
    assert.equal(state.packages[0].enabled, false); assert.ok(state.extensions.every(e => e.path !== join(pkg,"extension.js") || !e.enabled));
    state = await center.execute({operation:"toggle-package",source,enabled:true});
    assert.equal(state.skills.find(s => s.path === skill.path).enabled, false, "restores the user's filters");
    const release = await center.acquireRuntime();
    state = await center.execute({operation:"remove",source:pkg});
    assert.equal(state.pending.length, 1); assert.equal(state.packages.length,1);
    await release();
    const releaseNext = await center.acquireRuntime();
    state = await center.execute(); assert.equal(state.packages.length, 0); assert.equal(state.pending.length,0);
    await releaseNext();
    const config = JSON.parse(await readFile(join(agent,"settings.json"),"utf8"));
    assert.equal(config.customSetting.retain,true); assert.equal(config.defaultThinkingLevel,"high");
    await assert.rejects(center.execute({operation:"install",source:"https://github.com/example/plugin"}), /npm/);
  } finally {await rm(dir,{recursive:true,force:true});}
});

test("disabling a skill writes a minus entry, enabling it removes the entry", async () => {
  const dir = await mkdtemp(join(tmpdir(), "zepi-skill-toggle-"));
  try {
    await mkdir(join(dir, "skills", "plain"), {recursive: true});
    await writeFile(join(dir, "skills", "plain", "SKILL.md"),
      ["---", "name: plain", "description: Standalone skill", "---", "Body.", ""].join(String.fromCharCode(10)));
    await writeFile(join(dir, "settings.json"), JSON.stringify({}));
    const center = createExtensionCenter(dir);
    let state = await center.execute();
    const skill = state.skills.find(entry => entry.name === "plain");
    assert.ok(skill, "the standalone skill is discovered");
    assert.equal(skill.enabled, true);

    state = await center.execute({operation:"toggle-resource", kind:"skills", path:skill.path, enabled:false});
    assert.equal(state.skills.find(entry => entry.path === skill.path).enabled, false);
    let config = JSON.parse(await readFile(join(dir, "settings.json"), "utf8"));
    assert.deepEqual(config.skills, [`-${skill.path}`]);

    state = await center.execute({operation:"toggle-resource", kind:"skills", path:skill.path, enabled:true});
    assert.equal(state.skills.find(entry => entry.path === skill.path).enabled, true);
    config = JSON.parse(await readFile(join(dir, "settings.json"), "utf8"));
    assert.equal((config.skills ?? []).some(entry => entry.includes("plain")), false, "no plus entry is written");
  } finally { await rm(dir, {recursive:true, force:true}); }
});

test("disabling a package skill kept as a plain include never enables the other skills", async () => {
  const dir = await mkdtemp(join(tmpdir(), "zepi-package-allowlist-"));
  const pkg = join(dir, "pkg"), agent = join(dir, "agent");
  await mkdir(pkg); await mkdir(agent);
  await writeFile(join(pkg, "package.json"), JSON.stringify({name:"pi-allow",version:"1.0.0",pi:{skills:["a.md","b.md"]}}));
  await writeFile(join(pkg, "a.md"), "---\nname: alpha\ndescription: First skill\n---\nA.\n");
  await writeFile(join(pkg, "b.md"), "---\nname: beta\ndescription: Second skill\n---\nB.\n");
  await writeFile(join(agent, "settings.json"), JSON.stringify({}));
  const center = createExtensionCenter(agent);
  try {
    let state = await center.execute({operation:"install", source:pkg});
    const source = state.packages[0].source;
    // Hand-written include-allowlist: only a.md autoloads, b.md is excluded by absence.
    const config = JSON.parse(await readFile(join(agent, "settings.json"), "utf8"));
    const i = config.packages.findIndex(p => (typeof p === "string" ? p : p.source) === source);
    config.packages[i] = {source, skills:["a.md"]};
    await writeFile(join(agent, "settings.json"), JSON.stringify(config));
    state = await center.execute();
    const alpha = state.skills.find(s => s.name === "alpha"), beta = state.skills.find(s => s.name === "beta");
    assert.equal(alpha.enabled, true); assert.equal(beta.enabled, false, "allowlist excludes beta");

    state = await center.execute({operation:"toggle-resource", kind:"skills", path:alpha.path, enabled:false});
    assert.equal(state.skills.find(s => s.path === alpha.path).enabled, false);
    assert.equal(state.skills.find(s => s.path === beta.path).enabled, false, "disabling alpha must not enable beta");

    state = await center.execute({operation:"toggle-resource", kind:"skills", path:beta.path, enabled:true});
    assert.equal(state.skills.find(s => s.path === beta.path).enabled, true, "force-include enables beta against the allowlist");
  } finally { await rm(dir, {recursive:true, force:true}); }
});

test("update checks report only packages with a newer version", async () => {
  const dir = await mkdtemp(join(tmpdir(), "zepi-extension-updates-"));
  await writeFile(join(dir, "settings.json"), "{}");
  const center = createExtensionCenter(dir);
  try {
    const empty = await center.execute({operation: "updates"});
    assert.deepEqual(empty.updates, [], "no packages means no registry work");
  } finally {await rm(dir, {recursive: true, force: true});}
});

test("Git package updates use pi's updater once the runtime closes", async () => {
  const dir = await mkdtemp(join(tmpdir(), "zepi-git-update-"));
  const upstream = join(dir, "upstream"), agent = join(dir, "agent");
  const checkout = join(agent, "git", "example.invalid", "fixture", "plugin");
  const source = "git:example.invalid/fixture/plugin";
  const git = (cwd, ...args) => execFileSync("git", ["-C", cwd, ...args], {encoding: "utf8", stdio: "pipe"}).trim();
  async function commit(body) {
    await writeFile(join(upstream, "README.md"), body);
    git(upstream, "add", "README.md");
    git(upstream, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", "-c", "commit.gpgsign=false", "commit", "-qm", body);
  }
  try {
    await mkdir(upstream);
    await mkdir(join(agent, "git", "example.invalid", "fixture"), {recursive: true});
    git(upstream, "init", "-q", "-b", "main");
    await commit("before");
    git(dir, "clone", "-q", upstream, checkout);
    await writeFile(join(agent, "settings.json"), JSON.stringify({packages: [source]}));
    await commit("after");
    await writeFile(join(checkout, "README.md"), "local edit");

    const center = createExtensionCenter(agent);
    assert.deepEqual((await center.execute({operation: "updates"})).updates, [source]);
    const release = await center.acquireRuntime();
    try {
      const state = await center.execute({operation: "update", source});
      assert.deepEqual(state.pending, [{operation: "update", source}]);
      assert.equal(await readFile(join(checkout, "README.md"), "utf8"), "local edit");
    } finally {await release();}

    assert.equal(await readFile(join(checkout, "README.md"), "utf8"), "after");
    assert.deepEqual((await center.execute()).pending, []);
    assert.deepEqual((await center.execute({operation: "updates"})).updates, []);
  } finally {await rm(dir, {recursive: true, force: true});}
});

test("abandoned runtime leases no longer block package changes", async () => {
  const dir = await mkdtemp(join(tmpdir(), "zepi-extension-leases-"));
  const leases = join(dir, "runtimes");
  await mkdir(leases);
  await writeFile(join(dir, "settings.json"), "{}");
  // A pid nobody owns; Windows reports it as EPERM rather than ESRCH.
  const gone = 4_194_303 + (process.pid % 1000);
  await writeFile(join(leases, `${gone}.json`), JSON.stringify({id: "gone", startedAt: new Date().toISOString()}));
  await writeFile(join(leases, `${gone}.mcp.json`), "{}");
  // A live-but-reused pid: only the age of the lease can tell it apart from a real runtime.
  await writeFile(join(leases, `${process.pid}.json`), JSON.stringify({id: "old", startedAt: "2020-01-01T00:00:00.000Z"}));
  const center = createExtensionCenter(dir);
  try {
    const state = await center.execute({operation: "status"});
    assert.equal(state.activeRuntimes, 0);
    assert.deepEqual(await readdir(leases), []);
  } finally {await rm(dir, {recursive: true, force: true});}
});

test("a live runtime lease is renewed instead of expiring after its TTL", async () => {
  const dir = await mkdtemp(join(tmpdir(), "zepi-extension-renewal-"));
  const leases = join(dir, "runtimes");
  await mkdir(leases);
  await writeFile(join(dir, "settings.json"), "{}");
  const path = join(leases, `${process.pid}.json`);
  await writeFile(path, JSON.stringify({id: "live-runtime", startedAt: "2020-01-01T00:00:00.000Z"}));
  const center = createExtensionCenter(dir);
  try {
    assert.equal((await center.execute({operation: "status"})).activeRuntimes, 0, "an unrenewed lease expires");
    await renewLease(path, "live-runtime");
    const lease = JSON.parse(await readFile(path, "utf8"));
    assert.equal(lease.id, "live-runtime", "renewal keeps the id the MCP status snapshot is bound to");
    assert.ok(Date.now() - Date.parse(lease.startedAt) < 60_000, "renewal resets the lease age");
    assert.equal((await center.execute({operation: "status"})).activeRuntimes, 1);
  } finally {await rm(dir, {recursive: true, force: true});}
});

test("only pi packages are searchable; MCP secrets stay out of list data and invalid edits preserve configuration", async () => {
  const dir = await mkdtemp(join(tmpdir(), "zepi-mcp-manager-"));
  const center = createExtensionCenter(dir, async url => {
    assert.match(url.searchParams.get("text"), /keywords:pi-package/);
    return new Response(JSON.stringify({objects:[{package:{name:"pi-real",keywords:["pi-package"],version:"1"}},{package:{name:"unrelated",keywords:[]}}]}));
  });
  try {
    const found = await center.execute({operation:"search",query:"browser"}); assert.deepEqual(found.results.map(p => p.name),["pi-real"]);
    const text = JSON.stringify({mcpServers:{local:{command:process.execPath,args:["fixture.js"],env:{KEY:"do-not-list"}},remote:{url:"http://127.0.0.1:9001",headers:{Authorization:"do-not-list"},disabled:true}}});
    const state = await center.execute({operation:"mcp-save",text});
    assert.doesNotMatch(JSON.stringify(state),/do-not-list/);
    const servers = await configuredMcp(dir); assert.equal(servers.length,1); assert.equal(servers[0].env[0].value,"do-not-list");
    await assert.rejects(center.execute({operation:"mcp-save",text:'{"mcpServers":{"broken":{"url":"file:///bad"}}}'}),/Invalid URL/);
    assert.equal((await configuredMcp(dir)).length,1);
    for (const server of [{url:"http://localhost",type:"websocket"},{command:"node",type:"http"},{url:"http://localhost",type:"stdio"}]) {
      await assert.rejects(center.execute({operation:"mcp-save",text:JSON.stringify({mcpServers:{invalid:server}})}),/Invalid transport/);
    }
    assert.equal((await configuredMcp(dir)).length,1);
    const edit = await center.execute({operation:"mcp-read"});
    await center.execute({operation:"mcp-toggle",name:"local",enabled:false}); assert.equal((await configuredMcp(dir)).length,0);
    await assert.rejects(center.execute({operation:"mcp-save",text:edit.text,revision:edit.revision}), /configuration changed/);
    assert.equal((await configuredMcp(dir)).length,0);
    await center.execute({operation:"mcp-remove",name:"local"});
    assert.equal((await center.execute()).mcp.filter(s => !s.builtin).length,1);
    await assert.rejects(center.execute({operation:"search-skills",query:"x"}),/Unsupported/);
  } finally {await rm(dir,{recursive:true,force:true});}
});


test("extension lock serializes startup, prevents overlapping mutations and recovers an abandoned lock", async () => {
  const dir = await mkdtemp(join(tmpdir(), "zepi-extension-lock-"));
  const center = createExtensionCenter(dir);
  const lock = join(dir, ".extensions.lock.lock");
  try {
    await mkdir(lock);
    await assert.rejects(center.execute({operation:"retry"}), /Another extension operation/);
    const pending = center.acquireRuntime();
    let acquired = false;
    pending.then(() => {acquired = true;});
    await new Promise(resolve => setTimeout(resolve, 150));
    assert.equal(acquired, false, "startup waits while another operation holds the lock");
    await rm(lock, {recursive:true});
    const firstRelease = await pending;
    assert.equal((await center.execute()).activeRuntimes, 1);
    await firstRelease();
    await mkdir(lock);
    const old = new Date(Date.now() - 30_000);
    await utimes(lock, old, old);
    const release = await center.acquireRuntime();
    await release();
    await assert.rejects(readFile(lock), {code:"ENOENT"});
  } finally {await rm(dir, {recursive:true, force:true});}
});

test('MCP add merges one snippet, refuses clashes and stale revisions', async()=> {
  const dir=await mkdtemp(join(tmpdir(),'zepi-mcp-add-'));
  const center=createExtensionCenter(dir);
  try {
    await center.execute({operation:'mcp-save',text:JSON.stringify({autoEnableCodemode:false,mcpServers:{keep:{command:'node'}}})});
    const before=await center.execute({operation:'mcp-read'});
    const added=await center.execute({operation:'mcp-add',text:JSON.stringify({docs:{url:'https://example.invalid/mcp'}}),revision:before.revision});
    assert.deepEqual(added.mcp.filter(s=>!s.builtin).map(s=>s.name).sort(),['docs','keep']);
    const stored=JSON.parse(await readFile(join(dir,'mcp.json'),'utf8'));
    assert.equal(stored.mcpServers.keep.command,'node');
    assert.equal(stored.mcpServers.docs.url,'https://example.invalid/mcp');
    assert.equal(stored.autoEnableCodemode,false,'add preserves top-level flags');
    await assert.rejects(center.execute({operation:'mcp-add',text:JSON.stringify({keep:{command:'node'}})}),/already configured/);
    await assert.rejects(center.execute({operation:'mcp-add',text:'not json'}));
    await assert.rejects(center.execute({operation:'mcp-add',text:JSON.stringify({other:{command:'node'}}),revision:'stale'}),/changed/);
    assert.deepEqual(JSON.parse(await readFile(join(dir,'mcp.json'),'utf8')),stored);
    // A pasted fragment tolerates a line comment and a trailing comma together.
    const relaxed=await center.execute({operation:'mcp-add',text:'"relaxed": { "url": "https://example.invalid/mcp" }, // trailing note\n'});
    assert.ok(relaxed.mcp.some(s=>s.name==='relaxed'),'comment + trailing comma fragment parses');
    const storedRelaxed=JSON.parse(await readFile(join(dir,'mcp.json'),'utf8'));
    assert.equal(storedRelaxed.autoEnableCodemode,false);
    assert.equal(storedRelaxed.mcpServers.relaxed.url,'https://example.invalid/mcp');
  }finally {await rm(dir,{recursive:true,force:true});}
});

test('MCP follows pi enabled, env interpolation and validation without resolving secrets during inspection', async()=> {
  const dir=await mkdtemp(join(tmpdir(),'zepi-mcp-config-'));
  const center=createExtensionCenter(dir);
  process.env.ZEPI_MCP_FIXTURE_SECRET='config-fixture-secret';
  try {
    const config={mcpServers:{legacy:{command:'node',disabled:true},pi:{command:'node',enabled:false},local:{command:'node',enabled:true,disabled:true,env:{KEY:'${ZEPI_MCP_FIXTURE_SECRET}'}},remote:{type:'sse',url:'http://127.0.0.1:9001',headers:{Authorization:'Bearer ${ZEPI_MCP_FIXTURE_SECRET}'}}}};
    const state=await center.execute({operation:'mcp-save',text:JSON.stringify(config)});
    assert.doesNotMatch(JSON.stringify(state),/config-fixture-secret|ZEPI_MCP_FIXTURE_SECRET/);
    const configured=await configuredMcp(dir);
    assert.deepEqual(configured.map(s=>s.name),['local','remote']);
    assert.equal(configured[0].env[0].value,'config-fixture-secret');
    assert.equal(configured[1].type,'sse');
    assert.equal(configured[1].headers[0].value,'Bearer config-fixture-secret');
    const stored=JSON.parse(await readFile(join(dir,'mcp.json'),'utf8'));
    assert.equal(stored.mcpServers.legacy.enabled,false);
    assert.equal(stored.mcpServers.local.enabled,true);
    assert.equal(stored.mcpServers.local.disabled,undefined);
    assert.equal(stored.mcpServers.local.env.KEY,'${ZEPI_MCP_FIXTURE_SECRET}');
    for (const server of [{command:'node',timeout:0},{url:'http://localhost',oauth:{callbackUrl:'https://evil.invalid/callback'}},{url:'http://remote.invalid',auth:{provider:'test'}},{command:'node',enabled:'no'},{command:'node',toolExposure:{secret:'typo'}}]) {
      await assert.rejects(center.execute({operation:'mcp-save',text:JSON.stringify({mcpServers:{bad:server}})}));
    }
    delete process.env.ZEPI_MCP_FIXTURE_SECRET;
    assert.equal((await center.execute()).mcp.filter(s => !s.builtin).length,4,'inspection does not resolve credentials');
    const unresolved = await configuredMcp(dir);
    assert.deepEqual(unresolved.map(server => server[Symbol.for('zepi.pi.mcp.options')].unresolved), [true, true]);
    assert.doesNotMatch(JSON.stringify(unresolved), /ZEPI_MCP_FIXTURE_SECRET|config-fixture-secret/);
  }finally {delete process.env.ZEPI_MCP_FIXTURE_SECRET;await rm(dir,{recursive:true,force:true});}
});
