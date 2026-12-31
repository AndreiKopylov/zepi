import { spawnSync } from 'node:child_process';
import { join } from 'node:path';

export function installedExe(name) {
  const key = 'HKLM:/SOFTWARE/Microsoft/Windows/CurrentVersion/Uninstall/{6F1D6E5A-8F14-4E2C-9B7A-2E4C9F0B31D7}_is1';
  const location = process.platform === 'win32' && spawnSync('powershell', [
    '-NoProfile', '-NonInteractive', '-Command',
    "[Console]::OutputEncoding = [Text.Encoding]::UTF8; Get-ItemPropertyValue -LiteralPath '" + key + "' -Name InstallLocation -ErrorAction SilentlyContinue",
  ], { encoding: 'utf8', timeout: 10000 }).stdout?.trim();
  return join(location || join(process.env.ProgramFiles || 'C:/Program Files', 'Zepi'), name);
}
