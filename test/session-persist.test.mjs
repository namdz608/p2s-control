import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { randomBytes } from 'node:crypto';
import { AuthService } from '../server/services/auth.service.mjs';
import { SessionModel } from '../server/models/session.model.mjs';

test('a login session stays valid after the process restarts', () => {
  const directory = mkdtempSync(path.join(tmpdir(), 'p2s-session-'));
  try {
    const key = randomBytes(32);
    const password = 'a7'.repeat(4);
    const first = new AuthService(password, key, directory);
    const login = first.login(password, '127.0.0.1');
    const restarted = new AuthService(password, key, directory);
    assert.equal(restarted.session(login.token), first.session(login.token));
    restarted.logout(login.token);
    const afterLogout = new AuthService(password, key, directory);
    assert.equal(afterLogout.session(login.token), null);
    assert.equal(statSync(path.join(directory, 'sessions.json')).mode & 0o777, 0o600);
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

test('an expired session on disk is not restored after a restart', () => {
  const directory = mkdtempSync(path.join(tmpdir(), 'p2s-session-expired-'));
  try {
    const key = randomBytes(32);
    const file = path.join(directory, 'sessions.json');
    const issued = new SessionModel(key);
    const expiredToken = issued.create();
    const liveToken = issued.create();
    const expiredId = expiredToken.split('.')[0];
    const liveId = liveToken.split('.')[0];
    writeFileSync(
      file,
      JSON.stringify({
        [expiredId]: Date.now() - 1000,
        [liveId]: Date.now() + 60_000,
      }),
      { mode: 0o600 },
    );
    const restored = new SessionModel(key, file);
    assert.equal(restored.find(expiredToken), null);
    assert.equal(restored.find(liveToken), liveId);
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});
