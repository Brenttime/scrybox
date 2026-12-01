// Offline tests for the E2E target guard (no Docker): `node --test` in e2e/.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { verifyTarget, LABEL } from './target.mjs';

const runId = 'e2e-1796095409-aae793ea';
const container = `scrybox-${runId}`;
const network = `${container}-net`;
const volume = `${container}-db`;
const good = () => ({ runId, container, network, volume, base: 'http://172.30.0.2:3001' });

function world(patch = {}) {
  const w = {
    container: {
      Config: { Labels: { [LABEL]: runId } },
      NetworkSettings: { Networks: { [network]: { IPAddress: '172.30.0.2' } }, Ports: { '3001/tcp': null, '3443/tcp': null } },
      Mounts: [{ Type: 'volume', Name: volume, Destination: '/app/database' }, { Type: 'bind', Destination: '/e2e-lsf' }],
    },
    network: { Internal: true, Labels: { [LABEL]: runId } },
    volume: { Labels: { [LABEL]: runId } },
  };
  patch.mutate?.(w);
  return (kind, name) => {
    const expected = { container, network, volume }[kind];
    if (name !== expected || patch.missing === kind) throw new Error(`Error: No such ${kind}: ${name}`);
    return w[kind];
  };
}

const refuses = (run, inspect, re) => assert.throws(() => verifyTarget(run, inspect), re);

test('accepts the run\'s own labelled, internal, unpublished container', () => {
  assert.deepEqual(verifyTarget(good(), world()), good());
});

test('refuses a missing or malformed run id even when labels are absent too', () => {
  const noLabels = world({ mutate: (w) => { delete w.container.Config.Labels[LABEL]; } });
  refuses({ ...good(), runId: undefined }, noLabels, /malformed run id/);
  refuses({ ...good(), runId: 'bindarr' }, world(), /malformed run id/);
});

test('refuses names not derived from the run id (e.g. production)', () => {
  refuses({ ...good(), container: 'bindarr' }, world(), /derived from the run id/);
  refuses({ ...good(), volume: 'bindarr-host_bindarr-data' }, world(), /derived from the run id/);
});

test('refuses a missing or foreign run label on any resource', () => {
  for (const kind of ['container', 'network', 'volume']) {
    const w = world({ mutate: (x) => { const l = kind === 'container' ? x.container.Config.Labels : x[kind].Labels; delete l[LABEL]; } });
    refuses(good(), w, new RegExp(`${kind} is not labelled`));
  }
  refuses(good(), world({ mutate: (w) => { w.volume.Labels[LABEL] = 'e2e-1-other'; } }), /volume is not labelled/);
});

test('refuses when a resource does not exist', () => {
  refuses(good(), world({ missing: 'volume' }), /volume .* not inspectable/);
});

test('refuses a database mount that is not the run volume', () => {
  refuses(good(), world({ mutate: (w) => { w.container.Mounts[0].Name = 'bindarr-host_bindarr-data'; } }), /\/app\/database is not the run volume/);
  refuses(good(), world({ mutate: (w) => { w.container.Mounts[0] = { Type: 'bind', Source: '/srv/db', Destination: '/app/database' }; } }), /not the run volume/);
  refuses(good(), world({ mutate: (w) => { w.container.Mounts.shift(); } }), /not the run volume/);
});

test('refuses non-internal networks, extra networks and published ports', () => {
  refuses(good(), world({ mutate: (w) => { w.network.Internal = false; } }), /not --internal/);
  refuses(good(), world({ mutate: (w) => { w.container.NetworkSettings.Networks.bridge = { IPAddress: '172.17.0.5' }; } }), /container networks/);
  refuses(good(), world({ mutate: (w) => { w.container.NetworkSettings.Ports['3001/tcp'] = [{ HostIp: '0.0.0.0', HostPort: '3002' }]; } }), /publishes host ports/);
});

test('refuses a base URL that is not the container IP on 3001', () => {
  refuses({ ...good(), base: 'http://192.168.4.37:3001' }, world(), /internal IP/);
  refuses({ ...good(), base: 'http://172.30.0.2:3002' }, world(), /internal IP/);
  refuses({ ...good(), base: 'https://172.30.0.2:3001' }, world(), /internal IP/);
  refuses({ ...good(), base: 'nonsense' }, world(), /internal IP/);
  refuses({ ...good(), base: 'http://172.30.0.2:3001/x?y#z' }, world(), /internal IP/);
  refuses(good(), world({ mutate: (w) => { w.container.NetworkSettings.Networks[network].IPAddress = ''; } }), /internal IP/);
});
