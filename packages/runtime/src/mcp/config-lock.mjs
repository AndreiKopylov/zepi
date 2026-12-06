import {mkdir} from 'node:fs/promises';
import {dirname} from 'node:path';
import lockfile from 'proper-lockfile';

export async function withMcpConfigLock(path, mutate) {
  await mkdir(dirname(path), {recursive: true, mode: 0o700});
  const release = await lockfile.lock(path, {realpath: false, stale: 10_000,
    retries: {retries: 20, minTimeout: 100, maxTimeout: 100, factor: 1}});
  try { return await mutate(); }
  finally { await release(); }
}
