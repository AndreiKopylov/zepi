// Reproduces the "Zepi does not reopen / leaks processes on close" regression:
// launch -> window appears -> graceful close -> process+children gone -> relaunch opens.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import { installedExe } from './installed-exe.mjs';
import { setTimeout as delay } from 'node:timers/promises';

const exe = process.env.ZEPI_TEST_EXE || installedExe('zepi.exe');
const required = process.env.npm_lifecycle_event === 'test:lifecycle' || !!process.env.ZEPI_TEST_EXE;
const win = process.platform === 'win32';

function ps(cmd) {
  const r = spawnSync('powershell', ['-NoProfile', '-Command', cmd], { encoding: 'utf8' });
  return (r.stdout || '').trim();
}
const procCount = (pid) => Number(ps(`@(Get-Process -Id ${pid} -ErrorAction SilentlyContinue).Count`));
const windowTitle = (pid) => ps(`(Get-Process -Id ${pid} -ErrorAction SilentlyContinue).MainWindowTitle`);
const zepiCount = () => Number(ps(`@(Get-Process zepi -ErrorAction SilentlyContinue).Count`));
async function closeWindow(pid) {
  ps("(Get-Process -Id " + pid + ").CloseMainWindow()");
  assert.ok(await waitFor(() => procCount(pid) === 0, 15_000), 'zepi must exit on close (no zombie holding the mutex)');
}

async function waitFor(fn, timeoutMs, step = 500) {
  const end = Date.now() + timeoutMs;
  while (Date.now() < end) {
    if (fn()) return true;
    await delay(step);
  }
  return false;
}

test('zepi opens, closes without leaking, and reopens', { timeout: 90_000, skip: !required && (!win || !existsSync(exe)) }, async () => {
  assert.ok(win && existsSync(exe), 'Zepi not found. Set ZEPI_TEST_EXE to the Windows executable.');
  assert.equal(zepiCount(), 0, 'a running Zepi holds the single-instance mutex; close it before the test');

  const first = spawn(exe, [], { detached: true, stdio: 'ignore' });
  first.unref();
  const opened = await waitFor(() => windowTitle(first.pid) !== '', 25_000);
  assert.ok(opened, 'first launch must create a window');

  await closeWindow(first.pid);
  const childrenGone = await waitFor(() => Number(ps(`@(Get-CimInstance Win32_Process -Filter "Name='agent.exe' AND ParentProcessId=${first.pid}").Count`)) === 0, 10_000);
  assert.ok(childrenGone, 'agent children must be reaped on close');

  const second = spawn(exe, [], { detached: true, stdio: 'ignore' });
  second.unref();
  const reopened = await waitFor(() => windowTitle(second.pid) !== '', 25_000);
  assert.ok(reopened, 'second launch must open (mutex released)');
  await closeWindow(second.pid);
});