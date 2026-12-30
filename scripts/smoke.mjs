// Check the dev bundle seeds, ACP and browse integration.
// Usage: node scripts/smoke.mjs [--root <zepi root>] [--skip-browser] [--full]
// Default root is the repository; pass the bundle dir with --root to check a deploy.
// --full adds model settings, extensions, session ownership, tools and MCP.
import {spawnSync} from 'node:child_process';
import {readdir, stat} from 'node:fs/promises';
import {dirname, join} from 'node:path';
import {fileURLToPath, pathToFileURL} from 'node:url';

const args = process.argv.slice(2);
const repoRoot = dirname(fileURLToPath(import.meta.url));
const rootIdx = args.indexOf('--root');
const root = rootIdx === -1 ? join(repoRoot, '..') : args[rootIdx + 1];
const skipBrowser = args.includes('--skip-browser');
const full = args.includes('--full');
const isRepo = (await stat(join(root, 'scripts/smoke.mjs')).catch(() => null)) !== null;
let failed = 0;
// Never leak credentials into logs: mask token-shaped values in everything we print.
const mask = (text) => String(text)
  .replace(/(Bearer\s+)[A-Za-z0-9\-._~+/=]{10,}/gi, '$1***')
  .replace(/\bsk-[A-Za-z0-9\-_]{16,}\b/g, 'sk-***')
  .replace(/\boc_sk_[A-Za-z0-9\-_.]+/g, 'oc_sk-***')
  .replace(/\bgh[op]_[A-Za-z0-9_]+|\bgithub_pat_[A-Za-z0-9_]+|\bglpat-[A-Za-z0-9\-_]+|\bxox[bpars]-[A-Za-z0-9\-]+/g, '***');
if ((await stat(join(root, 'auth.json')).catch(() => null))) {
  console.error('smoke refuses a live profile dir (auth.json next to the root): point --root at the repo or a deploy bundle.');
  process.exit(2);
}
// Suites import pi from packages node_modules: only a dev deploy (deploy-bundle.ps1 +
// sync-acp-modules.ps1) carries them; installer staging cuts them on purpose.
if (!isRepo && !(await stat(join(root, 'packages/acp/node_modules/@earendil-works/pi-coding-agent/package.json')).catch(() => null))) {
  console.error('smoke needs a dev bundle: run scripts/deploy-bundle.ps1 (it mirrors packages/{acp,runtime}/node_modules).');
  console.error('the installer staging cuts node_modules and the test tree; the product runs settings/extensions as agent.exe subcommands.');
  process.exit(2);
}
const step = (name) => console.log(`\n### smoke: ${name}`);
const ok = (name) => console.log(mask(`ok - ${name}`));
const fail = (name, why) => { failed++; console.log(mask(`FAIL - ${name}: ${why}`)); };
// Seeding inputs: pi defaults ship neutral examples and validate against the bundled pi.
step('seeding check');
try {
  for (const f of ['settings.json', 'models.json']) await stat(join(root, 'native/pi-defaults', f));
  const skills = await readdir(join(root, 'native/pi-defaults/skills'));
  if (!skills.length) throw new Error('native/pi-defaults/skills is empty');
  const modelConfig = await import(pathToFileURL(join(root, 'packages/acp/node_modules/@earendil-works/pi-coding-agent/dist/core/model-config.js')).href);
  const config = await modelConfig.ModelConfig.load(join(root, 'native/pi-defaults/models.json'));
  const error = config.getError();
  if (error) throw new Error(`seed models.json rejected by pi: ${error}`);
  ok(`seeds validate (${skills.length} skills)`);
} catch (error) { fail('seeding check', String(error?.message ?? error)); }

// Compiled ACP entry must match sources: the runtime prefers cli.js over tsx.
step('cli.js freshness');
try {
  if (isRepo) {
    const build = spawnSync('npm', ['run', 'build:acp'], {cwd: root, shell: true, stdio: 'pipe', encoding: 'utf8'});
    if (build.status !== 0) throw new Error(`build:acp failed: ${(build.stdout + build.stderr).slice(-500)}`);
  }
  const sources = await readdir(join(root, 'packages/acp/src'));
  let newest = 0;
  for (const f of sources) {
    if (!f.endsWith('.ts')) continue;
    const {mtimeMs} = await stat(join(root, 'packages/acp/src', f));
    newest = Math.max(newest, mtimeMs);
  }
  const {mtimeMs} = await stat(join(root, 'packages/acp/src/cli.js'));
  if (mtimeMs < newest) throw new Error(isRepo ? 'cli.js is stale after build' : 'bundle cli.js is older than repo sources: redeploy');
  ok('cli.js is fresh');
} catch (error) { fail('cli.js freshness', String(error?.message ?? error)); }

step(full ? 'extended suites' : 'core suites');
const suites = [
  'packages/acp/test/acp-startup.test.ts',
  'packages/acp/test/editor-query.test.ts',
  'packages/acp/test/pi-commands.test.ts',
  'packages/acp/test/subagents.test.ts',
  ...(skipBrowser ? [] : ['packages/runtime/test/browse-mcp.test.mjs', 'packages/runtime/test/browse-verify.test.mjs']),
  ...(full ? [
    'packages/runtime/test/pi/settings.test.mjs',
    'packages/runtime/test/pi/extensions.test.mjs',
    'packages/acp/test/session-owner.test.ts',
    'packages/acp/test/codemode.test.ts',
    'packages/acp/test/errors.test.ts',
    'packages/acp/test/mcp.test.ts',
    'packages/acp/test/mcp-structured-result.test.ts',
    'packages/acp/test/editor-files.test.ts',
  ] : []),
];
try {
  // Suites must not see machine credentials: drop every key-like variable, not a hardcoded list.
  const env = {...process.env};
  for (const key of Object.keys(env)) if (/api[_-]?key|auth[_-]?token|secret|private[_-]?key/i.test(key)) delete env[key];
  // Run with bun like test:acp: node/tsx trips on one fixture subtest, bun does not.
  for (const suite of suites) await stat(join(root, suite));
  const run = spawnSync('bun', ['test', ...suites], {cwd: root, env, stdio: 'pipe', encoding: 'utf8', timeout: 600_000});
  if (run.error) throw run.error;
  const out = run.stdout + run.stderr;
  const pass = out.match(/(\d+) pass/)?.[1] ?? '?';
  const failedNames = out.split('\n').filter((l) => l.startsWith('(fail)')).map((l) => l.replace(/^\(fail\)\s*/, '').replace(/\s*\[\d+.*\]$/, '').trim());
  if (run.status !== 0 && !failedNames.length) throw new Error(mask(out.slice(-500)));
  if (failedNames.length) throw new Error(mask(`failures (${failedNames.length}):\n` + failedNames.map((n) => `  - ${n}`).join('\n')));
  if (!(Number(pass) > 0)) throw new Error("No passing tests reported by Bun");
  ok(`${pass} tests pass`);
} catch (error) { fail('suites', String(error?.message ?? error)); }

console.log(failed ? `\nSMOKE FAILED (${failed} steps)` : '\nSMOKE OK');
process.exit(failed ? 1 : 0);
