import { describe, it, beforeAll, afterAll, afterEach, expect } from 'vitest';
import * as fs from 'fs';
import * as http from 'http';
import * as path from 'path';
import WebSocket from 'ws';
import { DriftProcess, runDriftCli } from './helpers/drift-process.js';
import { WsBrowserClient } from './helpers/ws-client.js';

const PASSWORD = 'test-secret';

interface RawResponse {
  status: number;
  headers: http.IncomingHttpHeaders;
  body: string;
}

/** fetch() refuses to set Host and Origin, so these tests use http directly. */
function request(
  drift: DriftProcess,
  urlPath: string,
  opts: { method?: string; headers?: Record<string, string>; body?: unknown } = {},
): Promise<RawResponse> {
  return new Promise((resolve, reject) => {
    const payload = opts.body === undefined ? undefined : JSON.stringify(opts.body);
    const req = http.request(
      {
        host: '127.0.0.1',
        port: drift.port,
        path: urlPath,
        method: opts.method ?? 'GET',
        headers: {
          ...(payload === undefined
            ? {}
            : { 'Content-Type': 'application/json', 'Content-Length': String(Buffer.byteLength(payload)) }),
          ...opts.headers,
        },
      },
      (res) => {
        let body = '';
        res.on('data', (chunk) => (body += chunk));
        res.on('end', () => resolve({ status: res.statusCode ?? 0, headers: res.headers, body }));
      },
    );
    req.on('error', reject);
    req.end(payload);
  });
}

/** Resolves with the upgrade status: 101 when the socket opens, else the HTTP status. */
function wsUpgradeStatus(drift: DriftProcess, headers: Record<string, string>): Promise<number> {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(drift.wsUrl, { headers });
    ws.once('open', () => {
      ws.terminate();
      resolve(101);
    });
    ws.once('unexpected-response', (_req, res) => {
      res.resume();
      resolve(res.statusCode ?? 0);
    });
    ws.once('error', reject);
  });
}

/** Sends one plaintext browser message and collects the replies until the server closes or 1.5s pass. */
function plaintextReplies(drift: DriftProcess, headers: Record<string, string> = {}): Promise<string[]> {
  return new Promise((resolve, reject) => {
    const types: string[] = [];
    const ws = new WebSocket(drift.wsUrl, { headers });
    const timer = setTimeout(() => ws.terminate(), 1_500);
    ws.once('open', () => ws.send(JSON.stringify({ type: 'InfoRequest' })));
    ws.on('message', (data) => {
      const type = JSON.parse(data.toString()).type;
      if (type !== 'KeyExchange') types.push(type);
    });
    ws.once('close', () => {
      clearTimeout(timer);
      resolve(types);
    });
    ws.once('error', reject);
  });
}

/** Joins as a drift peer with a proof that cannot be right and returns the server's error. */
function peerRefusal(drift: DriftProcess, headers: Record<string, string>): Promise<string> {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(drift.wsUrl, { headers });
    const bytes = Buffer.alloc(32, 9).toString('base64');
    ws.on('message', (data) => {
      const msg = JSON.parse(data.toString());
      if (msg.type === 'KeyExchange') ws.send(JSON.stringify({ type: 'KeyExchange', public_key: bytes, protocol_version: 3 }));
      if (msg.type === 'AuthChallenge') ws.send(JSON.stringify({ type: 'AuthResponse', proof: bytes }));
      if (msg.type === 'Error') {
        resolve(msg.message);
        ws.terminate();
      }
    });
    ws.once('close', () => reject(new Error('closed without an error message')));
    ws.once('error', reject);
  });
}

let tmpDir: string;

function servedDir(name: string): string {
  const dir = path.join(tmpDir, name);
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(path.join(dir, `${name}.txt`), `${name} content`);
  return dir;
}

beforeAll(() => {
  tmpDir = fs.mkdtempSync('/tmp/drift-web-access-');
});

afterAll(() => {
  fs.rmSync(tmpDir, { recursive: true, force: true });
});

describe('web access with --password', () => {
  let drift: DriftProcess;
  let other: DriftProcess;

  beforeAll(async () => {
    drift = new DriftProcess({ cwd: servedDir('protected'), password: PASSWORD });
    other = new DriftProcess({ cwd: servedDir('other') });
    await Promise.all([drift.start(), other.start()]);
  }, 30_000);

  afterAll(async () => {
    await Promise.all([drift?.stop(), other?.stop()]);
  }, 15_000);

  it('asks for sign-in on every API route', async () => {
    const routes: [string, string, unknown?][] = [
      ['GET', '/api/browse'],
      ['GET', '/api/browse-remote'],
      ['GET', '/api/info'],
      ['POST', '/api/connect', { target: `127.0.0.1:${other.port}` }],
      ['POST', '/api/reconnect'],
      ['POST', '/api/disconnect'],
    ];
    for (const [method, route, body] of routes) {
      const res = await request(drift, route, { method, body });
      expect(res.status, `${method} ${route}`).toBe(401);
      expect(res.body, `${method} ${route}`).not.toContain('protected');
    }
  });

  it('does not connect out, list files or accept a push before sign-in', async () => {
    await request(drift, '/api/connect', {
      method: 'POST',
      body: { target: `127.0.0.1:${other.port}` },
    });

    const info = await fetch(`${other.baseUrl}/api/info`).then((r) => r.json());
    expect(info.has_remote).toBe(false);

    const listing = await fetch(`${other.baseUrl}/api/browse-remote?path=.`);
    expect(listing.status).toBe(400);

    const outside = path.join(tmpDir, 'outside');
    fs.mkdirSync(outside);
    const ws = await WsBrowserClient.connect(other.wsUrl);
    try {
      const id = crypto.randomUUID();
      const done = ws.waitForTransferComplete(id, 10_000);
      ws.send({
        type: 'TransferRequest',
        id,
        entries: [{ relative_path: 'other.txt', size: 13, is_dir: false, permissions: 0o644 }],
        direction: 'Push',
        destination_path: outside,
      });
      await expect(done).rejects.toThrow();
    } finally {
      ws.close();
    }
    expect(fs.readdirSync(outside)).toEqual([]);
  }, 30_000);

  it('ignores plaintext clients on /ws before sign-in', async () => {
    expect(await plaintextReplies(drift)).toEqual([]);
    expect(await plaintextReplies(drift, { Origin: drift.baseUrl })).toEqual([]);
    expect(await plaintextReplies(drift, { Cookie: `drift_session_${drift.port}=guess` })).toEqual([]);
  });

  it('rejects a wrong password and sets no cookie', async () => {
    for (const password of ['wrong', `${PASSWORD} `]) {
      const res = await request(drift, '/api/login', { method: 'POST', body: { password } });
      expect(res.status).toBe(401);
      expect(res.headers['set-cookie']).toBeUndefined();
    }
    await drift.login(); // clears the wrong attempts for the tests below
  });

  it('serves the sign-in page without a session', async () => {
    const res = await request(drift, '/');
    expect(res.status).toBe(200);
    expect(res.headers['content-type']).toContain('text/html');
  });

  it('opens the API and /ws after sign-in', async () => {
    const cookie = await drift.login();

    const browse = await request(drift, '/api/browse', { headers: { Cookie: cookie } });
    expect(browse.status).toBe(200);
    expect(browse.body).toContain('protected.txt');

    const connect = await request(drift, '/api/connect', {
      method: 'POST',
      headers: { Cookie: cookie, Origin: drift.baseUrl },
      body: { target: `127.0.0.1:${other.port}` },
    });
    expect(JSON.parse(connect.body).success).toBe(true);

    const replies = await plaintextReplies(drift, { Cookie: cookie, Origin: drift.baseUrl });
    expect(replies).toContain('InfoResponse');

    await request(drift, '/api/disconnect', { method: 'POST', headers: { Cookie: cookie } });
  }, 30_000);

  it('issues an HttpOnly, same-site cookie named after the port', async () => {
    const res = await request(drift, '/api/login', {
      method: 'POST',
      headers: { Origin: drift.baseUrl },
      body: { password: PASSWORD },
    });
    const cookie = res.headers['set-cookie']?.[0] ?? '';
    expect(cookie).toMatch(new RegExp(`^drift_session_${drift.port}=[0-9a-f]{64};`));
    expect(cookie).toContain('HttpOnly');
    expect(cookie).toContain('SameSite=Strict');
    expect(cookie).not.toContain('Secure');
  });

  it('marks the cookie Secure when signing in over HTTPS', async () => {
    const res = await request(drift, '/api/login', {
      method: 'POST',
      headers: { Host: 'files.example.com', Origin: 'https://files.example.com' },
      body: { password: PASSWORD },
    });
    expect(res.status).toBe(204);
    expect(res.headers['set-cookie']?.[0]).toMatch(/; Secure$/);
  });

  it('finds its session among other cookies', async () => {
    const res = await request(drift, '/api/browse', {
      headers: { Cookie: `a=1; ${await drift.login()}; b=2` },
    });
    expect(res.status).toBe(200);
  });

  it('refuses other origins even with a session', async () => {
    const headers = { Cookie: await drift.login(), Origin: `http://127.0.0.1:${other.port}` };
    expect((await request(drift, '/api/disconnect', { method: 'POST', headers })).status).toBe(403);
    expect((await request(drift, '/api/login', { method: 'POST', headers, body: { password: PASSWORD } })).status).toBe(403);
    expect(await wsUpgradeStatus(drift, headers)).toBe(403);
  });

  it('does not accept a session from another drift', async () => {
    const second = new DriftProcess({ cwd: servedDir('second'), password: PASSWORD });
    await second.start();
    try {
      const token = (await second.login()).split('=')[1];
      const res = await request(drift, '/api/browse', {
        headers: { Cookie: `drift_session_${drift.port}=${token}` },
      });
      expect(res.status).toBe(401);
    } finally {
      await second.stop();
    }
  }, 30_000);

  it('treats an empty password as a password', async () => {
    const empty = new DriftProcess({ cwd: servedDir('empty'), password: '' });
    await empty.start();
    try {
      expect((await request(empty, '/api/browse')).status).toBe(401);
      const res = await request(empty, '/api/browse', { headers: { Cookie: await empty.login() } });
      expect(res.status).toBe(200);
    } finally {
      await empty.stop();
    }
  }, 30_000);

  it('can be opened by a domain name, for a reverse proxy', async () => {
    const res = await request(drift, '/api/browse', {
      headers: { Host: 'files.example.com', Cookie: await drift.login() },
    });
    expect(res.status).toBe(200);
  });

  it('keeps ls, pull and send working with the password', async () => {
    const target = ['--target', `127.0.0.1:${drift.port}`, '--password', PASSWORD];
    expect(runDriftCli(['ls', ...target])).toContain('protected.txt');

    const out = path.join(tmpDir, 'pulled');
    fs.mkdirSync(out);
    runDriftCli(['pull', ...target, 'protected.txt', '--output', out]);
    expect(fs.readFileSync(path.join(out, 'protected.txt'), 'utf-8')).toBe('protected content');

    const file = path.join(tmpDir, 'sent.txt');
    fs.writeFileSync(file, 'sent content');
    runDriftCli(['send', ...target, file]);
    // send exits once the data is out, which can be before the receiver has written it
    const received = path.join(drift.cwd, 'sent.txt');
    await expect.poll(() => fs.existsSync(received) && fs.readFileSync(received, 'utf-8')).toBe('sent content');
  }, 60_000);
});

describe('web access with --password and --disable-ui', () => {
  let drift: DriftProcess;

  beforeAll(async () => {
    drift = new DriftProcess({ cwd: servedDir('headless'), password: PASSWORD, disableUi: true });
    await drift.start();
  }, 30_000);

  afterAll(() => drift?.stop(), 15_000);

  it('accepts drift peers only', async () => {
    expect((await request(drift, '/api/login', { method: 'POST', body: { password: PASSWORD } })).status).toBe(404);
    expect(await plaintextReplies(drift)).toEqual([]);
    expect(runDriftCli(['ls', '--target', `127.0.0.1:${drift.port}`, '--password', PASSWORD])).toContain('headless.txt');
  }, 30_000);
});

describe('cooldown after wrong passwords', () => {
  let drift: DriftProcess;

  afterEach(() => drift?.stop(), 15_000);

  async function start(...args: string[]): Promise<void> {
    drift = new DriftProcess({ cwd: servedDir('guarded'), password: PASSWORD, args });
    await drift.start();
  }

  function signIn(password: string, forwardedFor?: string): Promise<RawResponse> {
    return request(drift, '/api/login', {
      method: 'POST',
      headers: forwardedFor ? { 'X-Forwarded-For': forwardedFor } : {},
      body: { password },
    });
  }

  function ls(password?: string): string {
    const auth = password === undefined ? [] : ['--password', password];
    return runDriftCli(['ls', '--target', `127.0.0.1:${drift.port}`, ...auth]);
  }

  it('refuses the right password for 30 minutes after 3 wrong sign-ins', async () => {
    await start();
    const cookie = await drift.login();
    for (let i = 0; i < 3; i++) expect((await signIn('wrong')).status).toBe(401);

    const refused = await signIn(PASSWORD);
    expect(refused.status).toBe(429);
    expect(refused.headers['set-cookie']).toBeUndefined();
    expect(refused.body).toContain('30 minutes');
    const wait = Number(refused.headers['retry-after']);
    expect(wait).toBeGreaterThan(29 * 60);
    expect(wait).toBeLessThanOrEqual(30 * 60);

    // Drift peers share the count, browsers that are signed in keep working
    expect(() => ls(PASSWORD)).toThrow(/too many wrong passwords/i);
    expect((await request(drift, '/api/browse', { headers: { Cookie: cookie } })).status).toBe(200);
  }, 30_000);

  it('counts wrong passwords from drift peers', async () => {
    await start();
    for (let i = 0; i < 3; i++) expect(() => ls('wrong')).toThrow(/authentication failed/i);
    expect(() => ls(PASSWORD)).toThrow(/too many wrong passwords/i);
    expect((await signIn(PASSWORD)).status).toBe(429);
  }, 30_000);

  it('does not let parallel attempts past the limit', async () => {
    await start();
    const statuses = await Promise.all(Array.from({ length: 30 }, () => signIn('wrong').then((r) => r.status)));
    expect(statuses.filter((s) => s === 401)).toHaveLength(3);
    expect(statuses.filter((s) => s === 429)).toHaveLength(27);
  }, 30_000);

  it('starts over after a correct password, and ignores peers that send none', async () => {
    await start();
    for (let round = 0; round < 2; round++) {
      await signIn('wrong');
      expect(() => ls('wrong')).toThrow();
      expect(() => ls()).toThrow(/requires a password/i);
      expect(ls(PASSWORD)).toContain('guarded.txt');
    }
  }, 30_000);

  it('ignores X-Forwarded-For by default', async () => {
    await start();
    for (let i = 0; i < 3; i++) await signIn('wrong', `203.0.113.${i}`);
    expect((await signIn(PASSWORD, '203.0.113.9')).status).toBe(429);
    expect(await peerRefusal(drift, { 'X-Forwarded-For': '203.0.113.9' })).toMatch(/too many wrong passwords/i);
  }, 30_000);

  it('counts each client behind a local reverse proxy separately with --trust-proxy', async () => {
    await start('--trust-proxy');
    for (let i = 0; i < 3; i++) await signIn('wrong', `198.51.100.${i}, 203.0.113.1`);
    expect((await signIn(PASSWORD, '203.0.113.1')).status).toBe(429);
    expect((await signIn(PASSWORD, '203.0.113.2')).status).toBe(204);
    expect((await signIn(PASSWORD)).status).toBe(204);

    expect(await peerRefusal(drift, { 'X-Forwarded-For': '203.0.113.1' })).toMatch(/too many wrong passwords/i);
    expect(await peerRefusal(drift, { 'X-Forwarded-For': '203.0.113.2' })).toBe('authentication failed');
  }, 30_000);

  it('can be adjusted with flags', async () => {
    await start('--max-password-attempts', '1', '--password-cooldown', '5');
    expect((await signIn('wrong')).status).toBe(401);
    const refused = await signIn(PASSWORD);
    expect(refused.status).toBe(429);
    expect(Number(refused.headers['retry-after'])).toBeLessThanOrEqual(5 * 60);
  }, 30_000);

  it('can be turned off with --password-cooldown 0', async () => {
    await start('--password-cooldown', '0');
    for (let i = 0; i < 6; i++) expect((await signIn('wrong')).status).toBe(401);
    expect((await signIn(PASSWORD)).status).toBe(204);
  }, 30_000);
});

describe('web access without a password', () => {
  let drift: DriftProcess;

  beforeAll(async () => {
    drift = new DriftProcess({ cwd: servedDir('open') });
    await drift.start();
  }, 30_000);

  afterAll(() => drift?.stop(), 15_000);

  it('is open to everyone who can reach it', async () => {
    const port = drift.port;
    for (const host of [`localhost:${port}`, `192.168.0.2:${port}`, `[::1]:${port}`, `my-laptop:${port}`, `my-laptop.local:${port}`]) {
      const res = await request(drift, '/api/browse', { headers: { Host: host, Origin: `http://${host}` } });
      expect(res.status, host).toBe(200);
      expect(await wsUpgradeStatus(drift, { Host: host, Origin: `http://${host}` }), host).toBe(101);
    }
    expect(await plaintextReplies(drift)).toContain('InfoResponse');
  }, 30_000);

  it('sends no CORS headers', async () => {
    const res = await request(drift, '/api/connect', {
      method: 'OPTIONS',
      headers: {
        Origin: 'https://other.example',
        'Access-Control-Request-Method': 'POST',
        'Access-Control-Request-Headers': 'content-type',
      },
    });
    expect(res.status).toBe(403);
    expect(res.headers['access-control-allow-origin']).toBeUndefined();
  });

  it('only accepts requests from its own page', async () => {
    for (const origin of ['https://other.example', `http://localhost:${drift.port + 1}`, 'null']) {
      const res = await request(drift, '/api/disconnect', { method: 'POST', headers: { Origin: origin } });
      expect(res.status, origin).toBe(403);
      expect(await wsUpgradeStatus(drift, { Origin: origin }), origin).toBe(403);
    }
  });

  it('refuses API reads started by another site, but not links to the page', async () => {
    for (const site of ['cross-site', 'same-site']) {
      const headers = { 'Sec-Fetch-Site': site };
      expect((await request(drift, '/api/browse', { headers })).status, site).toBe(403);
      expect((await request(drift, '/', { headers })).status, site).toBe(200);
    }
    for (const site of ['same-origin', 'none']) {
      expect((await request(drift, '/api/browse', { headers: { 'Sec-Fetch-Site': site } })).status, site).toBe(200);
    }
  });

  it('only answers to local host names', async () => {
    const host = `other.example:${drift.port}`;
    expect((await request(drift, '/api/browse', { headers: { Host: host } })).status).toBe(403);
    expect(await wsUpgradeStatus(drift, { Host: host, Origin: `http://${host}` })).toBe(403);
  });

  it('accepts drift peers under any host name, for a reverse proxy', async () => {
    expect(await wsUpgradeStatus(drift, { Host: 'files.example.com' })).toBe(101);
  });
});
