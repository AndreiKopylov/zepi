import assert from 'node:assert/strict';
import {test} from 'node:test';
import {lastCompletedRate, savedTurnState, settledTurnState, terminalTurnStatus, TURN_RECORD} from '../adapter/src/turn-state.js';

test('recovery requires settlement evidence and ignores sidecars, never inferring success from assistant prose', () => {
  const entry = (status:string) => ({type:'custom',customType:TURN_RECORD,data:{version:1,id:'turn',status}});
  const sidecars = ['zepi.prompt.v1','zepi.delivery.v1','zepi.notice.v1'].map(customType=>({type:'custom',customType,data:{status:'completed'}}));
  for (const status of ['completed','failed','cancelled']) {
    assert.equal(savedTurnState([entry('running'),entry(status),...sidecars]).status,status);
  }
  assert.equal(savedTurnState([entry('running'),...sidecars]).status,'interrupted');
  assert.equal(savedTurnState([entry('running'),{type:'custom',customType:'zepi.command.result.v1',data:{status:'completed'}}]).status,'interrupted');
  assert.equal(savedTurnState([entry('running'),{type:'message',message:{role:'assistant',stopReason:'stop'}}]).status,'interrupted');
  for (const stopReason of ['stop','toolUse','length','pending']) {
    assert.equal(savedTurnState([{type:'message',message:{role:'assistant',stopReason}},...sidecars]).status,'interrupted');
  }
  assert.equal(savedTurnState([{type:'message',message:{role:'assistant',stopReason:'error'}}]).status,'failed');
  assert.equal(savedTurnState([{type:'message',message:{role:'assistant',stopReason:'aborted'}}]).status,'cancelled');
  assert.equal(savedTurnState([entry('completed'),{type:'message',message:{role:'user'}}]).status,'interrupted');
  assert.equal(savedTurnState([entry('invented')]).status,'interrupted');
  assert.equal(savedTurnState([]).status,'idle');
  assert.equal(terminalTurnStatus({response:{stopReason:'end_turn'}}),'completed');
  assert.equal(terminalTurnStatus({response:{stopReason:'cancelled'}}),'cancelled');
  for (const stopReason of ['refusal','max_tokens','max_turn_requests']) {
    assert.equal(terminalTurnStatus({response:{stopReason}}),'failed');
  }
  assert.equal(terminalTurnStatus({error:new Error('cleanup failed')}),'failed');
});


test('settled turns retain model output rate without counting tools or untimed responses', () => {
  const completed = {response: {stopReason: 'end_turn'}};
  const messages = [
    {role: 'assistant', usage: {output: 20}, durationMs: 1000},
    {role: 'toolResult', usage: {output: 100}, durationMs: 15000},
    {role: 'assistant', usage: {output: 140}, durationMs: 3000},
    {role: 'assistant', usage: {output: 50}},
    {role: 'assistant', usage: {output: 50}, durationMs: 0},
  ];
  const state = settledTurnState('turn', completed, messages);
  assert.equal(state.modelTokensPerSecond, 40);
  const entry = {type: 'custom', customType: TURN_RECORD, data: state};
  assert.deepEqual(savedTurnState([entry]), state);
  assert.equal(settledTurnState('turn', completed, messages.slice(3)).modelTokensPerSecond, undefined);
  assert.equal(settledTurnState('turn', {response: {stopReason: 'cancelled'}}, messages).modelTokensPerSecond, undefined);
});

test('lastCompletedRate skips unmeasured and non-completed turn records', () => {
  const entry = (status:string, rate?:number) => ({type:'custom',customType:TURN_RECORD,data:{version:1,id:status,status,...(rate==null?{}:{modelTokensPerSecond:rate})}});
  const entries = [entry('completed',40), entry('running'), entry('completed'), entry('cancelled',40)];
  assert.equal(lastCompletedRate(entries), 40);
  assert.equal(lastCompletedRate(entries.slice(1)), undefined);
  assert.equal(lastCompletedRate([]), undefined);
});

test('official tool duration survives live/replay with arbitrary plugin details and missing legacy timing', async()=> {
  const {translateEvent}=await import('../adapter/src/translate.js');
  const {replayEntry}=await import('../adapter/src/replay.js');
  for(const details of [{durationMs:'plugin-owned',nested:{retained:true}},['array',42],17,null]) {
    const result={content:[{type:'text' as const,text:'Tool result'}],details};
    const live=translateEvent({type:'tool_execution_end',toolCallId:'timed',toolName:'plugin-tool',isError:false,result,durationMs:1250.25})[0] as any;
    const replay=replayEntry({type:'message',message:{role:'toolResult',toolCallId:'timed',toolName:'plugin-tool',isError:false,...result,durationMs:1250.25}} as any)[0] as any;
    assert.deepEqual(live.rawOutput,details);assert.deepEqual(replay.rawOutput,details);
    assert.deepEqual(live._meta,{zepiToolDurationMs:1250.25});assert.deepEqual(replay._meta,live._meta);
  }
  for(const durationMs of [undefined,-1,NaN,Infinity]) {
    const replay=replayEntry({type:'message',message:{role:'toolResult',toolCallId:'legacy',content:[],durationMs}} as any)[0] as any;
    assert.equal(replay._meta,undefined);
  }
});


test('a live assistant message receives its own journal ID only after persistence', async () => {
  const {PiSession} = await import('../adapter/src/session.js');
  const {replayEntry} = await import('../adapter/src/replay.js');
  type Entry = {type: 'message'; id: string; message: {role: 'assistant'; content: {type: 'text'; text: string}[]}};
  type Update = {sessionUpdate: string; messageId?: string; _meta?: {zepiMessageSaved?: {liveId: string; messageId: string}}};
  let emit!: (event: unknown) => void;
  const journal: Entry[] = [];
  const updates: Update[] = [];
  const session = new PiSession({
    cwd: process.cwd(),
    session: {agent: {}, subscribe(listener: typeof emit) { emit = listener; return () => {}; }},
    manager: {getSessionFile: () => 'session.jsonl', getLeafEntry: () => journal.at(-1), getBranch: () => journal},
    client: {notify: async (_method: string, params: {update: Update}) => { updates.push(params.update); }},
  } as unknown as ConstructorParameters<typeof PiSession>[0]);
  session.publishUsage = () => {};
  const message: Entry['message'] = {role: 'assistant', content: [{type: 'text', text: 'Same text'}]};
  const other = structuredClone(message);
  emit({type: 'message_update', assistantMessageEvent: {type: 'text_delta', delta: 'Same text'}});
  emit({type: 'message_end', message});
  assert.equal(updates.some(update => update._meta?.zepiMessageSaved), false);
  const persisted: Entry = {type: 'message', id: 'my-record', message};
  journal.push(persisted, {type: 'message', id: 'not-my-record', message: other});
  await new Promise<void>(resolve => setImmediate(resolve));
  await session.drain();
  const liveId = updates[0]?.messageId;
  assert.match(liveId ?? '', /^zepi-live:/);
  assert.deepEqual(updates[1]?._meta?.zepiMessageSaved, {liveId, messageId: 'my-record'}, JSON.stringify(updates));
  const replay = replayEntry(persisted as any)[0] as Update;
  assert.equal(replay.messageId, updates[1]?._meta?.zepiMessageSaved?.messageId);

  emit({type: 'message_update', assistantMessageEvent: {type: 'text_delta', delta: 'Same text'}});
  emit({type: 'message_end', message: structuredClone(message)});
  await new Promise<void>(resolve => setImmediate(resolve));
  await session.drain();
  assert.notEqual(updates[2]?.messageId, liveId);
  assert.equal(updates.length, 3);
});

test('history restores file navigation without replaying a tool', async () => {
  const {replayEntry} = await import('../adapter/src/replay.js');
  for (const name of ['read', 'edit', 'write']) {
    const updates = replayEntry({type:'message', id:'history', message:{role:'assistant', content:[
      {type:'toolCall', id:name, name, arguments:{path:'src/fixture.ts'}}
    ]}} as any);
    assert.equal(updates.length, 1);
    assert.deepEqual((updates[0] as any).locations, [{path:'src/fixture.ts'}]);
    assert.equal(updates[0]?.sessionUpdate, 'tool_call');
  }
});
