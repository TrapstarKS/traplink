import { describe, expect, it } from 'vitest';
import { shareEqual } from '../../desktop/src/lib/share-equal';

const snapshot = () => ({
  deviceName: 'Work PC',
  listening: true,
  settings: { theme: 'dark', inputEnabled: false },
  peers: [{ id: 'a', connected: true, permissions: { clipboard: true, files: false } }],
  profiles: [{ id: 'p', mappings: [{ source: 'x', target: 'y' }] }],
  warnings: [] as string[],
  pairingCode: undefined as string | undefined,
});

describe('shareEqual', () => {
  it('keeps the previous object when a poll found no change', () => {
    const previous = snapshot();
    expect(shareEqual(previous, snapshot())).toBe(previous);
    expect(shareEqual(null, previous)).toBe(previous);
  });

  it('replaces only the parts that changed', () => {
    const previous = snapshot();
    const next = snapshot();
    next.peers[0].connected = false;
    const shared = shareEqual(previous, next);
    expect(shared).not.toBe(previous);
    expect(shared).toEqual(next);
    expect(shared.profiles).toBe(previous.profiles);
    expect(shared.settings).toBe(previous.settings);
    expect(shared.peers).not.toBe(previous.peers);
    expect(shared.peers[0].permissions).toBe(previous.peers[0].permissions);
  });

  it('notices added, removed and reordered entries', () => {
    const previous = snapshot();
    const added = { ...snapshot(), warnings: ['Check the firewall.'] };
    expect(shareEqual(previous, added).warnings).toEqual(['Check the firewall.']);
    const { pairingCode: _code, ...removed } = snapshot();
    expect(shareEqual(previous, removed)).not.toBe(previous);
    const withCode = { ...snapshot(), pairingCode: '123456' };
    expect(shareEqual(previous, withCode).pairingCode).toBe('123456');
    const two = { ...snapshot(), peers: [...snapshot().peers, { id: 'b', connected: false, permissions: { clipboard: false, files: false } }] };
    const swapped = { ...two, peers: [two.peers[1], two.peers[0]] };
    expect(shareEqual(two, swapped).peers.map(peer => peer.id)).toEqual(['b', 'a']);
  });
});
