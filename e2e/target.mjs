// The run manifest written by scripts/e2e.sh, and the guard that the target
// really is that run's throwaway container. Every HTTP request the suite makes
// (seed.mjs, playwright.config.js) is preceded by verifyTarget(), so neither
// the seed nor the specs can be pointed at an arbitrary URL.
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { execFileSync } from 'node:child_process';

export const CREDS = { username: 'admin', password: 'e2e-password-123' };

export function runDir() {
  const dir = process.env.SCRYBOX_E2E_RUN_DIR;
  if (!dir) throw new Error('SCRYBOX_E2E_RUN_DIR is unset: run scripts/e2e.sh (see docs/E2E.md)');
  return dir;
}

export function loadRun() {
  return JSON.parse(readFileSync(join(runDir(), 'run.json'), 'utf8'));
}

export const sessionFile = () => join(runDir(), 'session.json');
export const loadSession = () => JSON.parse(readFileSync(sessionFile(), 'utf8'));

/** Throws unless run.base is the internal-network IP of this run's labelled container. */
export function verifyTarget(run = loadRun()) {
  const fail = (why) => { throw new Error(`refusing E2E target ${run.base}: ${why}`); };
  if (/bindarr/i.test(`${run.container} ${run.network} ${run.volume}`)) fail('production-like resource name');
  let info;
  try {
    info = JSON.parse(execFileSync('docker', ['inspect', run.container], { encoding: 'utf8' }))[0];
  } catch (e) {
    fail(`container ${run.container} not inspectable (${e.message.split('\n')[0]})`);
  }
  if (info.Config?.Labels?.['scrybox.e2e.run'] !== run.runId) fail('container lacks this run\'s scrybox.e2e.run label');
  const nets = info.NetworkSettings?.Networks ?? {};
  if (Object.keys(nets).join() !== run.network) fail(`container is attached to ${Object.keys(nets).join() || 'nothing'}`);
  const net = JSON.parse(execFileSync('docker', ['network', 'inspect', run.network], { encoding: 'utf8' }))[0];
  if (!net.Internal) fail('network is not --internal');
  if (Object.values(info.NetworkSettings?.Ports ?? {}).some((b) => b && b.length)) fail('container publishes host ports');
  const url = new URL(run.base);
  if (url.hostname !== nets[run.network].IPAddress || url.port !== '3001') fail('base URL is not the container\'s internal IP:3001');
  return run;
}
