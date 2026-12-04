import {join} from 'node:path';
import {connectManagedMcpClient, pruneMcpCache} from '../adapter/src/mcp-bridge.js';
import {realSleep, type PiAcpDeps} from '../adapter/src/deps.js';
import {authenticatedMcpFetch, MCP_FETCH, MCP_OPTIONS, registeredMcp} from '../../runtime/src/mcp/config.mjs';
import {createMcpStatus, MCP_STATUS} from '../../runtime/src/mcp/status.mjs';

export function createMcpConnector(directory:string) {
  const cacheDirectory = join(directory, 'mcp-cache');
  void pruneMcpCache(cacheDirectory);
  const connectMcp: PiAcpDeps['connectMcpClient'] = async (server, signal, binding) => {
    const options = (server as unknown as {[MCP_OPTIONS]?: {timeoutMs:number; unresolved?:boolean}})[MCP_OPTIONS];
    if (options?.unresolved) throw new Error('MCP configuration could not be resolved.');
    const auth = authenticatedMcpFetch(server, async provider => (await binding?.modelRuntime?.getAuth(provider))?.auth.apiKey);
    Object.defineProperty(server, MCP_FETCH, {value:auth.fetch, configurable:true});
    try {
      const timeoutMs = options?.timeoutMs ?? 60_000;
      const handle = await connectManagedMcpClient(cacheDirectory, server, signal, timeoutMs, realSleep, binding);
      const close = handle.close.bind(handle);
      handle.close = async()=>{try {await close();}finally {await auth.settled();}};
      return handle;
    } catch(error) {await auth.settled(); throw error;}
  };
  return Object.assign(connectMcp, {
    [MCP_STATUS]: createMcpStatus(directory),
    [Symbol.for('zepi.pi.mcp.registered')]: (cwd:string, registrations:Parameters<typeof registeredMcp>[2]) => registeredMcp(directory, cwd, registrations),
  });
}
