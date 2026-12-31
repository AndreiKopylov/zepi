// Reproduces the compiled-agent codemode sandbox failure: the QuickJS worker must be
// resolvable inside the bun binary ("Cannot find module './src/.../worker.ts'").
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { installedExe } from './installed-exe.mjs';

const built = fileURLToPath(new URL('../../../../zepi-build/release-fast/agent.exe', import.meta.url));
const exe = process.env.ZEPI_AGENT_EXE || (existsSync(built) ? built : installedExe('agent.exe'));
const required = process.env.npm_lifecycle_event === 'test:codemode' || !!process.env.ZEPI_AGENT_EXE;

test('compiled agent codemode sandbox loads its worker and runs a script', { timeout: 60_000, skip: !required && !existsSync(exe) }, () => {
  assert.ok(existsSync(exe), 'Compiled agent not found. Set ZEPI_AGENT_EXE to the executable.');
  const r = spawnSync(exe, ['codemode-selftest'], { encoding: 'utf8', timeout: 45_000 });
  const line = (r.stdout || '').trim().split('\n').filter(Boolean).pop();
  assert.ok(line, `no selftest output (stderr: ${(r.stderr || '').slice(0, 300)})`);
  const out = JSON.parse(line);
  assert.equal(out.ok, true, `codemode sandbox failed: ${out.error}`);
});