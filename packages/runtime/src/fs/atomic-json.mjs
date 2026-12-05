import {mkdir, rm, writeFile} from 'node:fs/promises';
import {randomUUID} from 'node:crypto';
import {dirname} from 'node:path';
import {renameWithRetry} from './rename.mjs';

export async function writeJsonAtomically(path, data) {
  await mkdir(dirname(path), {recursive: true, mode: 0o700});
  const temp = `${path}.${process.pid}.${randomUUID()}.tmp`;
  await writeFile(temp, JSON.stringify(data, null, 2) + '\n', {mode: 0o600, flag: 'wx'}).catch(async error => {
    if (error.code !== 'EEXIST') await rm(temp, {force: true});
    throw error;
  });
  try { await renameWithRetry(temp, path); }
  finally { await rm(temp, {force: true}); }
}
