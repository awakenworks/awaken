/**
 * Linux /proc process-tree RSS / VmHWM / CPU sampler + percentile math for transparent benchmarking.
 * Sums memory across the root PID and all live descendants so multi-process runtimes never under-report.
 */
import fs from 'node:fs';
import { execFileSync } from 'node:child_process';

function readProcSnapshot() {
  const procs = new Map();
  let entries = [];
  try { entries = fs.readdirSync('/proc'); } catch { return procs; }
  for (const name of entries) {
    if (!/^\d+$/.test(name)) continue;
    const pid = Number(name);
    try {
      const raw = fs.readFileSync(`/proc/${pid}/status`, 'utf8');
      const ppidM = raw.match(/^PPid:\s+(\d+)/m);
      const rssM = raw.match(/^VmRSS:\s+(\d+)\s+kB/m);
      const hwmM = raw.match(/^VmHWM:\s+(\d+)\s+kB/m);
      const threadsM = raw.match(/^Threads:\s+(\d+)/m);
      procs.set(pid, {
        pid,
        ppid: ppidM ? Number(ppidM[1]) : 0,
        rssKb: rssM ? Number(rssM[1]) : 0,
        hwmKb: hwmM ? Number(hwmM[1]) : 0,
        threads: threadsM ? Number(threadsM[1]) : 0,
      });
    } catch {}
  }
  return procs;
}

export function measureProcessTreeMemory(rootPid) {
  const procs = readProcSnapshot();
  if (!procs.has(rootPid)) return { alive: false, rssMb: 0, hwmMb: 0, pids: 0, threads: 0 };
  const childrenByPpid = new Map();
  for (const p of procs.values()) {
    if (!childrenByPpid.has(p.ppid)) childrenByPpid.set(p.ppid, []);
    childrenByPpid.get(p.ppid).push(p.pid);
  }
  const visited = new Set();
  const stack = [rootPid];
  let rssKb = 0, hwmKb = 0, threads = 0;
  while (stack.length > 0) {
    const pid = stack.pop();
    if (visited.has(pid)) continue;
    visited.add(pid);
    const info = procs.get(pid);
    if (!info) continue;
    rssKb += info.rssKb;
    hwmKb += info.hwmKb;
    threads += info.threads;
    for (const c of childrenByPpid.get(pid) || []) stack.push(c);
  }
  return {
    alive: true,
    rssMb: Number((rssKb / 1024).toFixed(2)),
    hwmMb: Number((hwmKb / 1024).toFixed(2)),
    pids: visited.size,
    threads,
  };
}

export function createMemorySampler(rootPid, intervalMs = 60) {
  const samples = [];
  const t0 = performance.now();
  const record = () => {
    const m = measureProcessTreeMemory(rootPid);
    if (m.alive) samples.push({ tMs: Math.round(performance.now() - t0), ...m });
  };
  record();
  const timer = setInterval(record, intervalMs);
  return {
    stop() {
      clearInterval(timer);
      record();
      const rssVals = samples.map((s) => s.rssMb);
      const peakRssMb = rssVals.length ? Math.max(...rssVals) : 0;
      const meanRssMb = rssVals.length ? Number((rssVals.reduce((a, b) => a + b, 0) / rssVals.length).toFixed(2)) : 0;
      const peakHwmMb = samples.length ? Math.max(...samples.map((s) => s.hwmMb)) : 0;
      return { samples, peakRssMb, meanRssMb, peakHwmMb };
    },
  };
}

export function readProcIoBytes(pid) {
  try {
    const raw = fs.readFileSync(`/proc/${pid}/io`, 'utf8');
    const wcharM = raw.match(/^wchar:\s+(\d+)/m);
    const writeBytesM = raw.match(/^write_bytes:\s+(\d+)/m);
    const syscwM = raw.match(/^syscw:\s+(\d+)/m);
    return {
      wcharBytes: wcharM ? Number(wcharM[1]) : 0,
      diskWriteBytes: writeBytesM ? Number(writeBytesM[1]) : 0,
      writeSyscalls: syscwM ? Number(syscwM[1]) : 0,
    };
  } catch {
    return { wcharBytes: 0, diskWriteBytes: 0, writeSyscalls: 0 };
  }
}

export function measureDiskBytes(targetPath) {
  try {
    const out = execFileSync('du', ['-sb', targetPath], { encoding: 'utf8' });
    return Number(out.trim().split(/\s+/)[0]) || 0;
  } catch {
    return 0;
  }
}

export function percentile(values, p) {
  if (!values.length) return 0;
  const sorted = [...values].sort((a, b) => a - b);
  const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1));
  return Number(sorted[idx].toFixed(2));
}

export function summarizeLatencies(msList) {
  if (!msList.length) return { count: 0, minMs: 0, p50Ms: 0, p95Ms: 0, p99Ms: 0, maxMs: 0, meanMs: 0 };
  const sorted = [...msList].sort((a, b) => a - b);
  const sum = sorted.reduce((a, b) => a + b, 0);
  return {
    count: sorted.length,
    minMs: Number(sorted[0].toFixed(2)),
    p50Ms: percentile(sorted, 50),
    p95Ms: percentile(sorted, 95),
    p99Ms: percentile(sorted, 99),
    maxMs: Number(sorted[sorted.length - 1].toFixed(2)),
    meanMs: Number((sum / sorted.length).toFixed(2)),
  };
}
