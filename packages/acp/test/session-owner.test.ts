import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {existsSync} from 'node:fs';
import {test} from 'node:test';
import {mkdtemp, readFile, readdir, realpath, rename, rm, utimes, writeFile} from 'node:fs/promises';
import {setTimeout as delay} from 'node:timers/promises';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {spawn} from 'node:child_process';
import {once} from 'node:events';
import {client, methods} from '@agentclientprotocol/sdk';
import {startZepiAgent} from '../src/server.ts';
import {sessionOwners} from '../src/session-owner.ts';
import {fixtureModel} from './fixture-model.ts';

const leasePath = (dir: string, id: string) => join(dir, 'session-owners', createHash('sha256').update(id).digest('hex')+'.json');
const fsError = (code: string) => Object.assign(new Error(`Injected ${code}`), {code});
function latch() {
  let resolve!: () => void;
  const promise=new Promise<void>(done=>{resolve=done;});
  return {promise,resolve};
}
async function waitFor(check: () => boolean) {
  for (let i=0; i<200; i++) {
    if (check()) return;
    await delay(10);
  }
  assert.fail('Timed out waiting for the heartbeat');
}

test('two ACP owners cannot reopen or replay the same task until cleanup; failures release the claim', {timeout:30_000}, async () => {
  const dir = await realpath(await mkdtemp(join(tmpdir(), 'zepi-task-owner-')));
  await writeFile(join(dir, 'settings.json'), JSON.stringify({defaultProvider:'zepi-fixture',defaultModel:'scripted',compaction:{enabled:false}}));
  const fixture = await fixtureModel(dir, [() => 'Exactly one delivery.', () => 'Continued after handoff.']);
  async function endpoint() {
    const a = new TransformStream(), b = new TransformStream();
    const server = await startZepiAgent(dir, join(dir,'sessions'), {readable:a.readable,writable:b.writable}, fixture.runtime);
    const output: string[] = [];
    const connection = client({name:'owner-test'}).onNotification(methods.client.session.update, ({params}) => {
      const u=params.update;if(u.sessionUpdate==='agent_message_chunk' && u.content.type==='text')output.push(u.content.text);
    }).connect({readable:b.readable,writable:a.writable});
    await connection.agent.request(methods.agent.initialize,{protocolVersion:1,clientCapabilities:{}});
    return {server, connection, output};
  }
  const a = await endpoint(), b = await endpoint();
  try {
    const task = await a.connection.agent.request(methods.agent.session.new,{cwd:dir,mcpServers:[]});
    const prompt={sessionId:task.sessionId,prompt:[{type:'text' as const,text:'Once'}]};
    await a.connection.agent.request(methods.agent.session.prompt,prompt);
    const load={sessionId:task.sessionId,cwd:dir,mcpServers:[]};
    await assert.rejects(b.connection.agent.request(methods.agent.session.load,load));
    assert.equal(b.output.length,0);
    await assert.rejects(b.connection.agent.request(methods.agent.session.prompt,prompt));
    assert.equal(fixture.requests(),1);
    await a.connection.agent.request(methods.agent.session.close,{sessionId:task.sessionId});
    await b.connection.agent.request(methods.agent.session.load,load);
    assert.match(b.output.join(''),/Exactly one delivery/);
    await assert.rejects(a.connection.agent.request(methods.agent.session.load,load));
    await b.connection.agent.request(methods.agent.session.prompt,prompt);
    assert.equal(fixture.requests(),2);
    await b.connection.agent.request(methods.agent.session.close,{sessionId:task.sessionId});
    // A loader failure after claiming must not permanently strand a task.
    await writeFile(join(dir,'settings.json'),'invalid settings');
    await assert.rejects(a.connection.agent.request(methods.agent.session.load,load));
    await writeFile(join(dir,'settings.json'),JSON.stringify({defaultProvider:'zepi-fixture',defaultModel:'scripted'}));
    await a.connection.agent.request(methods.agent.session.load,load);
    await a.connection.agent.request(methods.agent.session.close,{sessionId:task.sessionId});
    // Fail after creating Pi but before constructing its published wrapper.
    // A failed abort must retain ownership until the hidden cleanup retries.
    const deps=(a.server.agent as any).deps;
    const create=deps.createAgentSession;
    deps.createAgentSession=async (...args:unknown[])=>{
      const result=await create(...args);
      const abort=result.session.abort.bind(result.session);
      let failed=false;
      result.session.abort=async()=>{if(!failed){failed=true;throw new Error('Injected abort failure');}await abort();};
      result.session.subscribe=()=>{throw new Error('Injected wrapper construction failure');};
      return result;
    };
    await assert.rejects(a.connection.agent.request(methods.agent.session.load,load));
    await assert.rejects(b.connection.agent.request(methods.agent.session.load,load));
    deps.createAgentSession=create;
    await a.connection.agent.request(methods.agent.session.close,{sessionId:task.sessionId});
    await b.connection.agent.request(methods.agent.session.load,load);
  } finally {
    for (const e of [a,b]) {await e.server.agent.dispose();e.connection.close();e.server.connection.close();}
    assert.deepEqual(await readdir(join(dir,'session-owners')),[]);
    await rm(dir,{recursive:true,force:true});
  }
});

test('ownership survives contention and recovers only after a crashed process is dead', {timeout:30_000}, async () => {
  const dir=await realpath(await mkdtemp(join(tmpdir(),'zepi-owner-crash-')));
  const module=new URL('../src/session-owner.ts',import.meta.url).href;
  const child=spawn(process.execPath,['--import','tsx','--input-type=module','-e',
    `import {sessionOwners} from ${JSON.stringify(module)}; await sessionOwners(process.argv[1])('task'); process.stdout.write('owned\\n'); setInterval(()=>{},1000);`,dir],
    {stdio:['ignore','pipe','pipe']});
  try {
    await once(child.stdout,'data');
    const first=sessionOwners(dir),second=sessionOwners(dir);
    await assert.rejects(first('task'),/already open/);
    const exited=once(child,'exit');child.kill('SIGKILL');await exited;
    const [a,b]=await Promise.allSettled([first('task'),second('task')]);
    assert.equal([a,b].filter(r=>r.status==='fulfilled').length,1);
    const claim=a.status==='fulfilled'?a:b;
    assert.equal(claim.status,'fulfilled');if(claim.status!=='fulfilled')throw new Error('Missing claim');
    await claim.value.release();await claim.value.release();
    const ownership=await second('task');
    const file=(await readdir(join(dir,'session-owners'))).find(n=>n.endsWith('.json'))!;
    assert.equal(JSON.parse(await readFile(join(dir,'session-owners',file),'utf8')).pid,process.pid);
    await ownership.release();
  } finally {child.kill('SIGKILL');await rm(dir,{recursive:true,force:true});}
});

test('on Windows EPERM only blocks takeover while the owner is still running', {skip:process.platform!=='win32',timeout:10_000}, async t => {
  const dir=await realpath(await mkdtemp(join(tmpdir(),'zepi-owner-windows-')));
  t.after(()=>rm(dir,{recursive:true,force:true}));
  const claim=sessionOwners(dir,{probePid:()=>{throw fsError('EPERM');}});
  const current=await claim('task');
  try { await assert.rejects(claim('task'),/already open/); }
  finally { await current.release(); }

  const child=spawn(process.execPath,['--version'],{stdio:'ignore',windowsHide:true});
  assert.deepEqual(await once(child,'exit'),[0,null]);
  await writeFile(leasePath(dir,'task'), JSON.stringify({pid:child.pid,token:'exited',updatedAt:Date.now()}));
  const recovered=await claim('task');
  await recovered.release();
});

test('a stale ownership record is taken over instead of blocking the task forever', {timeout:10_000}, async () => {
  const dir=await realpath(await mkdtemp(join(tmpdir(),'zepi-owner-stale-')));
  try {
    const sessionId='task';
    const first=await sessionOwners(dir)(sessionId);
    await first.release();
    const file=leasePath(dir,sessionId);
    await writeFile(file, JSON.stringify({pid:process.pid,token:'previous',updatedAt:Date.now()-10*60_000}));
    const ownership=await sessionOwners(dir)(sessionId);
    const record=JSON.parse(await readFile(file,'utf8'));
    assert.notEqual(record.token,'previous');
    await ownership.release();
    assert.deepEqual(await readdir(join(dir,'session-owners')),[]);
  } finally { await rm(dir,{recursive:true,force:true}); }
});

test('damaged ownership records block fresh claims and allow only one stale takeover', async t => {
  const dir=await realpath(await mkdtemp(join(tmpdir(),'zepi-owner-damaged-')));
  t.after(()=>rm(dir,{recursive:true,force:true}));
  const claim=sessionOwners(dir);
  const file=leasePath(dir,'task');
  await (await claim('task')).release();
  for (const raw of ['', '\0'.repeat(98), '{"pid":', '{}', '{"pid":1,"token":"x","updatedAt":"bad"}']) {
    await writeFile(file,raw);
    await assert.rejects(claim('task'),/ownership record is damaged/);
    assert.equal(await readFile(file,'utf8'),raw);
    const expired=new Date(Date.now()-180_000);
    await utimes(file,expired,expired);
    const results=await Promise.allSettled([claim('task'),claim('task')]);
    const winner=results.find(result=>result.status==='fulfilled');
    const loser=results.find(result=>result.status==='rejected');
    assert.ok(winner && loser);
    assert.match(loser.reason.message,/already open/);
    await winner.value.release();
  }
});

test('a live lease from the same Zepi instance cannot be taken over', {timeout:10_000}, async () => {
  const dir=await realpath(await mkdtemp(join(tmpdir(),'zepi-owner-app-')));
  const previous=process.env.ZEPI_APP_PID;
  try {
    process.env.ZEPI_APP_PID='424242';
    const ownership=await sessionOwners(dir)('task');
    const file=leasePath(dir,'task');
    const current=JSON.parse(await readFile(file,'utf8'));
    await writeFile(file, JSON.stringify({...current,app:424242}));
    await assert.rejects(sessionOwners(dir)('task'),/already open/);
    await ownership.release();
    const next=await sessionOwners(dir)('task');
    await next.release();
  } finally {
    if (previous===undefined) delete process.env.ZEPI_APP_PID; else process.env.ZEPI_APP_PID=previous;
    await rm(dir,{recursive:true,force:true});
  }
});

test('heartbeat recovers from a read failure and a failed atomic replacement', {timeout:10_000}, async t => {
  const dir=await realpath(await mkdtemp(join(tmpdir(),'zepi-owner-retry-')));
  let failRead=false, failWrite=false, readsFailed=0, writesFailed=0, writes=0;
  const claim=sessionOwners(dir,{heartbeatMs:30, staleMs:2000,
    read:async path=>{
      if (failRead) {failRead=false; readsFailed++; throw fsError('EIO');}
      return readFile(path,'utf8');
    },
    replace:async (from,to)=>{
      if (failWrite) {failWrite=false; writesFailed++; throw fsError('EPERM');}
      await rename(from,to); writes++;
    },
  });
  t.after(async ()=>{await rm(dir,{recursive:true,force:true});});
  const ownership=await claim('task');
  try {
    failRead=failWrite=true;
    await waitFor(()=>readsFailed===1 && writesFailed===1 && writes>=2);
    ownership.check();
    await assert.rejects(sessionOwners(dir)('task'),/already open/);
  } finally {await ownership.release();}
});

test('release waits for an in-flight heartbeat and a lost owner cannot remove a successor', {timeout:10_000}, async () => {
  const dir=await realpath(await mkdtemp(join(tmpdir(),'zepi-owner-in-flight-')));
  const finish=latch();
  let writes=0;
  const claim=sessionOwners(dir,{heartbeatMs:30, staleMs:2000, replace:async (from,to)=>{
    if (++writes===2) await finish.promise;
    await rename(from,to);
  }});
  const owner=await claim('task');
  try {
    await waitFor(()=>writes===2);
    const release=owner.release();
    finish.resolve();
    await release;
    await assert.rejects(readFile(leasePath(dir,'task')), {code:'ENOENT'});
    const next=await claim('task');
    const file=leasePath(dir,'task');
    try {
      await writeFile(file, JSON.stringify({pid:process.pid,token:'successor',updatedAt:Date.now()}));
      await waitFor(()=>next.signal.aborted);
      assert.throws(next.check,/Lost ownership/);
    } finally {await next.release();}
    assert.equal(JSON.parse(await readFile(file,'utf8')).token,'successor');
  } finally {
    finish.resolve();
    await owner.release();
    await rm(dir,{recursive:true,force:true});
  }
});

test('a stalled lease refresh stops the active turn before allowing another owner', {timeout:15_000}, async () => {
  const dir=await realpath(await mkdtemp(join(tmpdir(),'zepi-owner-timeout-')));
  await writeFile(join(dir,'settings.json'), JSON.stringify({defaultProvider:'zepi-fixture',defaultModel:'scripted',compaction:{enabled:false}}));
  const modelStarted=latch(), modelAborted=latch();
  const fixture=await fixtureModel(dir,[(_context,signal)=>new Promise<never>((_,reject)=>{
    modelStarted.resolve();
    signal!.addEventListener('abort',()=>{modelAborted.resolve();reject(signal!.reason);},{once:true});
  })]);
  const a=new TransformStream(), b=new TransformStream();
  const server=await startZepiAgent(dir,join(dir,'sessions'),{readable:a.readable,writable:b.writable},fixture.runtime);
  const connection=client({name:'owner-timeout-test'}).onNotification(methods.client.session.update,()=>{}).connect({readable:b.readable,writable:a.writable});
  const resumeRead=latch();
  let stall=false, blocked=false, ownerId='';
  (server.agent as any).deps.zepiClaimSession=sessionOwners(dir,{heartbeatMs:50, staleMs:1000, read:async path=>{
    if (stall) {blocked=true; await resumeRead.promise; throw fsError('EIO');}
    return readFile(path,'utf8');
  }});
  try {
    await connection.agent.request(methods.agent.initialize,{protocolVersion:1,clientCapabilities:{}});
    const task=await connection.agent.request(methods.agent.session.new,{cwd:dir,mcpServers:[]});
    ownerId=task.sessionId;
    const prompt={sessionId:ownerId,prompt:[{type:'text' as const,text:'Stop me'}]};
    const turn=assert.rejects(connection.agent.request(methods.agent.session.prompt,prompt),/Lost ownership/);
    await modelStarted.promise;
    stall=true;
    await waitFor(()=>blocked);
    await turn;
    await modelAborted.promise;
    await assert.rejects(connection.agent.request(methods.agent.session.prompt,prompt));
    assert.equal(fixture.requests(),1);
    stall=false;
    resumeRead.resolve();
    await waitFor(()=>!existsSync(leasePath(dir,ownerId)));
    const next=await sessionOwners(dir)(ownerId);
    await next.release();
    await connection.agent.request(methods.agent.session.load,{sessionId:ownerId,cwd:dir,mcpServers:[]});
    await connection.agent.request(methods.agent.session.close,{sessionId:ownerId});
  } finally {
    stall=false;
    resumeRead.resolve();
    await server.agent.dispose();
    connection.close();
    server.connection.close();
    await rm(dir,{recursive:true,force:true});
  }
});
