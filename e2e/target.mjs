// The run manifest written by scripts/e2e.sh, and the guard that the target
// really is that run's throwaway container. Every HTTP request the suite makes
// (seed.mjs, playwright.config.js) is preceded by verifyTarget(), so neither
// the seed nor the specs can be pointed at an arbitrary URL or instance.
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { execFileSync } from 'node:child_process';

export const CREDS = { username: 'admin', password: 'e2e-password-123' };
export const LABEL = 'scrybox.e2e.run';
// Shape scripts/e2e.sh generates: e2e-<epoch>-<8 hex>.
const RUN_ID = /^e2e-\d{9,}-[0-9a-f]{8}$/;

export function runDir() {
  const dir = process.env.SCRYBOX_E2E_RUN_DIR;
  if (!dir) throw new Error('SCRYBOX_E2E_RUN_DIR is unset: run scripts/e2e.sh (see docs/E2E.md)');
  return dir;
}

export const loadRun = () => JSON.parse(readFileSync(join(runDir(), 'run.json'), 'utf8'));
export const sessionFile = () => join(runDir(), 'session.json');
export const loadSession = () => JSON.parse(readFileSync(sessionFile(), 'utf8'));

const dockerInspect = (kind, name) => JSON.parse(execFileSync('docker', [kind, 'inspect', name], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }))[0];

/**
 * Throws unless `run` describes this run's own labelled container: a
 * well-formed run id, container/network/volume names derived from it, all
 * three labelled with it, the database mount being that volume, the network
 * `--internal`, no published host ports, and run.base being the container's
 * IP on that network, port 3001. `inspect(kind, name)` is injectable for the
 * offline tests (target.test.mjs).
 */
export function verifyTarget(run = loadRun(), inspect = dockerInspect) {
  const fail = (why) => { throw new Error(`refusing E2E target ${run?.base}: ${why}`); };
  if (!run || typeof run !== 'object') fail('no run manifest');
  const { runId, container, network, volume, base } = run;
  if (typeof runId !== 'string' || !RUN_ID.test(runId)) fail(`malformed run id ${JSON.stringify(runId)}`);
  if (container !== `scrybox-${runId}` || network !== `${container}-net` || volume !== `${container}-db`) {
    fail('resource names are not the ones derived from the run id');
  }
  const get = (kind, name) => {
    try { return inspect(kind, name); } catch (e) { return fail(`${kind} ${name} not inspectable (${String(e.message).split('\n')[0]})`); }
  };
  const c = get('container', container);
  const n = get('network', network);
  const v = get('volume', volume);
  for (const [what, labels] of [['container', c?.Config?.Labels], ['network', n?.Labels], ['volume', v?.Labels]]) {
    if (labels?.[LABEL] !== runId) fail(`${what} is not labelled ${LABEL}=${runId}`);
  }
  if (n.Internal !== true) fail('network is not --internal');
  const nets = c.NetworkSettings?.Networks ?? {};
  if (Object.keys(nets).length !== 1 || !nets[network]) fail(`container networks are [${Object.keys(nets)}], not [${network}]`);
  const db = (c.Mounts ?? []).find((m) => m.Destination === '/app/database');
  if (db?.Type !== 'volume' || db.Name !== volume) fail(`/app/database is not the run volume ${volume}`);
  if (Object.values(c.NetworkSettings?.Ports ?? {}).some((b) => b && b.length)) fail('container publishes host ports');
  let url;
  try { url = new URL(base); } catch { fail('base is not a URL'); }
  if (url.protocol !== 'http:' || !nets[network].IPAddress || url.hostname !== nets[network].IPAddress || url.port !== '3001') {
    fail('base URL is not the container\'s internal IP:3001');
  }
  return run;
}
