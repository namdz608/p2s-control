import { createHmac, randomBytes, timingSafeEqual } from 'node:crypto';
import { chmodSync, readFileSync, renameSync, writeFileSync } from 'node:fs';

export const SESSION_TTL_SECONDS = 12 * 3600;

export class SessionModel {
  constructor(key, file = '') {
    this.key = key;
    this.file = file;
    this.sessions = new Map();
    if (file) this.load();
  }

  sign(id) {
    return createHmac('sha256', this.key).update(id).digest('base64url');
  }

  load() {
    let text;
    try {
      text = readFileSync(this.file, 'utf8');
    } catch (error) {
      if (error.code === 'ENOENT') return;
      throw error;
    }
    let saved;
    try {
      saved = JSON.parse(text);
    } catch {
      throw new Error('Không đọc được phiên đăng nhập.');
    }
    if (!saved || typeof saved !== 'object' || Array.isArray(saved))
      throw new Error('Không đọc được phiên đăng nhập.');
    const now = Date.now();
    for (const [id, expires] of Object.entries(saved)) {
      if (typeof id !== 'string' || !Number.isFinite(expires) || expires < now) continue;
      this.sessions.set(id, { expires });
    }
  }

  persist() {
    if (!this.file) return;
    const saved = {};
    for (const [id, session] of this.sessions) saved[id] = session.expires;
    const temporary = `${this.file}.${randomBytes(5).toString('hex')}.tmp`;
    writeFileSync(temporary, JSON.stringify(saved), { mode: 0o600 });
    chmodSync(temporary, 0o600);
    renameSync(temporary, this.file);
  }

  find(token) {
    if (!token) return null;
    const [id, signature] = token.split('.');
    const expected = this.sign(id);
    if (
      !signature ||
      signature.length !== expected.length ||
      !timingSafeEqual(Buffer.from(signature), Buffer.from(expected))
    )
      return null;
    const session = this.sessions.get(id);
    if (!session || session.expires < Date.now()) {
      if (session) {
        this.sessions.delete(id);
        this.persist();
      }
      return null;
    }
    return id;
  }

  create() {
    const now = Date.now();
    for (const [id, session] of this.sessions) {
      if (session.expires < now) this.sessions.delete(id);
    }
    if (this.sessions.size >= 32) this.sessions.delete(this.sessions.keys().next().value);
    const id = randomBytes(32).toString('base64url');
    this.sessions.set(id, { expires: now + SESSION_TTL_SECONDS * 1000 });
    this.persist();
    return `${id}.${this.sign(id)}`;
  }

  remove(token) {
    const id = this.find(token);
    if (id) {
      this.sessions.delete(id);
      this.persist();
    }
  }
}
