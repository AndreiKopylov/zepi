import { execFile } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { mkdir, readFile, rename, rm, stat, writeFile } from 'node:fs/promises';
import { isAbsolute, join } from 'node:path';
import { promisify } from 'node:util';
import {RequestError} from '@agentclientprotocol/sdk';
import type {SessionOwnership} from '../adapter/src/deps.js';
// @ts-ignore CJS package without bundled types
import lockfileModule from 'proper-lockfile';

const exec = promisify(execFile);
const lockfile = lockfileModule as {
  lock(path: string, options: object): Promise<() => Promise<void>>;
};

const OWNERSHIP_ERROR = 'This task is already open in another Zepi window or process. Continue there, or close the task there before reopening it here.';
const HEARTBEAT_MS = 20_000;
const STALE_MS = 120_000;

type OwnershipRecord = { pid: number; token: string; updatedAt: number };

async function windowsProcessExists(pid: number) {
  const root = process.env.SystemRoot;
  if (!root || !isAbsolute(root)) return true;
  try {
    const { stdout } = await exec(join(root, 'System32', 'tasklist.exe'), ['/FO', 'CSV', '/NH'],
      { timeout: 2000, windowsHide: true });
    const pids = new Set(Array.from(stdout.matchAll(/^"[^"]*","(\d+)"/gm), match => Number(match[1])));
    // If the snapshot is unusable, keep the lease rather than risk a second writer.
    return !pids.has(process.pid) || pids.has(pid);
  } catch { return true; }
}

async function writeOwnershipRecord(path: string, token: string, check: () => void, replace: typeof rename) {
  const temp = `${path}.${token}.tmp`;
  const updatedAt = Date.now();
  try {
    await writeFile(temp, JSON.stringify({ pid: process.pid, token, updatedAt }), { mode: 0o600, flush: true });
    check();
    await replace(temp, path);
    return updatedAt;
  } finally {
    await rm(temp, { force: true });
  }
}

export function sessionOwners(directory: string, {
  heartbeatMs = HEARTBEAT_MS, staleMs = STALE_MS, read = (path: string) => readFile(path, 'utf8'), replace = rename,
  probePid = (pid: number) => process.kill(pid, 0),
} = {}) {
  const root = join(directory, 'session-owners');
  return async (sessionId: string): Promise<SessionOwnership> => {
    await mkdir(root, { recursive: true, mode: 0o700 });
    const path = join(root, `${createHash('sha256').update(sessionId).digest('hex')}.json`);
    const token = randomUUID();
    async function locked<T>(fn: (check: () => void) => Promise<T>) {
      let compromised: Error | undefined;
      const release = await lockfile.lock(path, { realpath: false, stale: 10_000,
        retries: { retries: 20, minTimeout: 25, maxTimeout: 100, factor: 1.5 },
        onCompromised: (error: Error) => { compromised = error; },
      });
      const checkLock = () => { if (compromised) throw compromised; };
      try {
        const result = await fn(checkLock);
        checkLock();
        return result;
      } finally {
        if (!compromised) await release();
      }
    }
    async function owner(): Promise<OwnershipRecord | null | undefined> {
      let raw: string;
      try { raw = await read(path); }
      catch (error) { if ((error as NodeJS.ErrnoException).code === 'ENOENT') return; throw error; }
      let current: OwnershipRecord;
      try { current = JSON.parse(raw); }
      catch (error) { if (error instanceof SyntaxError) return null; throw error; }
      if (!current || !Number.isSafeInteger(current.pid) || current.pid <= 0 || !current.token || typeof current.token !== 'string'
        || !Number.isSafeInteger(current.updatedAt) || current.updatedAt <= 0) return null;
      return current;
    }
    const claimedAt = await locked(async checkLock => {
      const previous = await owner();
      // A damaged record may still belong to a live writer until its last heartbeat expires.
      if (previous === null && Date.now() - (await stat(path)).mtimeMs < staleMs) {
        throw new RequestError(-32602, 'The task ownership record is damaged. Wait two minutes and reopen the task.');
      }
      if (previous && Date.now() - previous.updatedAt < staleMs) {
        let alive = true;
        try { probePid(previous.pid); }
        catch (error) {
          const { code } = error as NodeJS.ErrnoException;
          if (code === 'ESRCH') alive = false;
          // Windows can return EPERM until all handles to an exited process are closed.
          else if (code === 'EPERM' && process.platform === 'win32') alive = await windowsProcessExists(previous.pid);
        }
        if (alive) throw new RequestError(-32602, OWNERSHIP_ERROR);
      }
      checkLock();
      return writeOwnershipRecord(path, token, checkLock, replace);
    });

    const controller = new AbortController();
    let beat: ReturnType<typeof setTimeout>;
    let watchdog: ReturnType<typeof setTimeout>;
    let deadline: number;
    let released = false;
    let releasing: Promise<void> | undefined;
    const stop = () => { clearTimeout(beat); clearTimeout(watchdog); };
    const lose = () => {
      stop();
      controller.abort(new RequestError(-32602, 'Lost ownership of this task. Reopen it before sending again.', {errorKind: 'session_terminated'}));
    };
    const check = () => {
      if (!released && !controller.signal.aborted && Date.now() >= deadline) lose();
      controller.signal.throwIfAborted();
    };
    const setDeadline = (updatedAt: number) => {
      clearTimeout(watchdog);
      // Leave one heartbeat interval for cancel and cleanup before stale takeover.
      deadline = updatedAt + staleMs - heartbeatMs;
      watchdog = setTimeout(lose, Math.max(0, deadline - Date.now()));
      watchdog.unref();
    };
    const schedule = () => {
      beat = setTimeout(() => { void refresh(); }, heartbeatMs);
      beat.unref();
    };
    async function refresh() {
      try {
        const updatedAt = await locked(async checkLock => {
          if (released) return;
          check();
          const current = await owner();
          check();
          checkLock();
          if (!current || current.token !== token || current.pid !== process.pid) return null;
          return writeOwnershipRecord(path, token, () => { check(); checkLock(); }, replace);
        });
        if (released) return;
        check();
        if (updatedAt === null) lose();
        else if (updatedAt !== undefined) setDeadline(updatedAt);
      } catch {
        // Retry on the next beat without moving the last confirmed deadline.
      }
      if (!released && !controller.signal.aborted) schedule();
    }
    setDeadline(claimedAt);
    schedule();
    return {signal: controller.signal, check, release: () => {
      if (released) return Promise.resolve();
      return releasing ??= locked(async checkLock => {
        const current = await owner();
        checkLock();
        if (current?.token === token && current.pid === process.pid) await rm(path, { force: true });
        released = true;
        stop();
      }).finally(() => { releasing = undefined; });
    }};
  };
}
