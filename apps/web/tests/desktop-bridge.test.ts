import { describe, expect, it } from 'vitest';
import { messageFrom } from '../../desktop/src/lib/bridge';

describe('desktop messageFrom', () => {
  it('keeps the firewall hint for LAN connection timeouts', () => {
    const text = messageFrom('Connection timed out. Confirm both computers are on the same network and the firewall allows TrapLink.');
    expect(text).toMatch(/firewall/i);
    expect(text).not.toMatch(/device didn't respond/i);
    expect(messageFrom('Connection attempt timed out.')).toMatch(/firewall/i);
  });

  it('tells the user to restart an expired control session', () => {
    expect(messageFrom('Input control timed out; start it again.')).toBe('The control session ended. Start control again.');
  });

  it('explains an unconfirmed Flow handoff', () => {
    expect(messageFrom('timeout: the other computer did not confirm Flow.')).toMatch(/didn't confirm Flow/i);
  });

  it('still maps device timeouts to the device message', () => {
    expect(messageFrom('HID++ request timed out')).toBe("The device didn't respond in time. Check the connection and try again.");
  });

  it('says why a copy did not arrive and on which computer', () => {
    const missed = (reason: string) => messageFrom(`The last copy did not reach Studio Mac: ${reason}`);
    expect(missed('Clipboard sharing requires the global switch and peer permission.')).toBe("The last copy didn't reach Studio Mac. Turn on Clipboard in Preferences and allow text for this pair on both computers.");
    expect(missed('Another application is using the clipboard. Try again.')).toMatch(/^The last copy didn't reach Studio Mac\. Another app/);
  });

  it('says what a waiting copy waits for', () => {
    expect(messageFrom('Another copy is still on its way to this computer.')).toMatch(/^Another copy is still on its way between these computers/);
    expect(messageFrom('The clipboard is changing.')).toMatch(/^An app is still changing the clipboard/);
  });

  it('blames the old TrapLink on the other computer for the small text limit', () => {
    expect(messageFrom('Clipboard text exceeds 24 KiB.')).toMatch(/24 KiB limit of the TrapLink version on the other computer/);
    expect(messageFrom('Clipboard text exceeds 16 MiB.')).toMatch(/16 MiB limit/);
  });

  it('does not blame the sign-in server when the other computer is unreachable', () => {
    for (const reason of ['No route to host (os error 113)', 'Connection refused (os error 111)', 'operation timed out']) {
      const text = messageFrom(`Cannot reach peer: ${reason}`);
      expect(text).toMatch(/Open TrapLink there/);
      expect(text).not.toMatch(/server|device/i);
    }
  });
});
