import { describe, expect, it, vi } from 'vitest';
import { startLoginPoll, type LoginCheck } from '../../desktop/src/lib/login-poll';

type Result = { status: string };

function controlledChecks() {
  const pending: Array<(result: Result) => void> = [];
  let active = 0;
  let maxActive = 0;
  const check = vi.fn(() => new Promise<Result>(resolve => {
    active += 1; maxActive = Math.max(maxActive, active);
    pending.push(result => { active -= 1; resolve(result); });
  }));
  const answer = async (status: string) => { pending.shift()!({ status }); await flush(); };
  return { check, answer, maxActive: () => maxActive, waiting: () => pending.length };
}
const flush = () => new Promise(resolve => setTimeout(resolve, 0));
const noWait = { now: () => 0, wait: async () => {}, minGapMs: 0 };

describe('startLoginPoll', () => {
  it('starts the next check only after the previous one answers and stops when sign-in ends', async () => {
    const checks = controlledChecks();
    const running = { current: null as LoginCheck<Result> };
    const onDone = vi.fn();
    startLoginPoll({ key: 1, check: checks.check, running, onDone, onError: vi.fn(), ...noWait });
    expect(checks.check).toHaveBeenCalledTimes(1);
    await checks.answer('pending');
    await checks.answer('pending');
    expect(checks.check).toHaveBeenCalledTimes(3);
    await checks.answer('authorized');
    expect(onDone).toHaveBeenCalledWith({ status: 'authorized' });
    expect(checks.check).toHaveBeenCalledTimes(3);
    expect(checks.maxActive()).toBe(1);
    expect(running.current).toBeNull();
  });

  it('a restarted poll waits for the running check and still gets its answer', async () => {
    const checks = controlledChecks();
    const running = { current: null as LoginCheck<Result> };
    const first = vi.fn();
    const second = vi.fn();
    const stop = startLoginPoll({ key: 7, check: checks.check, running, onDone: first, onError: vi.fn(), ...noWait });
    stop();
    startLoginPoll({ key: 7, check: checks.check, running, onDone: second, onError: vi.fn(), ...noWait });
    await flush();
    expect(checks.check).toHaveBeenCalledTimes(1);
    await checks.answer('authorized');
    expect(first).not.toHaveBeenCalled();
    expect(second).toHaveBeenCalledWith({ status: 'authorized' });
  });

  it('a new sign-in does not reuse the check of a cancelled one', async () => {
    const checks = controlledChecks();
    const running = { current: null as LoginCheck<Result> };
    const old = vi.fn();
    const next = vi.fn();
    startLoginPoll({ key: 1, check: checks.check, running, onDone: old, onError: vi.fn(), ...noWait })();
    startLoginPoll({ key: 2, check: checks.check, running, onDone: next, onError: vi.fn(), ...noWait });
    expect(checks.check).toHaveBeenCalledTimes(2);
    await checks.answer('denied');
    expect(old).not.toHaveBeenCalled();
    expect(next).not.toHaveBeenCalled();
    await checks.answer('authorized');
    expect(next).toHaveBeenCalledWith({ status: 'authorized' });
  });

  it('stops on an error and ignores answers after stop', async () => {
    const onError = vi.fn();
    const failing = vi.fn(async () => { throw new Error('offline'); });
    startLoginPoll({ key: 1, check: failing, running: { current: null }, onDone: vi.fn(), onError, ...noWait });
    await flush();
    expect(onError).toHaveBeenCalledTimes(1);
    expect(failing).toHaveBeenCalledTimes(1);

    const checks = controlledChecks();
    const onDone = vi.fn();
    const stop = startLoginPoll({ key: 2, check: checks.check, running: { current: null }, onDone, onError: vi.fn(), ...noWait });
    stop();
    await checks.answer('authorized');
    expect(onDone).not.toHaveBeenCalled();
    expect(checks.check).toHaveBeenCalledTimes(1);
  });

  it('spaces out checks that answer at once instead of looping', async () => {
    let clock = 0;
    const waits: number[] = [];
    let calls = 0;
    const check = async () => ({ status: ++calls < 3 ? 'pending' : 'expired' });
    const onDone = vi.fn();
    startLoginPoll({ key: 1, check, running: { current: null }, onDone, onError: vi.fn(), minGapMs: 1000, now: () => clock, wait: async ms => { waits.push(ms); clock += ms; } });
    await flush();
    expect(onDone).toHaveBeenCalledWith({ status: 'expired' });
    expect(waits).toEqual([1000, 1000]);
  });
});
