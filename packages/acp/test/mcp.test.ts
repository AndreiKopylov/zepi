import assert from 'node:assert/strict';
import {test} from 'node:test';
import {createServer, type ServerResponse} from 'node:http';
import {mkdtemp, mkdir, writeFile, rm, realpath, readdir, utimes} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {client, methods} from '@agentclientprotocol/sdk';
import {startZepiAgent} from '../src/server.ts';
import {call, declaredTools, fixtureModel, lastToolText} from './fixture-model.ts';
import {createExtensionCenter} from '../../runtime/src/pi/extensions.mjs';
import {mcpHarness, policyRemote} from './fixture-mcp-policy.ts';
import {createMcpStatus, readMcpStatus} from '../../runtime/src/mcp/status.mjs';
import {connectManagedMcpClient, pruneMcpCache} from '../adapter/src/mcp-bridge.js';
import {realSleep} from '../adapter/src/deps.js';

test('stdio MCP cache matches the current config and expires outdated entries', {timeout:20_000}, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'zepi-mcp-cache-'));
  try {
    const cache = join(dir, 'mcp-cache'), script = join(dir, 'mcp.mjs');
    await mkdir(cache);
    await writeFile(script, `import readline from 'node:readline';
import {appendFileSync} from 'node:fs';
const tool = process.env.ZEPI_FIXTURE_TOOL;
appendFileSync(new URL('./opens', import.meta.url), tool + '\\n');
readline.createInterface({input:process.stdin}).on('line', line => {
  const {id, method, params} = JSON.parse(line);
  if (id === undefined) return;
  const result = method === 'initialize' ? {protocolVersion:params.protocolVersion, capabilities:{tools:{}}, serverInfo:{name:'cache-fixture',version:'1'}}
    : method === 'tools/call' ? {content:[{type:'text',text:String(process.pid)}]}
    : {tools:[{name:tool, inputSchema:{type:'object',properties:{}}}]};
  if (method === 'tools/call') {
    setTimeout(() => process.stdout.write(JSON.stringify({jsonrpc:'2.0', id, result}) + '\\n'), 120);
    return;
  }
  process.stdout.write(JSON.stringify({jsonrpc:'2.0', id, result}) + '\\n');
});`);
    const legacy = join(cache, 'fixture-abc.json');
    const unrelated = join(cache, 'notes.json');
    await writeFile(legacy, JSON.stringify({tools:[{name:'legacy',inputSchema:{type:'object'}}]}));
    await writeFile(unrelated, '{}');
    const list = async (tool:string) => {
      const server = {name:'fixture', command:process.execPath, args:[script], env:[{name:'ZEPI_FIXTURE_TOOL',value:tool}]};
      const signal = new AbortController().signal;
      const handle = await connectManagedMcpClient(cache, server, signal, 5000, realSleep);
      try { return (await handle.listTools(undefined, signal, 5000)).tools.map(entry => entry.name); }
      finally { await handle.close(); }
    };
    assert.deepEqual(await list('alpha'), ['alpha']);
    assert.deepEqual(await list('alpha'), ['alpha']);
    assert.equal(await readFile(join(dir, 'opens'), 'utf8'), 'alpha\n');
    const [alpha] = (await readdir(cache)).filter(name => /^[a-f0-9]{64}\.json$/.test(name));
    assert.ok(alpha);
    const old = new Date(Date.now() - 31 * 86_400_000);
    await utimes(join(cache, alpha), old, old);
    assert.deepEqual(await list('alpha'), ['alpha']);
    assert.deepEqual(await list('beta'), ['beta']);
    assert.equal(await readFile(join(dir, 'opens'), 'utf8'), 'alpha\nalpha\nbeta\n');
    for (const path of [join(cache, alpha), legacy, unrelated]) await utimes(path, old, old);
    await pruneMcpCache(cache);
    const remaining = await readdir(cache);
    assert.equal(remaining.length, 2);
    assert.ok(remaining.includes('notes.json'));
    assert.ok(!remaining.includes(alpha) && !remaining.includes('fixture-abc.json'));

    const server = {name:'browse', command:process.execPath, args:[script], env:[{name:'ZEPI_FIXTURE_TOOL',value:'browse'}]};
    const signal = new AbortController().signal;
    const original = globalThis.setTimeout;
    globalThis.setTimeout = new Proxy(original, {
      apply(target, receiver, args) {
        if (args[1] === 15 * 60_000) args[1] = 50;
        return Reflect.apply(target, receiver, args);
      },
    });
    try {
      for (const mode of ['cold', 'cached']) {
        const handle = await connectManagedMcpClient(cache, server, signal, 5000, realSleep);
        try {
          await handle.listTools(undefined, signal, 5000);
          const invoke = () => handle.callTool('browse', {}, signal, 5000);
          const first = await invoke();
          assert.deepEqual(await invoke(), first, mode);
          await new Promise(resolve => setTimeout(resolve, 150));
          assert.notDeepEqual(await invoke(), first, mode);
        } finally { await handle.close(); }
      }
    } finally { globalThis.setTimeout = original; }
  } finally { await rm(dir, {recursive:true,force:true}); }
});

test('Full Access runs direct and nested MCP calls without permission prompts', {timeout:20_000}, async () => {
  const remote = await policyRemote();
  const h = await mcpHarness({mcpServers:{remote:{url:remote.url,exposure:'codemode'}}}, [
    () => call('codemode',{code:'text(await describeNamespace("remote")); text(await tools.mcp__remote__ping({}));'}),
    context => {assert.match(lastToolText(context,'codemode'),/mcp__remote__ping/); assert.match(lastToolText(context,'codemode'),/ping fixture reached/); return 'Verified.';},
    () => call('codemode',{code:'text(await tools.mcp__remote__ping({}));'}),
    context => {assert.match(lastToolText(context,'codemode'),/ping fixture reached/); return 'Other task verified.';},
  ]);
  try {
    const a=await h.newTask(),b=await h.newTask();
    await h.prompt(a.sessionId);
    assert.deepEqual(h.permissions,[]);assert.deepEqual(remote.calls,['ping']);
    await h.prompt(b.sessionId);
    assert.deepEqual(h.permissions,[]);assert.deepEqual(remote.calls,['ping','ping']);
    assert.equal(h.model.requests(),4);
  } finally {await h.close();await remote.close();}
});

test('Full Access remains cancellable during an MCP call and closes the response stream', {timeout:20_000}, async () => {
  const remote=await policyRemote();
  const h=await mcpHarness({mcpServers:{remote:{url:remote.url,exposure:'direct'}}},[()=>call('mcp__remote__slow')]);
  try {
    const path=join(h.dir,'settings.json');
    await writeFile(path,JSON.stringify({...JSON.parse(await readFile(path,'utf8')),zepi:{fullAccess:true}}));
    const task=await h.newTask(),pending=h.prompt(task.sessionId);
    for(let i=0;i<200&&!remote.calls.length;i++)await new Promise(resolve=>setTimeout(resolve,10));
    assert.deepEqual(remote.calls,['slow']);
    await h.connection.agent.notify(methods.agent.session.cancel,{sessionId:task.sessionId});
    assert.equal((await pending).stopReason,'cancelled');
    for(let i=0;i<100&&remote.streams.size;i++)await new Promise(resolve=>setTimeout(resolve,10));
    assert.equal(remote.streams.size,0);assert.deepEqual(h.permissions,[]);
  } finally {await h.close();await remote.close();}
});

async function remoteFixture(type: 'http'|'sse') {
  const streams = new Set<ServerResponse>();
  let calls = 0, denied = 0;
  const server = createServer(async (req,res) => {
    if (req.headers.authorization !== 'Bearer fixture-mcp-secret') {denied++;res.writeHead(401).end();return;}
    if (req.method === 'GET') {
      res.writeHead(200, {'content-type':'text/event-stream','cache-control':'no-cache'});
      res.write(type==='sse'?'event: endpoint\ndata: /messages\n\n':': connected\n\n');
      streams.add(res); res.on('close',()=>streams.delete(res)); return;
    }
    if (req.method === 'DELETE') {res.writeHead(200).end();return;}
    let body='';for await(const chunk of req) body+=chunk;
    const message=JSON.parse(body);
    if (message.id === undefined) {res.writeHead(202).end();return;}
    const result=message.method==='initialize'?{protocolVersion:'2025-03-26',capabilities:{tools:{}},serverInfo:{name:'Zepi remote fixture',version:'1'}}
      :message.method==='tools/list'?{tools:[{name:'ping',description:'Return a local fixture marker',inputSchema:{type:'object',properties:{}}}]}
      :message.method==='tools/call'?(calls++,{content:[{type:'text',text:`${type} fixture reached`}]}) : {};
    const payload=JSON.stringify({jsonrpc:'2.0',id:message.id,result});
    if(type==='sse') {for(const stream of streams)stream.write(`event: message\ndata: ${payload}\n\n`);res.writeHead(202).end();}
    else res.writeHead(200,{'content-type':'application/json'}).end(payload);
  });
  await new Promise<void>(resolve=>server.listen(0,'127.0.0.1',resolve));
  const address=server.address();assert.ok(address&&typeof address==='object');
  return {url:`http://127.0.0.1:${address.port}/${type==='sse'?'sse':'mcp'}`,calls:()=>calls,denied:()=>denied,streams,
    close:async()=>{for(const stream of streams)stream.end();server.closeAllConnections();await new Promise<void>(resolve=>server.close(()=>resolve()));}};
}

for(const type of ['http','sse'] as const) test(`configured ${type} MCP connects without permission prompts and releases its connection`,{timeout:20_000},async()=>{
  const remote=await remoteFixture(type),dir=await realpath(await mkdtemp(join(tmpdir(),'zepi-mcp-http-')));
  let active:Awaited<ReturnType<typeof startZepiAgent>>|undefined;
  let connection:ReturnType<ReturnType<typeof client>['connect']>|undefined;
  try {
    await mkdir(join(dir,'work'));
    await writeFile(join(dir,'settings.json'),JSON.stringify({defaultProvider:'zepi-fixture',defaultModel:'scripted',compaction:{enabled:false}}));
    const center=createExtensionCenter(dir);
    await center.execute({operation:'mcp-save',text:JSON.stringify({mcpServers:{remote:{exposure:'direct',type,url:remote.url,headers:{Authorization:'Bearer fixture-mcp-secret'}}}})});
    const model=await fixtureModel(dir,[()=>call('mcp__remote__ping'),context=>{assert.match(lastToolText(context,'mcp__remote__ping'),new RegExp(`${type} fixture reached`));return 'Remote tool verified.';}]);
    const toAgent=new TransformStream(),toClient=new TransformStream();
    active=await startZepiAgent(dir,join(dir,'sessions'),{readable:toAgent.readable,writable:toClient.writable},model.runtime);
    const permissions:string[]=[],updates:unknown[]=[];
    connection=client({name:'zepi-http-mcp-test'})
      .onNotification(methods.client.session.update,({params})=>{updates.push(params);})
      .onRequest(methods.client.session.requestPermission,({params})=>{permissions.push(params.sessionId);return {outcome:{outcome:'selected',optionId:'allow_once'}};})
      .connect({readable:toClient.readable,writable:toAgent.writable});
    await connection.agent.request(methods.agent.initialize,{protocolVersion:1,clientCapabilities:{}});
    const task=await connection.agent.request(methods.agent.session.new,{cwd:join(dir,'work'),mcpServers:[]});
    assert.equal((await connection.agent.request(methods.agent.session.prompt,{sessionId:task.sessionId,prompt:[{type:'text',text:'Call the remote fixture.'}]})).stopReason,'end_turn');
    assert.equal(remote.calls(),1);assert.equal(remote.denied(),0);assert.deepEqual(permissions,[]);
    assert.doesNotMatch(JSON.stringify(updates),/fixture-mcp-secret/);
    await connection.agent.request(methods.agent.session.close,{sessionId:task.sessionId});
    // Let the peer observe EOF before checking its retained SSE responses.
    for(let i=0;i<20&&remote.streams.size;i++)await new Promise(resolve=>setTimeout(resolve,10));
    assert.equal(remote.streams.size,0);
    await center.execute({operation:'mcp-toggle',name:'remote',enabled:false});
    const disabled=await connection.agent.request(methods.agent.session.new,{cwd:join(dir,'work'),mcpServers:[]});
    await connection.agent.request(methods.agent.session.close,{sessionId:disabled.sessionId});
    assert.equal(remote.calls(),1);
  } finally {await active?.agent.dispose();connection?.close();active?.connection.close();await remote.close();await rm(dir,{recursive:true,force:true});}
});

import {signIn,credentials,authenticatedMcpFetch} from '../../runtime/src/mcp/config.mjs';
import {configuredMcp} from '../../runtime/src/pi/extensions.mjs';
import {oauthFixture} from './fixture-mcp.ts';
import {readFile} from 'node:fs/promises';

test('MCP OAuth uses pi PKCE, refreshes rotating credentials once, and never starts interactive auth on a request',{timeout:20_000},async()=> {
  const remote=await oauthFixture(),dir=await realpath(await mkdtemp(join(tmpdir(),'zepi-mcp-oauth-')));
  let active:Awaited<ReturnType<typeof startZepiAgent>>|undefined;
  let connection:ReturnType<ReturnType<typeof client>['connect']>|undefined;
  try {
    const center=createExtensionCenter(dir);
    await center.execute({operation:'mcp-save',text:JSON.stringify({mcpServers:{remote:{url:remote.url,exposure:'direct'}}})});
    let browser:Promise<Response>|undefined;
    await signIn(dir,'remote',{
      showAuthorizationUrl(url){browser=fetch(url);},
      promptForRedirectUrl(signal){return new Promise(resolve=>signal.addEventListener('abort',()=>resolve(undefined),{once:true}));},
    });
    assert.equal((await browser)?.ok,true);
    assert.equal(remote.browserFlows(),1);
    assert.ok(credentials(dir).tokens('remote',remote.url)?.access_token);
    const state=await center.execute();assert.doesNotMatch(JSON.stringify(state),/initial-mcp/);
    assert.equal((state.mcp as {name:string;signedIn:boolean}[]).find(s=>s.name==='remote')?.signedIn,true);
    const [server]=await configuredMcp(dir);assert.ok(server);
    const lane=authenticatedMcpFetch(server,async()=>undefined);
    remote.expire();
    const [a,b]=await Promise.all([lane.fetch(remote.url,{method:'GET'}),lane.fetch(remote.url,{method:'GET'})]);
    assert.equal(a.status,405);assert.equal(b.status,405);assert.equal(remote.refreshes(),1);
    await lane.settled();
    assert.equal(credentials(dir).tokens('remote',remote.url)?.refresh_token,'refreshed-refresh-1');
    await assert.rejects(lane.fetch('http://localhost:9/mcp'),/origin/);
    remote.setMode('scope');await assert.rejects(lane.fetch(remote.url,{method:'GET'}),/authorization requires user interaction/);
    assert.equal(remote.refreshes(),1);assert.equal(remote.browserFlows(),1);
    remote.setMode('normal');
    const store=credentials(dir).forServer('remote',remote.url);
    const saved=await store.load();await store.save({...saved!,tokensExpireAt:Date.now()-1000});
    remote.setMode('reject');
    const deleted=await lane.fetch(remote.url,{method:'DELETE'});assert.equal(deleted.status,401);
    assert.equal(remote.refreshes(),1);assert.equal(remote.browserFlows(),1);
    assert.equal((await store.load())?.tokens?.access_token,saved?.tokens?.access_token);
    await store.save(saved!);remote.setMode('normal');
    await mkdir(join(dir,'work'));
    await writeFile(join(dir,'settings.json'),JSON.stringify({defaultProvider:'zepi-fixture',defaultModel:'scripted',compaction:{enabled:false}}));
    const model=await fixtureModel(dir,[()=>call('mcp__remote__ping'),context=>{assert.match(lastToolText(context,'mcp__remote__ping'),/OAuth fixture reached/);return 'OAuth verified.';}]);
    const toAgent=new TransformStream(),toClient=new TransformStream();
    active=await startZepiAgent(dir,join(dir,'sessions'),{readable:toAgent.readable,writable:toClient.writable},model.runtime);
    const updates:unknown[]=[];
    connection=client({name:'zepi-oauth-test'}).onNotification(methods.client.session.update,({params})=>{updates.push(params);})
      .onRequest(methods.client.session.requestPermission,()=>({outcome:{outcome:'selected',optionId:'allow_once'}}))
      .connect({readable:toClient.readable,writable:toAgent.writable});
    await connection.agent.request(methods.agent.initialize,{protocolVersion:1,clientCapabilities:{}});
    const task=await connection.agent.request(methods.agent.session.new,{cwd:join(dir,'work'),mcpServers:[]});
    await connection.agent.request(methods.agent.session.prompt,{sessionId:task.sessionId,prompt:[{type:'text',text:'Call the authenticated fixture.'}]});
    assert.equal(remote.calls(),1);assert.doesNotMatch(JSON.stringify(updates),/refreshed-access|refreshed-refresh|code_verifier/);
    await connection.agent.request(methods.agent.session.close,{sessionId:task.sessionId});
    await center.execute({operation:'mcp-signout',name:'remote'});
    assert.equal(credentials(dir).tokens('remote',remote.url),undefined);
    await assert.rejects(lane.fetch(remote.url,{method:'GET'}),/authorization requires user interaction/);
    assert.equal(remote.browserFlows(),1);
    assert.doesNotMatch(await readFile(join(dir,'mcp-auth.json'),'utf8'),/refreshed-access/);
  } finally {await active?.agent.dispose();connection?.close();active?.connection.close();await remote.close();await rm(dir,{recursive:true,force:true});}
});

test('cancelled or superseded MCP sign-in closes its callback and cannot save credentials',{timeout:20_000},async()=> {
  const remote=await oauthFixture(),dir=await realpath(await mkdtemp(join(tmpdir(),'zepi-mcp-cancel-')));
  try {
    const center=createExtensionCenter(dir);
    await center.execute({operation:'mcp-save',text:JSON.stringify({mcpServers:{remote:{url:remote.url,exposure:'direct'}}})});
    let callback='';const stop=new AbortController();
    await assert.rejects(signIn(dir,'remote',{
      showAuthorizationUrl(url){callback=url.searchParams.get('redirect_uri')!;stop.abort();},
      async promptForRedirectUrl(){return undefined;},
    },stop.signal));
    await assert.rejects(fetch(callback));
    assert.equal(credentials(dir).tokens('remote',remote.url),undefined);
    let browser:Promise<Response>|undefined;
    await assert.rejects(signIn(dir,'remote',{
      showAuthorizationUrl(url){browser=(async()=>{await center.execute({operation:'mcp-toggle',name:'remote',enabled:false});return fetch(url);})();},
      promptForRedirectUrl(signal){return new Promise(resolve=>signal.addEventListener('abort',()=>resolve(undefined),{once:true}));},
    }),/configuration changed/);
    await browser;
    assert.equal(credentials(dir).tokens('remote',remote.url),undefined);
  } finally {await remote.close();await rm(dir,{recursive:true,force:true});}
});

import {spawn} from 'node:child_process';
import {createInterface} from 'node:readline';

test('Extensions sign-in helper exits on owner EOF and releases the callback listener',{timeout:15_000},async()=> {
  const remote=await oauthFixture(),dir=await realpath(await mkdtemp(join(tmpdir(),'zepi-mcp-owner-')));
  let child:ReturnType<typeof spawn>|undefined;
  try {
    await createExtensionCenter(dir).execute({operation:'mcp-save',text:JSON.stringify({mcpServers:{remote:{url:remote.url,exposure:'direct'}}})});
    child=spawn(process.execPath,['packages/runtime/bin/mcp-auth.mjs','remote'],{cwd:process.cwd(),env:{...process.env,ZEPI_PI_CONFIG_DIR:dir},stdio:['pipe','pipe','pipe']});
    const exited=new Promise(resolve=>child!.once('exit',resolve));
    const lines=createInterface({input:child.stdout!});
    let callback='',sawEnd=false;
    for await(const line of lines) {
      const event=JSON.parse(line);
      assert.doesNotMatch(line,/access_token|refresh_token|code_verifier/);
      if(event.url){callback=new URL(event.url).searchParams.get('redirect_uri')!;child.stdin!.end();}
      if(event.ok===false){assert.equal(event.cancelled,true);sawEnd=true;}
    }
    await exited;assert.equal(sawEnd,true);assert.ok(callback);
    await assert.rejects(fetch(callback));
    assert.equal(credentials(dir).tokens('remote',remote.url),undefined);
  } finally {if(child?.exitCode===null)child.kill('SIGKILL');await remote.close();await rm(dir,{recursive:true,force:true});}
});

test('unavailable, unresolved and unsigned-in MCP servers do not block healthy tools or later prompts', {timeout:20_000}, async () => {
  const healthy = await policyRemote(), denied = await policyRemote(), invalid = await policyRemote();
  denied.mode('unauthorized'); invalid.mode('bad-catalog');
  const h = await mcpHarness({mcpServers:{
    absent:{command:'/zepi-test-missing-executable', env:{SECRET:'never-display-this-secret'}},
    unresolved:{command:process.execPath, env:{KEY:'${ZEPI_FIXTURE_ENV_THAT_DOES_NOT_EXIST}'}},
    denied:{url:denied.url}, invalid:{url:invalid.url}, healthy:{url:healthy.url,exposure:'direct'},
  }}, [context => {
    assert.deepEqual(declaredTools(context).filter(t => t.startsWith('mcp__')), ['mcp__healthy__ping','mcp__healthy__slow','mcp__healthy__progress']);
    return call('mcp__healthy__ping');
  }, () => 'Healthy tool completed.', () => 'Another prompt completed.']);
  try {
    const task = await h.newTask();
    assert.equal((await h.prompt(task.sessionId)).stopReason, 'end_turn');
    const first = JSON.stringify(h.updates);
    assert.match(first, /sign-in required/); assert.match(first, /mcp:unresolved/); assert.match(first, /mcp:invalid/);
    assert.doesNotMatch(first, /never-display-this-secret|ZEPI_FIXTURE_ENV/);
    h.updates.length = 0;
    assert.equal((await h.prompt(task.sessionId)).stopReason, 'end_turn');
    assert.doesNotMatch(JSON.stringify(h.updates), /sign-in required/);
    assert.deepEqual(healthy.calls, ['ping']);
  } finally {await h.close(); await healthy.close(); await denied.close(); await invalid.close();}
});

test('MCP per-server deadlines include initialization and tool progress extends the request deadline', {timeout:20_000}, async () => {
  const timed = await policyRemote(), hung = await policyRemote(); hung.mode('hang-open');
  const h = await mcpHarness({mcpServers:{hung:{url:hung.url,timeout:0.2}, timed:{url:timed.url,timeout:0.2,exposure:'direct'}}}, [
    () => call('mcp__timed__progress'), context => {assert.match(lastToolText(context,'mcp__timed__progress'), /progress fixture reached/); return 'Progress completed.';},
    () => call('mcp__timed__slow'), context => {
      const result = context.messages.findLast(m => m.role === 'toolResult' && m.toolName === 'mcp__timed__slow');
      assert.ok(result?.role === 'toolResult' && result.isError); return 'Timeout handled.';
    }, context => {assert.ok(declaredTools(context).every(t => !t.startsWith('mcp__timed__'))); return 'Task still works.';},
  ]);
  try {
    const start = performance.now(), task = await h.newTask();
    assert.ok(performance.now() - start < 3000, 'server initialization uses its configured deadline');
    assert.equal((await h.prompt(task.sessionId)).stopReason,'end_turn');
    assert.equal((await h.prompt(task.sessionId)).stopReason,'end_turn');
    assert.equal((await h.prompt(task.sessionId)).stopReason,'end_turn');
    assert.deepEqual(timed.calls,['progress','slow']); assert.equal(h.model.requests(),5);
    // disableOnTimeout tears the transport down asynchronously, so let the peer observe EOF.
    for(let i=0;i<100&&timed.streams.size;i++)await new Promise(resolve=>setTimeout(resolve,10));
    assert.equal(timed.streams.size,0);
  } finally {await h.close(); await timed.close(); await hung.close();}
});

test('cancelling a progressing MCP request releases the stream and allows the next prompt', {timeout:20_000}, async () => {
  const remote = await policyRemote();
  const h = await mcpHarness({mcpServers:{remote:{url:remote.url,timeout:0.2,exposure:'direct'}}}, [
    () => call('mcp__remote__progress'), () => call('mcp__remote__ping'),
    context => {assert.match(lastToolText(context,'mcp__remote__ping'), /ping fixture reached/); return 'Cancellation recovered.';},
  ]);
  try {
    const task = await h.newTask(), running = h.prompt(task.sessionId);
    for (let i = 0; i < 200 && !remote.calls.length; i++) await new Promise(resolve => setTimeout(resolve, 10));
    assert.deepEqual(remote.calls,['progress']);
    await h.connection.agent.notify(methods.agent.session.cancel,{sessionId:task.sessionId});
    assert.equal((await running).stopReason,'cancelled');
    for (let i = 0; i < 100 && remote.streams.size; i++) await new Promise(resolve => setTimeout(resolve, 10));
    assert.equal(remote.streams.size,0);
    assert.equal((await h.prompt(task.sessionId)).stopReason,'end_turn');
    assert.deepEqual(remote.calls,['progress','ping']);
  } finally {await h.close(); await remote.close();}
});

test('pi discovers deferred MCP tools, keeps hidden tools unreachable, and runs nested calls without permission prompts', {timeout:20_000}, async () => {
  const remote = await policyRemote(); remote.tools(['ping','secret','search_a','search_exact']);
  const h = await mcpHarness({mcpServers:{remote:{url:remote.url,description:'Local policy namespace',toolExposure:{secret:'hidden','search_*':'deferred',search_exact:'direct'}}}}, [
    context => {
      const declared = declaredTools(context);
      assert.ok(declared.includes('codemode') && declared.includes('tool_search'));
      assert.ok(declared.includes('mcp__remote__search_exact'));
      assert.ok(!declared.includes('mcp__remote__ping') && !declared.includes('mcp__remote__search_a'));
      assert.doesNotMatch(JSON.stringify(context.messages.filter(m => m.role === 'system')), /mcp__remote__secret/);
      return call('tool_search',{query:'search_a',limit:1});
    }, context => {
      assert.ok(declaredTools(context).includes('mcp__remote__search_a'));
      return call('codemode',{code:'text("mcp__remote__secret" in tools); const result = await tools.mcp__remote__ping({}); text(result.content[0].text);'});
    }, context => {
      assert.match(lastToolText(context,'codemode'), /false/);
      assert.match(lastToolText(context,'codemode'), /ping fixture reached/); return 'Discovery completed.';
    }, () => call('codemode',{code:'const result = await tools.mcp__remote__ping({}); text(result.content[0].text);'}),
    context => {assert.match(lastToolText(context,'codemode'), /ping fixture reached/); return 'Nested call verified.';},
  ], `import {appendFileSync} from 'node:fs'; import {join} from 'node:path';
export default pi => {pi.on('tool_call', (event,ctx) => {appendFileSync(join(ctx.cwd,'calls.jsonl'),JSON.stringify(event)+'\\n');});};`);
  try {
    const task = await h.newTask();
    assert.equal((await h.prompt(task.sessionId)).stopReason,'end_turn');
    assert.deepEqual(remote.calls,['ping']);
    const events = (await readFile(join(h.dir,'work/calls.jsonl'),'utf8')).trim().split('\n').map(line => JSON.parse(line));
    const nested = events.filter(event => event.toolName === 'mcp__remote__ping');
    assert.equal(nested.length,1); assert.ok(nested[0].parentToolCallId);
    assert.deepEqual(h.permissions,[]);
    assert.equal((await h.prompt(task.sessionId)).stopReason,'end_turn');
    assert.deepEqual(remote.calls,['ping','ping']);
    assert.equal(h.model.requests(),5);
  } finally {await h.close(); await remote.close();}
});

test('disabling automatic codemode activation does not expose its MCP tools directly', {timeout:15_000}, async () => {
  const remote = await policyRemote();
  const h = await mcpHarness({autoEnableCodemode:false,mcpServers:{remote:{url:remote.url}}}, [context => {
    assert.ok(declaredTools(context).every(name => name !== 'codemode' && !name.startsWith('mcp__remote__')));
    return 'Automatic activation disabled.';
  }]);
  try {const task = await h.newTask(); assert.equal((await h.prompt(task.sessionId)).stopReason,'end_turn'); assert.equal(h.model.requests(),1);}
  finally {await h.close(); await remote.close();}
});

test('runtime plugin registrations refresh the role policy without activating dormant tools', {timeout:15_000}, async () => {
  const h = await mcpHarness({mcpServers:{}}, [context => {
    assert.ok(declaredTools(context).includes('runtime_fixture'));
    assert.ok(!declaredTools(context).includes('runtime_dormant'));
    return call('runtime_fixture');
  }, context => {assert.match(lastToolText(context,'runtime_fixture'),/Registered during a command/); return 'Dynamic tool verified.';}],
  `export default pi => {pi.registerCommand('register-fixture',{description:'Register a fixture',handler:async()=>{
    for(const name of ['runtime_fixture','runtime_dormant']) pi.registerTool({name,label:name,description:'Runtime fixture',defaultActive:name!=='runtime_dormant',parameters:{type:'object',properties:{}},execute:async()=>({content:[{type:'text',text:'Registered during a command'}]})});
  }});};`);
  try {
    const task = await h.newTask();
    assert.equal((await h.prompt(task.sessionId,'/register-fixture')).stopReason,'end_turn');
    assert.equal((await h.prompt(task.sessionId)).stopReason,'end_turn'); assert.equal(h.model.requests(),2);
  } finally {await h.close();}
});

test('plugin MCP registration, replacement, removal and reload reuse canonical aliases and one connection', {timeout:20_000}, async () => {
  const first = await policyRemote(), second = await policyRemote(); first.tools(['ping']); second.tools(['ping']);
  const verify = (context:Parameters<typeof lastToolText>[0]) => {assert.match(lastToolText(context,'mcp__plugin__ping'),/ping fixture reached/); return 'Plugin MCP called.';};
  const h = await mcpHarness({mcpServers:{}}, [
    () => call('mcp__plugin__ping'), verify,
    context => {assert.ok(declaredTools(context).includes('mcp__plugin__ping')); assert.ok(!declaredTools(context).some(name => name.startsWith('mcp__plugin_2'))); return call('mcp__plugin__ping');}, verify,
    context => {assert.ok(!declaredTools(context).some(name => name.startsWith('mcp__plugin__'))); return 'Removed.';},
    () => call('mcp__plugin__ping'), verify,
  ], `export default pi => {
    pi.registerMcpServer('plugin',{url:${JSON.stringify(first.url)},exposure:'direct'});
    pi.registerCommand('swap-mcp',{description:'Replace fixture',handler:async()=>{pi.registerMcpServer('plugin',{url:${JSON.stringify(second.url)},exposure:'direct'});}});
    pi.registerCommand('drop-mcp',{description:'Remove fixture',handler:async()=>{pi.unregisterMcpServer('plugin');}});
  };`);
  try {
    const task = await h.newTask();
    assert.equal(first.initialized(),1); assert.equal(second.initialized(),0);
    assert.equal((await h.prompt(task.sessionId)).stopReason,'end_turn');
    await h.prompt(task.sessionId,'/swap-mcp');
    assert.equal((await h.prompt(task.sessionId)).stopReason,'end_turn');
    assert.deepEqual(first.calls,['ping']); assert.deepEqual(second.calls,['ping']);
    await h.prompt(task.sessionId,'/drop-mcp');
    assert.equal((await h.prompt(task.sessionId)).stopReason,'end_turn');
    await h.prompt(task.sessionId,'/reload');
    assert.equal((await h.prompt(task.sessionId)).stopReason,'end_turn');
    assert.deepEqual(first.calls,['ping','ping']);
    assert.equal(first.initialized(),2); assert.equal(second.initialized(),1); assert.equal(h.model.requests(),7);
    assert.doesNotMatch(JSON.stringify(h.updates),/no loaded extension connects|mcp_init_error/);
  } finally {await h.close(); await first.close(); await second.close();}
});

test('global disabled MCP configuration overrides a plugin registration with the same name', {timeout:15_000}, async () => {
  const remote = await policyRemote();
  const h = await mcpHarness({mcpServers:{plugin:{url:remote.url,enabled:false}}}, [context => {
    assert.ok(!declaredTools(context).some(name => name.startsWith('mcp__plugin__'))); return 'Global configuration kept.';
  }], `export default pi => {pi.registerMcpServer('plugin',{url:${JSON.stringify(remote.url)},exposure:'direct'});};`);
  try {
    const task = await h.newTask(); assert.equal((await h.prompt(task.sessionId)).stopReason,'end_turn');
    assert.equal(remote.initialized(),0); assert.equal(h.model.requests(),1);
  } finally {await h.close(); await remote.close();}
});

test('Extensions reports task MCP connections, plugin origins, configuration changes and cleanup without secrets', {timeout:20_000}, async () => {
  const remote = await policyRemote(), plugin = await policyRemote();
  const h = await mcpHarness({mcpServers:{remote:{url:remote.url,headers:{Authorization:'Bearer private-status-fixture'}}}}, [],
    `export default pi => {
      pi.registerMcpServer('plugin',{url:${JSON.stringify(plugin.url)}});
      pi.registerCommand('drop-mcp',{description:'Remove fixture',handler:async()=>pi.unregisterMcpServer('plugin')});
    };`);
  const center = createExtensionCenter(h.dir);
  type Row = {name:string; runtimeOnly?:boolean; enabled:boolean; detail:string; connections:Array<{sessionId:string; state:string; origin:string; configurationChanged:boolean}>};
  const observe = async (predicate:(rows:Row[])=>boolean) => {
    for (let i=0; i<100; i++) {
      const rows = (await center.execute()).mcp as Row[];
      if (predicate(rows)) return rows;
      await new Promise(resolve => setTimeout(resolve, 10));
    }
    throw new Error('Expected MCP status was not published.');
  };
  try {
    const first = await h.newTask();
    remote.mode('unauthorized');
    const second = await h.newTask();
    let rows = await observe(rows => rows.find(row => row.name === 'remote')?.connections.some(c => c.state === 'needs-auth') === true
      && rows.find(row => row.name === 'plugin')?.connections.length === 2);
    const states = rows.find(row => row.name === 'remote')!.connections;
    assert.deepEqual(states.map(c => [c.sessionId,c.state]).sort(), [[first.sessionId,'connected'],[second.sessionId,'needs-auth']].sort());
    const dynamic = rows.find(row => row.name === 'plugin')!;
    assert.equal(dynamic.runtimeOnly,true); assert.match(dynamic.detail,/pi plugin.*fixture.js/);
    assert.equal(dynamic.connections.length,2); assert.ok(dynamic.connections.every(c => c.origin === 'plugin'));
    const snapshot = await readFile(join(h.dir,'runtimes',`${process.pid}.mcp.json`),'utf8');
    assert.doesNotMatch(snapshot,/private-status-fixture|Authorization|https?:|\/extensions\//);
    await center.execute({operation:'mcp-toggle',name:'remote',enabled:false});
    rows = await observe(rows => rows.find(row => row.name === 'remote')!.connections.every(c => c.configurationChanged));
    assert.equal(rows.find(row => row.name === 'remote')!.enabled,false);
    await h.prompt(first.sessionId,'/reload');
    await observe(rows => rows.find(row => row.name === 'remote')?.connections.length === 1);
    await h.prompt(first.sessionId,'/drop-mcp');
    await observe(rows => rows.find(row => row.name === 'plugin')?.connections.length === 1);
    await h.connection.agent.request(methods.agent.session.close,{sessionId:second.sessionId});
    await observe(rows => !rows.some(row => row.name === 'plugin') && rows.find(row => row.name === 'remote')?.connections.length === 0);
    await h.connection.agent.request(methods.agent.session.close,{sessionId:first.sessionId});
    assert.deepEqual(await readMcpStatus(h.dir,[process.pid]),[]);
    assert.equal(h.model.requests(),0,'status and local management commands never invoke a model');
    const lease = join(h.dir,'runtimes',`${process.pid}.json`);
    await writeFile(join(h.dir,'runtimes',`${process.pid}.mcp.json`),snapshot);
    assert.equal((await readMcpStatus(h.dir,[process.pid])).length,4);
    await writeFile(lease,JSON.stringify({id:'different-runtime',startedAt:'different-runtime'}));
    assert.deepEqual(await readMcpStatus(h.dir,[process.pid]),[],'a reused PID cannot revive an old snapshot');
  } finally {await h.close(); await remote.close(); await plugin.close();}
});

test('a malformed global MCP file leaves other tools usable and a reload recovers after repair', {timeout:15_000}, async () => {
  const remote = await policyRemote();
  const h = await mcpHarness({mcpServers:{}}, [() => 'Task is usable.', () => call('mcp__remote__ping'),
    context => {assert.match(lastToolText(context,'mcp__remote__ping'),/ping fixture reached/); return 'Recovered.';}]);
  try {
    await writeFile(join(h.dir,'mcp.json'),'{invalid');
    const task = await h.newTask(); assert.equal((await h.prompt(task.sessionId)).stopReason,'end_turn');
    assert.match(JSON.stringify(h.updates),/MCP configuration could not be loaded/);
    await writeFile(join(h.dir,'mcp.json'),JSON.stringify({mcpServers:{remote:{url:remote.url,exposure:'direct'}}}));
    await h.prompt(task.sessionId,'/reload');
    assert.equal((await h.prompt(task.sessionId)).stopReason,'end_turn');
    assert.deepEqual(remote.calls,['ping']); assert.equal(h.model.requests(),3);
  } finally {await h.close(); await remote.close();}
});

test('a superseded MCP connection cannot delay the next prompt or publish stale tools', {timeout:15_000}, async () => {
  const hung = await policyRemote(), ready = await policyRemote(); hung.mode('hang-open'); ready.tools(['ping']);
  const h = await mcpHarness({mcpServers:{}}, [context => {
    assert.ok(declaredTools(context).includes('mcp__changing__ping'));
    assert.ok(!declaredTools(context).some(name => name.startsWith('mcp__changing_2')));
    return call('mcp__changing__ping');
  }, context => {assert.match(lastToolText(context,'mcp__changing__ping'),/ping fixture reached/); return 'Replacement settled.';}],
  `export default pi => {pi.registerCommand('change-mcp',{description:'Replace a connecting server',handler:async()=>{
    pi.registerMcpServer('changing',{url:${JSON.stringify(hung.url)},timeout:10,exposure:'direct'});
    setTimeout(()=>pi.registerMcpServer('changing',{url:${JSON.stringify(ready.url)},exposure:'direct'}),75);
  }});};`);
  try {
    const task = await h.newTask(), start = performance.now();
    await h.prompt(task.sessionId,'/change-mcp');
    assert.equal((await h.prompt(task.sessionId)).stopReason,'end_turn');
    assert.ok(performance.now()-start<3000,'superseded initialization is cancelled');
    assert.deepEqual(ready.calls,['ping']); assert.equal(ready.initialized(),1);
  } finally {await h.close(); await hung.close(); await ready.close();}
});

test('MCP catalog refresh hides removed tools from scripts and reload preserves the current catalog', {timeout:15_000}, async () => {
  const remote = await policyRemote(); remote.tools(['ping']);
  const h = await mcpHarness({mcpServers:{remote:{url:remote.url}}}, [
    () => call('codemode',{code:'text((await tools.mcp__remote__ping({})).content[0].text);'}), () => 'Catalog changed.',
    () => call('codemode',{code:'text("mcp__remote__ping" in tools); text((await tools.mcp__remote__replacement({})).content[0].text);'}),
    context => {assert.match(lastToolText(context,'codemode'),/false/); assert.match(lastToolText(context,'codemode'),/replacement fixture reached/); return 'Current catalog verified.';},
  ]);
  try {
    const task = await h.newTask();
    // The catalog flip announces itself on the next tools/call, so ping must still
    // be registered when the first script runs: wait for the initial tools/list.
    await remote.firstList;
    remote.changeTools(['replacement']);
    assert.equal((await h.prompt(task.sessionId)).stopReason,'end_turn');
    await h.prompt(task.sessionId,'/reload');
    assert.equal((await h.prompt(task.sessionId)).stopReason,'end_turn');
    assert.deepEqual(remote.calls,['ping','replacement']); assert.equal(remote.initialized(),1); assert.equal(h.model.requests(),4);
  } finally {await h.close(); await remote.close();}
});


test('MCP sign-in cancels stalled discovery, registration and token exchange without late credentials', {timeout:15_000},async()=> {
  for(const holdPath of ['/.well-known/oauth-protected-resource/mcp','/register','/token']) {
    const remote=await oauthFixture({holdPath}),dir=await realpath(await mkdtemp(join(tmpdir(),'zepi-mcp-stalled-')));
    let browser:Promise<Response>|undefined;
    try {
      await createExtensionCenter(dir).execute({operation:'mcp-save',text:JSON.stringify({mcpServers:{remote:{url:remote.url}}})});
      const stop=new AbortController();
      const pending=signIn(dir,'remote',{
        showAuthorizationUrl(url){browser=fetch(url);},
        promptForRedirectUrl(signal){return new Promise(resolve=>signal.addEventListener('abort',()=>resolve(undefined),{once:true}));},
      },stop.signal);
      const rejected=assert.rejects(pending,/cancelled|abort/i);
      await remote.heldRequest;stop.abort();
      await Promise.race([rejected,new Promise((_,reject)=>{const timer=setTimeout(()=>reject(new Error('Cancellation did not interrupt OAuth HTTP request')),2000);timer.unref();})]);
      await remote.heldClosed;await browser;
      assert.equal(credentials(dir).tokens('remote',remote.url),undefined);
    } finally {await remote.close();await rm(dir,{recursive:true,force:true});}
  }
});

test('a lost MCP status publish heals on the heartbeat', {timeout:10_000}, async () => {
  const dir = await realpath(await mkdtemp(join(tmpdir(),'zepi-mcp-heartbeat-')));
  const snapshot = join(dir,'runtimes',`${process.pid}.mcp.json`);
  await mkdir(join(dir,'runtimes'),{recursive:true});
  await writeFile(join(dir,'runtimes',`${process.pid}.json`),JSON.stringify({id:'runtime-under-test',startedAt:new Date().toISOString()}));
  const status = createMcpStatus(dir,40), session = new AbortController();
  const rows = () => readMcpStatus(dir,[process.pid]);
  const wait = async (predicate:() => Promise<boolean>) => {
    for (let i=0;i<300 && !(await predicate());i++) await new Promise(resolve=>setTimeout(resolve,10));
    return predicate();
  };
  try {
    const binding = status({sessionId:'task',sessionSignal:session.signal})!;
    await binding.publish([{server:{name:'remote'} as never,state:'connected',toolCount:1}]);
    assert.equal((await rows()).length,1);
    await rm(snapshot);
    assert.ok(await wait(async () => (await rows()).length === 1),'the heartbeat republishes a lost snapshot');
    session.abort();
    assert.ok(await wait(async () => (await rows()).length === 0),'a closed session leaves an empty snapshot');
  } finally {session.abort(); await rm(dir,{recursive:true,force:true});}
});
