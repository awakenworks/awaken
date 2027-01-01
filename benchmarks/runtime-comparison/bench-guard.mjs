/**
 * Anti-jitter (防抖) & Environment Constraint Guard for Awaken Runtime Benchmarks.
 *
 * Enforces reproducible, auditable benchmark hygiene:
 *  1. Cross-process exclusive lock (`/tmp/awaken-bench.lock`) so concurrent benches never fight.
 *  2. Environment preflight: verifies `ulimit -n >= 4096`, `MemAvailable >= 4 GiB`, Linux PSI
 *     (`/proc/pressure/{cpu,memory}`), and CPU loadavg quietness (waits up to `waitQuietSec`
 *     for a calm window, or explicitly flags `noisyHost: true` in the result JSON).
 *  3. Hardware & OS fingerprint capture (CPU model, cores, RAM, kernel, CPU governor).
 *  4. Multi-trial median stabilization (`runStabilized`): runs N trials with inter-trial cooldown,
 *     computes median / min / max / CV%, and flags noisy trials (`cv > maxCv`).
 *  5. Optional CPU pinning (`BENCH_CPU_CORES`, e.g. `0-7`) via `taskset -c` to eliminate
 *     cross-socket / NUMA migration jitter.
 */
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync, spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { setTimeout as delay } from 'node:timers/promises';

const LOCK_PATH = '/tmp/awaken-bench.lock';
const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');

/**
 * Resolve an Awaken release binary without hardcoding host-specific paths:
 *   1. Explicit env override (e.g. `AWAKEN_RELEASE_BIN`)
 *   2. `$CARGO_TARGET_DIR/release/<relPath>` when `CARGO_TARGET_DIR` is set
 *   3. `<repoRoot>/target/release/<relPath>`
 */
export function resolveAwakenBinary(relPath, envVar) {
  if (envVar && process.env[envVar]) return process.env[envVar];
  const targetDir = process.env.CARGO_TARGET_DIR
    ? path.resolve(process.env.CARGO_TARGET_DIR)
    : path.join(REPO_ROOT, 'target');
  return path.join(targetDir, 'release', relPath);
}

function readTextSafe(p) {
  try {
    return fs.readFileSync(p, 'utf8').trim();
  } catch {
    return null;
  }
}

export function readPsiAvg10(resource) {
  const txt = readTextSafe(`/proc/pressure/${resource}`);
  if (!txt) return null;
  const m = txt.match(/some\s+avg10=([\d.]+)/);
  return m ? Number(m[1]) : null;
}

export function readMemAvailableGib() {
  const txt = readTextSafe('/proc/meminfo');
  if (!txt) return null;
  const m = txt.match(/^MemAvailable:\s+(\d+)\s+kB/m);
  return m ? Number((Number(m[1]) / (1024 * 1024)).toFixed(2)) : null;
}

export function readNofileSoftLimit() {
  try {
    const out = execFileSync('bash', ['-lc', 'ulimit -Sn'], { encoding: 'utf8' }).trim();
    return out === 'unlimited' ? 1_048_576 : Number(out);
  } catch {
    return null;
  }
}

export function defaultCoreLayout() {
  const n = os.cpus().length;
  if (process.env.BENCH_PIN_CORES === '0' || n < 4) {
    return { sutCores: null, clientCores: null };
  }
  if (n >= 16) {
    // On >=16-thread hosts (e.g. 16C/32T Ryzen 9 9950X), pin SUT to CCD0
    // physical cores 0-7 (one L3 cache) and load-generator/Mock LLM to 8-11.
    return {
      sutCores: process.env.BENCH_SUT_CORES || process.env.BENCH_CPU_CORES || '0-7',
      clientCores: process.env.BENCH_CLIENT_CORES || '8-11',
    };
  }
  const half = Math.max(2, Math.floor(n / 2));
  return {
    sutCores: process.env.BENCH_SUT_CORES || process.env.BENCH_CPU_CORES || `0-${half - 1}`,
    clientCores: process.env.BENCH_CLIENT_CORES || `${half}-${n - 1}`,
  };
}

export function pinCurrentProcessToClientCores() {
  const { clientCores } = defaultCoreLayout();
  if (!clientCores) return null;
  try {
    execFileSync('taskset', ['-cp', clientCores, String(process.pid)], { stdio: 'ignore' });
    return clientCores;
  } catch {
    return null;
  }
}

export function captureEnvironmentFingerprint() {
  const cpus = os.cpus();
  const governor = readTextSafe('/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor');
  const layout = defaultCoreLayout();
  return {
    hostname: os.hostname(),
    kernel: `${os.type()} ${os.release()} (${os.arch()})`,
    cpuModel: cpus[0]?.model || 'unknown',
    cpuCores: cpus.length,
    cpuGovernor: governor || 'unavailable',
    totalMemGib: Number((os.totalmem() / (1024 ** 3)).toFixed(1)),
    memAvailableGib: readMemAvailableGib(),
    nofileLimit: readNofileSoftLimit(),
    sutPinnedCores: layout.sutCores,
    clientPinnedCores: layout.clientCores,
    loadavg: os.loadavg().map((v) => Number(v.toFixed(2))),
    psiCpuAvg10: readPsiAvg10('cpu'),
    psiMemAvg10: readPsiAvg10('memory'),
  };
}

/**
 * Acquire a cross-process benchmark lock so two benchmarks never run concurrently.
 */
export async function acquireBenchLock(timeoutMs = 60_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const fd = fs.openSync(LOCK_PATH, 'wx');
      fs.writeSync(fd, `${process.pid}\n`);
      return {
        release() {
          try { fs.closeSync(fd); } catch {}
          try { fs.unlinkSync(LOCK_PATH); } catch {}
        },
      };
    } catch (err) {
      if (err?.code !== 'EEXIST') throw err;
      // Check stale PID
      const holder = Number(readTextSafe(LOCK_PATH));
      let alive = false;
      if (Number.isInteger(holder) && holder > 1) {
        try { process.kill(holder, 0); alive = true; } catch {}
      }
      if (!alive) {
        try { fs.unlinkSync(LOCK_PATH); } catch {}
        continue;
      }
      await delay(250);
    }
  }
  throw new Error(`Timed out waiting for benchmark lock ${LOCK_PATH}`);
}

/**
 * Check host quietness & environment constraints before benchmarking.
 * Waits up to `waitQuietSec` seconds for loadavg & PSI to settle.
 * If `strict` is true and constraints fail, throws an error; otherwise returns
 * an explicit audit object with `quiet: boolean` and `warnings: string[]`.
 */
export async function checkEnvironmentConstraints({
  maxLoadPerCore = Number(process.env.BENCH_MAX_LOAD_PER_CORE || 0.35),
  maxCpuPsiAvg10 = Number(process.env.BENCH_MAX_CPU_PSI || 5.0),
  maxMemPsiAvg10 = Number(process.env.BENCH_MAX_MEM_PSI || 5.0),
  minMemAvailableGib = Number(process.env.BENCH_MIN_MEM_GIB || 4.0),
  minNofile = 4096,
  waitQuietSec = Number(process.env.BENCH_WAIT_QUIET_SEC || 10),
  strict = process.env.BENCH_STRICT_ENV === '1',
} = {}) {
  const deadline = Date.now() + waitQuietSec * 1000;
  let env = captureEnvironmentFingerprint();
  let warnings = [];

  while (true) {
    env = captureEnvironmentFingerprint();
    warnings = [];
    const loadPerCore = env.loadavg[0] / Math.max(1, env.cpuCores);
    if (loadPerCore > maxLoadPerCore) {
      warnings.push(`loadavg[0]/cores=${loadPerCore.toFixed(2)} > ${maxLoadPerCore}`);
    }
    if (env.psiCpuAvg10 !== null && env.psiCpuAvg10 > maxCpuPsiAvg10) {
      warnings.push(`cpu_psi_avg10=${env.psiCpuAvg10}% > ${maxCpuPsiAvg10}%`);
    }
    if (env.psiMemAvg10 !== null && env.psiMemAvg10 > maxMemPsiAvg10) {
      warnings.push(`mem_psi_avg10=${env.psiMemAvg10}% > ${maxMemPsiAvg10}%`);
    }
    if (env.memAvailableGib !== null && env.memAvailableGib < minMemAvailableGib) {
      warnings.push(`mem_available=${env.memAvailableGib}GiB < ${minMemAvailableGib}GiB`);
    }
    if (env.nofileLimit !== null && env.nofileLimit < minNofile) {
      warnings.push(`ulimit_nofile=${env.nofileLimit} < ${minNofile}`);
    }
    if (warnings.length === 0 || Date.now() >= deadline) break;
    await delay(1000);
  }

  const report = {
    quiet: warnings.length === 0,
    strict,
    thresholds: { maxLoadPerCore, maxCpuPsiAvg10, maxMemPsiAvg10, minMemAvailableGib, minNofile },
    warnings,
    environment: env,
  };
  if (strict && warnings.length > 0) {
    throw new Error(`Benchmark environment constraints failed (strict mode): ${warnings.join('; ')}`);
  }
  return report;
}

/**
 * Spawn helper that pins SUT processes to dedicated CPU cores via `taskset -c`
 * (defaulting to CCD0 cores `0-7` on >=16-thread hosts, disable via `BENCH_PIN_CORES=0`).
 */
export function spawnPinned(cmd, args, options = {}) {
  const cores = options.cores ?? defaultCoreLayout().sutCores;
  const spawnOpts = { ...options };
  delete spawnOpts.cores;
  if (cores && String(cores).trim().length > 0) {
    return spawn('taskset', ['-c', String(cores).trim(), cmd, ...args], spawnOpts);
  }
  return spawn(cmd, args, spawnOpts);
}

/**
 * Transparent noise/outlier analysis: preserves exact raw P50/P95/P99 while
 * also computing Tukey IQR outlier-filtered trimmed mean & MAD so background
 * scheduling spikes are explicitly quantified rather than hidden.
 */
export function summarizeDenoisedLatencies(values) {
  const sorted = [...values].map(Number).filter(Number.isFinite).sort((a, b) => a - b);
  if (sorted.length === 0) {
    return { count: 0, p50Ms: 0, p95Ms: 0, p99Ms: 0, trimmedMeanMs: 0, madMs: 0, outliersDropped: 0 };
  }
  const pct = (p) => {
    const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1));
    return sorted[idx];
  };
  const q1 = pct(25);
  const med = pct(50);
  const q3 = pct(75);
  const iqr = Math.max(0, q3 - q1);
  const lo = q1 - 1.5 * iqr;
  const hi = q3 + 1.5 * iqr;
  const kept = sorted.filter((v) => v >= lo && v <= hi);
  const clean = kept.length > 0 ? kept : sorted;
  const trimmedMeanMs = clean.reduce((a, b) => a + b, 0) / clean.length;
  const absDevs = sorted.map((v) => Math.abs(v - med)).sort((a, b) => a - b);
  const madMs = absDevs[Math.floor(absDevs.length / 2)];
  return {
    count: sorted.length,
    p50Ms: Number(med.toFixed(2)),
    p95Ms: Number(pct(95).toFixed(2)),
    p99Ms: Number(pct(99).toFixed(2)),
    trimmedMeanMs: Number(trimmedMeanMs.toFixed(2)),
    madMs: Number(madMs.toFixed(2)),
    outliersDropped: sorted.length - clean.length,
  };
}

/**
 * Compare pre-run vs post-run host load/PSI to detect mid-run background noise.
 */
export function measureNoiseWindow(beforeEnv) {
  const after = captureEnvironmentFingerprint();
  const loadDelta = Number((after.loadavg[0] - beforeEnv.loadavg[0]).toFixed(2));
  const midRunNoise =
    (after.psiCpuAvg10 !== null && after.psiCpuAvg10 > 5.0) ||
    (after.psiMemAvg10 !== null && after.psiMemAvg10 > 5.0) ||
    loadDelta > Math.max(2.0, after.cpuCores * 0.2);
  return {
    beforeLoad: beforeEnv.loadavg[0],
    afterLoad: after.loadavg[0],
    loadDelta,
    afterPsiCpuAvg10: after.psiCpuAvg10,
    afterPsiMemAvg10: after.psiMemAvg10,
    midRunNoise,
  };
}

/**
 * Anti-jitter multi-trial wrapper: runs `fn(trialIndex)` `trials` times with a
 * cooldown between trials, extracts numeric `metric(result)`, returns the
 * median trial's full result plus dispersion statistics (`min`, `median`, `max`, `cvPct`, `stable`).
 */
export async function runStabilized(fn, {
  trials = Number(process.env.BENCH_TRIALS || 3),
  cooldownMs = Number(process.env.BENCH_COOLDOWN_MS || 300),
  maxCvPct = Number(process.env.BENCH_MAX_CV_PCT || 15),
  metric = (r) => r.qps,
} = {}) {
  const n = Math.max(1, trials);
  const runs = [];
  for (let i = 0; i < n; i += 1) {
    if (i > 0 && cooldownMs > 0) await delay(cooldownMs);
    runs.push(await fn(i));
  }
  const scored = runs.map((r, idx) => ({ idx, val: Number(metric(r)), r }));
  scored.sort((a, b) => a.val - b.val);
  const mid = scored[Math.floor(scored.length / 2)];
  const vals = scored.map((s) => s.val);
  const mean = vals.reduce((a, b) => a + b, 0) / vals.length;
  const variance = vals.reduce((acc, v) => acc + (v - mean) ** 2, 0) / vals.length;
  const cvPct = mean > 0 ? Number(((Math.sqrt(variance) / mean) * 100).toFixed(1)) : 0;
  return {
    ...mid.r,
    stability: {
      trials: n,
      min: Number(vals[0].toFixed(2)),
      median: Number(mid.val.toFixed(2)),
      max: Number(vals[vals.length - 1].toFixed(2)),
      cvPct,
      stable: cvPct <= maxCvPct,
    },
  };
}
