#!/usr/bin/env python3
"""Guard self-hosted CI runners against disk exhaustion with safe pre-job reclaim.

Checks available free disk space on the target path before heavy build/test work
starts. When free space is below ``--min-free-gb`` and ``--reclaim-runner-root``
is provided, safely prunes only clearly stale runner diagnostic logs
(``_diag/Worker_*.log`` and ``_diag/pages/*`` older than ``--stale-days``, never
touching files modified within the last hour) and stale ``.<name>.gate-tmp/<pid>``
directories whose PID is no longer alive. When ``--reclaim-workspace-target`` is
also explicitly enabled and free space remains below ``--min-free-gb``, safely
prunes the runner workspace's own ``target/`` directory (strictly inside
``<runner_root>/_work``) and stale ``_work/_temp`` entries older than one hour.
Never deletes arbitrary user files, symlinks, or active checkouts outside the
runner root. Fails closed with actionable remediation when free space remains
below ``--min-free-gb``.
"""

from __future__ import annotations

import argparse
import ctypes
import json
import os
import re
import shutil
import stat
import sys
import time
from dataclasses import asdict, dataclass
from pathlib import Path

INPUT_GLOBS: tuple[str, ...] = (
    "scripts/ci/check_runner_disk.py",
    "scripts/ci/test_check_runner_disk.py",
)

GIB = 1024 ** 3
ACTIVE_GRACE_SECONDS = 3600.0
GATE_TMP_DIR_RE = re.compile(r"^\..+\.gate-tmp$")
NUMERIC_PID_RE = re.compile(r"^[1-9][0-9]*$")


@dataclass(frozen=True)
class ReclaimItem:
    path: str
    bytes: int
    category: str
    deleted: bool


def resolve_probe_path(target: Path) -> Path:
    """Return ``target`` or its nearest existing ancestor for disk_usage."""
    probe = target.resolve()
    while not probe.exists() and probe != probe.parent:
        probe = probe.parent
    return probe


def disk_usage_bytes(target: Path) -> tuple[int, int]:
    """Return ``(free_bytes, total_bytes)`` for the filesystem holding ``target``."""
    usage = shutil.disk_usage(resolve_probe_path(target))
    return usage.free, usage.total


def _entry_size_bytes(path: Path) -> int:
    """Size in bytes without following symlinks."""
    try:
        st = path.lstat()
    except OSError:
        return 0
    if stat.S_ISLNK(st.st_mode):
        return 0
    if not stat.S_ISDIR(st.st_mode):
        return st.st_size
    total = 0
    for root, dirs, files in os.walk(path, followlinks=False):
        dirs[:] = [d for d in dirs if not (Path(root) / d).is_symlink()]
        for name in files:
            item = Path(root) / name
            try:
                lst = item.lstat()
            except OSError:
                continue
            if not stat.S_ISLNK(lst.st_mode):
                total += lst.st_size
    return total


def pid_is_alive(pid: int) -> bool:
    """Conservative liveness check: return True if ``pid`` is alive or undecidable."""
    if pid <= 0:
        return True
    if pid == os.getpid():
        return True
    if os.name == "nt":
        PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
        STILL_ACTIVE = 259
        try:
            kernel32 = ctypes.windll.kernel32  # type: ignore[attr-defined]
            handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
            if not handle:
                err = ctypes.GetLastError()
                # ERROR_ACCESS_DENIED (5) means process exists but is protected.
                return err == 5
            try:
                code = ctypes.c_ulong()
                if not kernel32.GetExitCodeProcess(handle, ctypes.byref(code)):
                    return True
                return code.value == STILL_ACTIVE
            finally:
                kernel32.CloseHandle(handle)
        except OSError:
            return True
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    except OSError:
        return True
    return True


def _remove_path_safely(path: Path) -> None:
    """Delete one file or directory tree without following symlinks."""
    st = path.lstat()
    if stat.S_ISLNK(st.st_mode):
        return
    if stat.S_ISDIR(st.st_mode):
        def _handle_readonly(func, failed_path, _exc):
            try:
                target = Path(failed_path)
                if not target.is_symlink():
                    os.chmod(failed_path, stat.S_IWUSR | stat.S_IRUSR | stat.S_IXUSR)
                parent = target.parent
                if parent.exists() and not parent.is_symlink():
                    os.chmod(parent, stat.S_IWUSR | stat.S_IRUSR | stat.S_IXUSR)
                func(failed_path)
            except OSError:
                raise

        shutil.rmtree(path, onerror=_handle_readonly)
    else:
        try:
            path.unlink()
        except PermissionError:
            os.chmod(path, stat.S_IWUSR | stat.S_IRUSR)
            path.unlink()


def _iter_children(directory: Path) -> list[Path]:
    try:
        return sorted(directory.iterdir(), key=lambda p: p.name)
    except OSError:
        return []


def _candidate_gate_tmp_roots(runner_root: Path) -> list[Path]:
    """Locate ``.<name>.gate-tmp`` directories under runner_root and _work/<repo>."""
    roots: list[Path] = []
    search_parents: list[Path] = [runner_root]
    work_dir = runner_root / "_work"
    if work_dir.is_dir() and not work_dir.is_symlink():
        search_parents.append(work_dir)
        for child in _iter_children(work_dir):
            if child.is_dir() and not child.is_symlink() and not GATE_TMP_DIR_RE.match(child.name):
                search_parents.append(child)
    seen: set[Path] = set()
    for parent in search_parents:
        for child in _iter_children(parent):
            if child.is_symlink() or not child.is_dir():
                continue
            if GATE_TMP_DIR_RE.match(child.name):
                resolved = child.resolve()
                if resolved not in seen:
                    seen.add(resolved)
                    roots.append(child)
    return roots


def reclaim_runner_root(
    runner_root: Path,
    *,
    stale_days: float,
    dry_run: bool,
    now: float | None = None,
    is_pid_alive=None,
) -> tuple[list[ReclaimItem], list[str]]:
    """Safely prune stale runner diagnostics and dead-PID gate-tmp directories."""
    if is_pid_alive is None:
        is_pid_alive = pid_is_alive
    now_ts = time.time() if now is None else now
    cutoff_ts = now_ts - max(stale_days * 86400.0, ACTIVE_GRACE_SECONDS)
    active_guard_ts = now_ts - ACTIVE_GRACE_SECONDS

    items: list[ReclaimItem] = []
    skipped: list[str] = []

    if not runner_root.is_dir() or runner_root.is_symlink():
        skipped.append(f"{runner_root}: runner root does not exist or is a symlink")
        return items, skipped

    # 1. Stale runner diagnostics: _diag/Worker_*.log and _diag/pages/*
    diag_dir = runner_root / "_diag"
    if diag_dir.is_dir() and not diag_dir.is_symlink():
        for entry in _iter_children(diag_dir):
            if entry.is_symlink():
                skipped.append(f"{entry}: symlink skipped")
                continue
            if entry.is_file() and entry.name.startswith("Worker_") and entry.name.endswith(".log"):
                try:
                    mtime = entry.lstat().st_mtime
                except OSError:
                    continue
                if mtime > active_guard_ts or mtime > cutoff_ts:
                    skipped.append(f"{entry}: active or within stale window")
                    continue
                size = _entry_size_bytes(entry)
                deleted = False
                if not dry_run:
                    try:
                        _remove_path_safely(entry)
                        deleted = True
                    except OSError as error:
                        skipped.append(f"{entry}: delete failed ({error})")
                        continue
                items.append(ReclaimItem(str(entry), size, "runner-diag-worker-log", deleted))

        pages_dir = diag_dir / "pages"
        if pages_dir.is_dir() and not pages_dir.is_symlink():
            for entry in _iter_children(pages_dir):
                if entry.is_symlink():
                    skipped.append(f"{entry}: symlink skipped")
                    continue
                try:
                    mtime = entry.lstat().st_mtime
                except OSError:
                    continue
                if mtime > active_guard_ts or mtime > cutoff_ts:
                    skipped.append(f"{entry}: active or within stale window")
                    continue
                size = _entry_size_bytes(entry)
                deleted = False
                if not dry_run:
                    try:
                        _remove_path_safely(entry)
                        deleted = True
                    except OSError as error:
                        skipped.append(f"{entry}: delete failed ({error})")
                        continue
                items.append(ReclaimItem(str(entry), size, "runner-diag-page", deleted))

    # 2. Stale .<name>.gate-tmp/<dead-pid> directories
    for gate_tmp in _candidate_gate_tmp_roots(runner_root):
        for entry in _iter_children(gate_tmp):
            if entry.is_symlink() or not entry.is_dir():
                skipped.append(f"{entry}: not a plain directory")
                continue
            if not NUMERIC_PID_RE.fullmatch(entry.name):
                skipped.append(f"{entry}: non-PID entry preserved")
                continue
            pid = int(entry.name)
            if is_pid_alive(pid):
                skipped.append(f"{entry}: owning PID {pid} is still alive")
                continue
            size = _entry_size_bytes(entry)
            deleted = False
            if not dry_run:
                try:
                    _remove_path_safely(entry)
                    deleted = True
                except OSError as error:
                    skipped.append(f"{entry}: delete failed ({error})")
                    continue
            items.append(ReclaimItem(str(entry), size, "stale-gate-tmp", deleted))

    return items, skipped


def reclaim_workspace_target_dir(
    workspace_path: Path,
    runner_root: Path,
    *,
    dry_run: bool,
    now: float | None = None,
) -> tuple[list[ReclaimItem], list[str]]:
    """Safely prune stale ``target/`` inside a runner ``_work`` checkout and old ``_work/_temp`` entries.

    Strict containment guard: refuses to touch ``target/`` unless ``workspace_path``
    resolves strictly underneath ``<runner_root>/_work``. Never follows symlinks
    and protects ``_work/_temp`` entries modified within the active 1-hour grace window.
    """
    now_ts = time.time() if now is None else now
    active_guard_ts = now_ts - ACTIVE_GRACE_SECONDS
    items: list[ReclaimItem] = []
    skipped: list[str] = []

    if not runner_root.is_dir() or runner_root.is_symlink():
        skipped.append(f"{runner_root}: runner root does not exist or is a symlink")
        return items, skipped

    work_dir = runner_root / "_work"
    if not work_dir.is_dir() or work_dir.is_symlink():
        skipped.append(f"{work_dir}: runner _work directory does not exist or is a symlink")
        return items, skipped

    work_resolved = work_dir.resolve()
    workspace_resolved = resolve_probe_path(workspace_path)
    try:
        workspace_resolved.relative_to(work_resolved)
        inside_work = workspace_resolved != work_resolved
    except ValueError:
        inside_work = False

    if not inside_work:
        skipped.append(
            f"{workspace_resolved}: outside runner _work root {work_resolved}; target preserved"
        )
    else:
        target_dir = workspace_resolved / "target"
        if target_dir.is_symlink():
            skipped.append(f"{target_dir}: symlink target skipped")
        elif target_dir.is_dir():
            size = _entry_size_bytes(target_dir)
            deleted = False
            if not dry_run:
                try:
                    _remove_path_safely(target_dir)
                    deleted = True
                except OSError as error:
                    skipped.append(f"{target_dir}: delete failed ({error})")
            if dry_run or deleted:
                items.append(ReclaimItem(str(target_dir), size, "stale-workspace-target", deleted))

    temp_dir = work_dir / "_temp"
    if temp_dir.is_dir() and not temp_dir.is_symlink():
        for entry in _iter_children(temp_dir):
            if entry.is_symlink():
                skipped.append(f"{entry}: symlink skipped")
                continue
            try:
                mtime = entry.lstat().st_mtime
            except OSError:
                continue
            if mtime > active_guard_ts:
                skipped.append(f"{entry}: active _work/_temp entry preserved")
                continue
            size = _entry_size_bytes(entry)
            deleted = False
            if not dry_run:
                try:
                    _remove_path_safely(entry)
                    deleted = True
                except OSError as error:
                    skipped.append(f"{entry}: delete failed ({error})")
                    continue
            items.append(ReclaimItem(str(entry), size, "stale-runner-temp", deleted))

    return items, skipped


def format_size(num_bytes: int) -> str:
    if num_bytes >= GIB:
        return f"{num_bytes / GIB:.2f} GiB"
    mib = 1024 ** 2
    if num_bytes >= mib:
        return f"{num_bytes / mib:.1f} MiB"
    kib = 1024
    if num_bytes >= kib:
        return f"{num_bytes / kib:.1f} KiB"
    return f"{num_bytes} B"


def check_disk(
    *,
    path: Path,
    min_free_gb: float,
    warn_free_gb: float,
    reclaim_root: Path | None,
    stale_days: float,
    dry_run: bool,
    reclaim_workspace_target: bool = False,
    usage_fn=None,
    now: float | None = None,
    is_pid_alive=None,
) -> tuple[int, dict]:
    if usage_fn is None:
        usage_fn = disk_usage_bytes
    if is_pid_alive is None:
        is_pid_alive = pid_is_alive
    effective_warn = max(warn_free_gb, min_free_gb)
    free_before, total_bytes = usage_fn(path)
    free_before_gb = free_before / GIB

    reclaim_attempted = False
    reclaimed_items: list[ReclaimItem] = []
    skipped_items: list[str] = []

    if free_before_gb < min_free_gb and reclaim_root is not None:
        reclaim_attempted = True
        reclaimed_items, skipped_items = reclaim_runner_root(
            reclaim_root,
            stale_days=stale_days,
            dry_run=dry_run,
            now=now,
            is_pid_alive=is_pid_alive,
        )
        if reclaim_workspace_target:
            need_target_reclaim = dry_run
            if not dry_run:
                mid_free, _ = usage_fn(path)
                need_target_reclaim = (mid_free / GIB) < min_free_gb
            if need_target_reclaim:
                target_items, target_skipped = reclaim_workspace_target_dir(
                    path,
                    reclaim_root,
                    dry_run=dry_run,
                    now=now,
                )
                reclaimed_items.extend(target_items)
                skipped_items.extend(target_skipped)

    free_after, total_after = (free_before, total_bytes) if (dry_run or not reclaim_attempted) else usage_fn(path)
    free_after_gb = free_after / GIB
    total_gb = total_after / GIB
    reclaimed_bytes = sum(item.bytes for item in reclaimed_items)

    if free_after_gb < min_free_gb:
        status = "fail"
        exit_code = 1
        remediation = [
            f"Free space on {resolve_probe_path(path)} is {free_after_gb:.1f} GiB (minimum required: {min_free_gb:.1f} GiB, total: {total_gb:.1f} GiB).",
            "Inspect large directories: du -xhd 2 . and du -xhd 2 target/ (or runner _work/).",
            "Run host build-artifact GC preview: python3 scripts/ci/reclaim_build_space.py --dry-run",
            "Prune stale container layers/caches if Docker/Podman is installed: docker system df",
        ]
        if reclaim_root is not None:
            remediation.append(
                f"Safe runner-root reclaim at {reclaim_root} "
                f"{'would reclaim' if dry_run else 'reclaimed'} {format_size(reclaimed_bytes)} "
                f"across {len(reclaimed_items)} item(s)."
            )
    elif free_after_gb < effective_warn:
        status = "warn"
        exit_code = 0
        remediation = [
            f"Free space on {resolve_probe_path(path)} is {free_after_gb:.1f} GiB, below warning watermark {effective_warn:.1f} GiB (minimum: {min_free_gb:.1f} GiB)."
        ]
    else:
        status = "ok"
        exit_code = 0
        remediation = []

    report = {
        "status": status,
        "path": str(resolve_probe_path(path)),
        "free_bytes": free_after,
        "total_bytes": total_after,
        "free_gb": round(free_after_gb, 2),
        "total_gb": round(total_gb, 2),
        "free_before_gb": round(free_before_gb, 2),
        "min_free_gb": min_free_gb,
        "warn_free_gb": effective_warn,
        "dry_run": dry_run,
        "reclaim_runner_root": str(reclaim_root) if reclaim_root is not None else None,
        "reclaim_attempted": reclaim_attempted,
        "reclaimed_bytes": reclaimed_bytes,
        "reclaimed_items": [asdict(item) for item in reclaimed_items],
        "skipped_items": skipped_items,
        "remediation": remediation,
    }
    return exit_code, report


def _render_human(report: dict) -> tuple[str, str]:
    stdout_lines: list[str] = []
    stderr_lines: list[str] = []
    status = report["status"]
    summary = (
        f"runner-disk [{status.upper()}]: {report['free_gb']:.2f} GiB free / "
        f"{report['total_gb']:.2f} GiB total at {report['path']} "
        f"(min {report['min_free_gb']:.1f} GiB, warn {report['warn_free_gb']:.1f} GiB)"
    )
    if report["reclaim_attempted"]:
        verb = "dry-run would reclaim" if report["dry_run"] else "reclaimed"
        summary += (
            f"; {verb} {format_size(report['reclaimed_bytes'])} "
            f"across {len(report['reclaimed_items'])} item(s)"
        )
    if status == "fail":
        stderr_lines.append(f"ERROR: {summary}")
        for item in report["reclaimed_items"]:
            action = "would-delete" if not item["deleted"] else "deleted"
            stderr_lines.append(
                f"  - [{action}] {item['path']} ({format_size(item['bytes'])}, {item['category']})"
            )
        stderr_lines.append("Remediation:")
        for line in report["remediation"]:
            stderr_lines.append(f"  - {line}")
    elif status == "warn":
        stderr_lines.append(f"WARNING: {summary}")
        for line in report["remediation"]:
            stderr_lines.append(f"  - {line}")
    else:
        stdout_lines.append(summary)
        for item in report["reclaimed_items"]:
            action = "would-delete" if not item["deleted"] else "deleted"
            stdout_lines.append(
                f"  - [{action}] {item['path']} ({format_size(item['bytes'])}, {item['category']})"
            )
    return "\n".join(stdout_lines), "\n".join(stderr_lines)


def _run_self_test() -> int:
    import unittest
    import test_check_runner_disk

    suite = unittest.defaultTestLoader.loadTestsFromModule(test_check_runner_disk)
    result = unittest.TextTestRunner(verbosity=1).run(suite)
    return 0 if result.wasSuccessful() else 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="check_runner_disk.py",
        description=__doc__,
        allow_abbrev=False,
    )
    parser.add_argument(
        "--path",
        type=Path,
        default=Path("."),
        help="Target path whose filesystem free space is checked (default: .)",
    )
    parser.add_argument(
        "--min-free-gb",
        type=float,
        default=40.0,
        help="Fail-closed minimum free disk space in GiB (default: 40)",
    )
    parser.add_argument(
        "--warn-free-gb",
        type=float,
        default=60.0,
        help="Warning watermark for free disk space in GiB (default: 60)",
    )
    parser.add_argument(
        "--reclaim-runner-root",
        type=Path,
        default=None,
        help="Optional GitHub Actions runner root eligible for safe stale log/tmp reclaim",
    )
    parser.add_argument(
        "--reclaim-workspace-target",
        action="store_true",
        help="When still below --min-free-gb under --reclaim-runner-root, also prune the runner workspace's stale target/ directory and old _work/_temp entries",
    )
    parser.add_argument(
        "--stale-days",
        type=float,
        default=3.0,
        help="Minimum age in days for runner _diag log pruning (default: 3; active <1h always protected)",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Report reclaimable candidates without deleting any files",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit a structured JSON report to stdout",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run the check_runner_disk unit test suite",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.self_test:
        return _run_self_test()
    if args.min_free_gb < 0 or args.warn_free_gb < 0 or args.stale_days < 0:
        parser.error("--min-free-gb, --warn-free-gb, and --stale-days must be non-negative")

    code, report = check_disk(
        path=args.path,
        min_free_gb=args.min_free_gb,
        warn_free_gb=args.warn_free_gb,
        reclaim_root=args.reclaim_runner_root,
        stale_days=args.stale_days,
        dry_run=args.dry_run,
        reclaim_workspace_target=args.reclaim_workspace_target,
    )
    if args.json:
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        out, err = _render_human(report)
        if out:
            print(out)
        if err:
            print(err, file=sys.stderr)
    return code


if __name__ == "__main__":
    raise SystemExit(main())
