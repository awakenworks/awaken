// One task-owned PostgreSQL lifecycle for production E2E scenarios.
import { execFileSync } from 'node:child_process';
import { waitForValue } from '../harness.mjs';

export function docker(...args) {
  return execFileSync('docker', args, { encoding: 'utf8' }).trim();
}

export async function startPostgres({ namePrefix = 'awaken-shared-pool-pg' } = {}) {
  const inherited = process.env.SESSION_DEPLOYMENT_DATABASE_URL;
  if (inherited) return { container: null, url: inherited, owned: false };
  const container = `${namePrefix}-${process.pid}-${Date.now()}`;
  docker(
    'run', '-d', '--name', container,
    '-e', 'POSTGRES_PASSWORD=test',
    '-e', 'POSTGRES_DB=awaken',
    '-p', '127.0.0.1::5432',
    '--health-cmd=psql -U postgres -d awaken -c "SELECT 1" >/dev/null',
    '--health-interval=1s', '--health-timeout=2s', '--health-retries=30',
    'postgres:16-alpine',
  );
  await waitForValue(
    () => docker('inspect', '--format', '{{.State.Health.Status}}', container),
    (health) => health === 'healthy',
    'disposable Postgres to become healthy',
    { timeoutMs: 60_000, pollMs: 250 },
  );
  const mapping = docker('port', container, '5432/tcp').split('\n')[0];
  const hostPort = mapping.slice(mapping.lastIndexOf(':') + 1);
  return {
    container,
    url: `postgres://postgres:test@127.0.0.1:${hostPort}/awaken`,
    owned: true,
  };
}

export function stopPostgres(pg) {
  if (pg?.owned && pg.container) {
    try {
      docker('rm', '-f', pg.container);
    } catch {
      // Best-effort cleanup of the task-owned container.
    }
  }
}
