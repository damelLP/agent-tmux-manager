// Development aid only: a throwaway HTTPS proxy that injects a fixture login for the
// stand-in demo. It starts its own demo, and never accepts a backend address from the caller.
// Run with Node and OpenSSL; accept the throwaway certificate in a private browser profile.
import { execFileSync, spawn } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { request } from 'node:http';
import { createServer } from 'node:https';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';

const folder = mkdtempSync(join(tmpdir(), 'atm-web-demo-cert-'));
const key = join(folder, 'key.pem'), cert = join(folder, 'cert.pem');
const login = 'demo@example.test';
const name = 'atm-web-demo.localhost';
let backend, host, demo;
try {
  execFileSync('openssl', ['req', '-new', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
    '-subj', `/CN=${name}`, '-addext', `subjectAltName=DNS:${name}`, '-keyout', key, '-out', cert],
  { stdio: 'ignore' });
  const proxy = createServer({ key: readFileSync(key), cert: readFileSync(cert) }, (incoming, outgoing) => {
    if (!backend || incoming.headers.host !== host) {
      outgoing.writeHead(backend ? 403 : 503).end();
      return;
    }
    const upstream = request(backend, {
      path: incoming.url, method: incoming.method, agent: false,
      headers: { ...incoming.headers, connection: 'close', 'tailscale-user-login': login },
    }, response => {
      outgoing.writeHead(response.statusCode, response.headers);
      response.pipe(outgoing);
    });
    upstream.on('error', () => {
      if (outgoing.headersSent) outgoing.destroy();
      else outgoing.writeHead(502).end();
    });
    outgoing.on('close', () => upstream.destroy());
    incoming.pipe(upstream);
  });
  proxy.on('error', error => { console.error(`web-demo-https: ${error.message}`); demo?.kill('SIGTERM'); process.exitCode = 1; });
  proxy.listen(0, '127.0.0.1', () => {
    host = `${name}:${proxy.address().port}`;
    demo = spawn(fileURLToPath(new URL('./web-demo.sh', import.meta.url)), [], {
      env: { ...process.env, ATM_WEB_DEMO_PUBLIC_URL: `https://${host}`, ATM_WEB_DEMO_LOGIN: login },
      stdio: ['inherit', 'pipe', 'inherit'],
    });
    createInterface({ input: demo.stdout }).on('line', line => {
      const target = /^Point Tailscale Serve at (http:\/\/127\.0\.0\.1:\d+)$/.exec(line);
      if (target) backend = target[1];
      else console.log(line);
    });
    demo.on('error', error => { console.error(error.message); process.exitCode = 1; proxy.close(); });
    demo.on('exit', (code, signal) => {
      proxy.close();
      proxy.closeAllConnections();
      process.exitCode = code ?? (signal === 'SIGINT' ? 130 : 1);
    });
  });
  for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
    process.on(signal, () => { if (demo) demo.kill(signal); else proxy.close(); });
  }
} finally {
  // The TLS server already owns the key and certificate bytes in memory.
  rmSync(folder, { recursive: true, force: true });
}
