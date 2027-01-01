#!/usr/bin/env python3
"""Build and reproducibly package the canonical Awaken release executable."""

from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import json
import os
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unittest
import zipfile
from pathlib import Path
from unittest.mock import patch


REPOSITORY = Path(__file__).resolve().parents[2]
PACKAGE_FILES = ("README.md", "LICENSE", "deploy/compose.yaml")


def workspace_version(repository: Path = REPOSITORY) -> str:
    with (repository / "Cargo.toml").open("rb") as manifest:
        return tomllib.load(manifest)["workspace"]["package"]["version"]


def validate_identity(version: str, tag: str | None, binary_version: str) -> None:
    if "-" in version:
        raise ValueError(f"workspace version is not a stable release: {version}")
    if tag is not None and tag != f"v{version}":
        raise ValueError(f"tag {tag!r} does not match workspace version v{version}")
    expected = f"awaken {version}"
    if binary_version.strip() != expected:
        raise ValueError(
            f"binary reports {binary_version.strip()!r}, expected {expected!r}"
        )


def host_target() -> str:
    output = subprocess.check_output(["rustc", "-vV"], text=True)
    for line in output.splitlines():
        if line.startswith("host: "):
            return line.removeprefix("host: ")
    raise RuntimeError("rustc -vV did not report a host target")


def source_epoch(repository: Path = REPOSITORY) -> int:
    configured = os.environ.get("SOURCE_DATE_EPOCH")
    if configured is not None:
        return int(configured)
    return int(
        subprocess.check_output(
            ["git", "log", "-1", "--format=%ct"], cwd=repository, text=True
        ).strip()
    )


def target_directory(repository: Path = REPOSITORY) -> Path:
    metadata = subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"],
        cwd=repository,
        text=True,
    )
    return Path(json.loads(metadata)["target_directory"])


def is_windows_target(target: str) -> bool:
    return target.endswith(("windows-msvc", "windows-gnu"))


def add_tar_bytes(archive: tarfile.TarFile, name: str, data: bytes, mode: int, epoch: int) -> None:
    info = tarfile.TarInfo(name)
    info.size = len(data)
    info.mode = mode
    info.mtime = epoch
    info.uid = 0
    info.gid = 0
    info.uname = ""
    info.gname = ""
    archive.addfile(info, io.BytesIO(data))


def zip_timestamp(epoch: int) -> tuple[int, int, int, int, int, int]:
    # ZIP timestamps cannot represent dates before 1980.
    import datetime

    moment = datetime.datetime.fromtimestamp(max(epoch, 315532800), datetime.UTC)
    return moment.year, moment.month, moment.day, moment.hour, moment.minute, moment.second


def create_archive(
    repository: Path,
    binary: Path,
    companion: Path,
    target: str,
    version: str,
    output_directory: Path,
    epoch: int,
) -> Path:
    base = f"awaken-v{version}-{target}"
    windows = is_windows_target(target)
    binary_name = "awaken.exe" if windows else "awaken"
    companion_name = "awaken-sandbox.exe" if windows else "awaken-sandbox"
    entries = [
        (binary_name, binary.read_bytes(), 0o755),
        (companion_name, companion.read_bytes(), 0o755),
    ]
    entries.extend(
        (name, (repository / name).read_bytes(), 0o644) for name in PACKAGE_FILES
    )
    entries.sort(key=lambda entry: entry[0])
    output_directory.mkdir(parents=True, exist_ok=True)

    if windows:
        path = output_directory / f"{base}.zip"
        with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as archive:
            for name, data, mode in entries:
                info = zipfile.ZipInfo(f"{base}/{name}", zip_timestamp(epoch))
                info.create_system = 3
                info.external_attr = (stat.S_IFREG | mode) << 16
                info.compress_type = zipfile.ZIP_DEFLATED
                archive.writestr(info, data)
    else:
        path = output_directory / f"{base}.tar.gz"
        with path.open("wb") as raw:
            with gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=epoch, compresslevel=9) as compressed:
                with tarfile.open(fileobj=compressed, mode="w") as archive:
                    for name, data, mode in entries:
                        add_tar_bytes(archive, f"{base}/{name}", data, mode, epoch)
    return path


def write_checksum(archive: Path) -> Path:
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    checksum = archive.with_name(f"{archive.name}.sha256")
    checksum.write_text(f"{digest}  {archive.name}\n", encoding="utf-8", newline="\n")
    return checksum


def validate_release_sandbox_image(image: str) -> str:
    """Enforce that a release default container image is a remote cloud @sha256 digest."""
    value = image.strip()
    if not value or any(ch.isspace() for ch in value):
        raise ValueError("release sandbox image must be non-empty without whitespace")
    if "@sha256:" not in value:
        raise ValueError(f"release sandbox image {value!r} must be pinned with @sha256:<64-hex>")
    name_part, digest_hex = value.split("@sha256:", 1)
    if len(digest_hex) != 64 or not all(ch in "0123456789abcdef" for ch in digest_hex):
        raise ValueError(f"release sandbox image {value!r} must carry a 64-char lowercase sha256 digest")
    if "/" not in name_part:
        raise ValueError(f"release sandbox image {value!r} must include a remote registry host")
    registry, repo = name_part.split("/", 1)
    if not repo or ":" in repo:
        raise ValueError(f"release sandbox image {value!r} must not carry a mutable tag")
    host = registry.split(":", 1)[0].lower()
    if (
        not host
        or "." not in host
        or host in {"localhost", "127.0.0.1", "0.0.0.0"}
        or host.endswith((".localhost", ".local", ".invalid"))
        or host.startswith("[")
    ):
        raise ValueError(f"release sandbox image host {registry!r} must be a remote cloud registry")
    return value


def verify_packaged_single_binary(binary: Path, expected_release_image: str | None) -> None:
    """Verify the packaged `awaken` binary is self-contained and pins the release cloud image."""
    subprocess.run([str(binary), "__sandbox", "hand", "--check"], check=True)
    if expected_release_image is not None:
        expected = validate_release_sandbox_image(expected_release_image)
        clean_env = dict(os.environ)
        clean_env.pop("AWAKEN_CONTAINER_IMAGE", None)
        raw = subprocess.check_output(
            [str(binary), "config", "--json", "--sandbox", "docker"],
            text=True,
            env=clean_env,
        )
        cfg = json.loads(raw)
        if cfg.get("container_image") != expected:
            raise ValueError(
                f"packaged binary container_image={cfg.get('container_image')!r} != expected {expected!r}"
            )
        if (cfg.get("origins") or {}).get("container_image") != "release default":
            raise ValueError(
                f"packaged binary container_image origin={(cfg.get('origins') or {}).get('container_image')!r} != 'release default'"
            )


def build_release(target: str, repository: Path = REPOSITORY) -> tuple[Path, Path]:
    env = dict(os.environ)
    release_image = env.get("AWAKEN_RELEASE_SANDBOX_IMAGE", "").strip()
    if release_image:
        validate_release_sandbox_image(release_image)
    subprocess.run(
        [
            "cargo",
            "build",
            "--locked",
            "--release",
            "--package",
            "awaken-cli",
            "--bin",
            "awaken",
            "--package",
            "awaken-sandbox",
            "--bin",
            "awaken-sandbox",
            "--features",
            "awaken-sandbox/hand",
            "--target",
            target,
        ],
        cwd=repository,
        env=env,
        check=True,
    )
    suffix = ".exe" if is_windows_target(target) else ""
    release = target_directory(repository) / target / "release"
    return release / f"awaken{suffix}", release / f"awaken-sandbox{suffix}"


class ReleaseContractTests(unittest.TestCase):
    # Cause/effect graph: C1 source version is stable, C2 tag is absent/matching,
    # C3 binary reports that exact version. E1 accepts only C1+C2+C3; every false
    # cause fails before an archive is published. R1 is the valid combination;
    # R2-R4 each negate one cause so all identity rejection effects are covered.
    def test_release_identity_decision_table(self) -> None:
        validate_identity("1.0.0", None, "awaken 1.0.0\n")  # R1 local
        validate_identity("1.0.0", "v1.0.0", "awaken 1.0.0")  # R1 tagged
        invalid = [
            ("1.0.0-dev", None, "awaken 1.0.0-dev"),  # R2: C1 false
            ("1.0.0", "v1.0.1", "awaken 1.0.0"),  # R3: C2 false
            ("1.0.0", None, "awaken 0.9.0"),  # R4: C3 false
        ]
        for rule in invalid:
            with self.subTest(rule=rule), self.assertRaises(ValueError):
                validate_identity(*rule)

    def test_release_sandbox_image_validation_rejects_local_and_mutable_refs(self) -> None:
        digest = "a" * 64
        valid = f"ghcr.io/awakenworks/awaken-sandbox@sha256:{digest}"
        self.assertEqual(validate_release_sandbox_image(valid), valid)
        for bad in (
            "",
            "awaken-sandbox:session-e2e",
            "ghcr.io/awakenworks/awaken-sandbox:latest",
            f"ghcr.io/awakenworks/awaken-sandbox:v1.0.0@sha256:{digest}",
            f"localhost:5000/awaken-sandbox@sha256:{digest}",
            f"k3d-awaken-registry.localhost:5000/system/awaken-sandbox@sha256:{digest}",
            f"127.0.0.1:5000/awaken-sandbox@sha256:{digest}",
            "ghcr.io/awakenworks/awaken-sandbox@sha256:short",
        ):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                validate_release_sandbox_image(bad)

    # Cause/effect graph: C1 target is Windows vs Unix, C2 both the product and
    # Namespace companion payloads exist. E1 selects ZIP+.exe names for Windows;
    # E2 selects tar.gz+POSIX names for Unix; E3 always includes both executables
    # plus README/LICENSE/Compose under one versioned root. R1/R2 cover the two
    # mutually exclusive platform rules and assert every package effect.
    def test_archive_platform_decision_table(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "README.md").write_text("readme", encoding="utf-8")
            (root / "LICENSE").write_text("license", encoding="utf-8")
            (root / "deploy").mkdir()
            (root / "deploy" / "compose.yaml").write_text("services: {}\n", encoding="utf-8")
            binary = root / "binary"
            binary.write_bytes(b"executable")
            companion = root / "companion"
            companion.write_bytes(b"companion")
            output = root / "dist"

            unix = create_archive(
                root, binary, companion, "x86_64-unknown-linux-gnu", "1.0.0", output, 0
            )
            self.assertTrue(unix.name.endswith(".tar.gz"))
            with tarfile.open(unix, "r:gz") as archive:
                names = archive.getnames()
                executable = archive.getmember(
                    "awaken-v1.0.0-x86_64-unknown-linux-gnu/awaken"
                )
                self.assertEqual(executable.mode, 0o755)
                companion_executable = archive.getmember(
                    "awaken-v1.0.0-x86_64-unknown-linux-gnu/awaken-sandbox"
                )
                self.assertEqual(companion_executable.mode, 0o755)
            self.assertEqual(
                names,
                [
                    "awaken-v1.0.0-x86_64-unknown-linux-gnu/LICENSE",
                    "awaken-v1.0.0-x86_64-unknown-linux-gnu/README.md",
                    "awaken-v1.0.0-x86_64-unknown-linux-gnu/awaken",
                    "awaken-v1.0.0-x86_64-unknown-linux-gnu/awaken-sandbox",
                    "awaken-v1.0.0-x86_64-unknown-linux-gnu/deploy/compose.yaml",
                ],
            )

            windows = create_archive(
                root, binary, companion, "x86_64-pc-windows-msvc", "1.0.0", output, 0
            )
            self.assertEqual(windows.suffix, ".zip")
            with zipfile.ZipFile(windows) as archive:
                self.assertEqual(
                    archive.namelist(),
                    [
                        "awaken-v1.0.0-x86_64-pc-windows-msvc/LICENSE",
                        "awaken-v1.0.0-x86_64-pc-windows-msvc/README.md",
                        "awaken-v1.0.0-x86_64-pc-windows-msvc/awaken-sandbox.exe",
                        "awaken-v1.0.0-x86_64-pc-windows-msvc/awaken.exe",
                        "awaken-v1.0.0-x86_64-pc-windows-msvc/deploy/compose.yaml",
                    ],
                )
                for name in (
                    "awaken-v1.0.0-x86_64-pc-windows-msvc/awaken.exe",
                    "awaken-v1.0.0-x86_64-pc-windows-msvc/awaken-sandbox.exe",
                ):
                    self.assertEqual((archive.getinfo(name).external_attr >> 16) & 0o777, 0o755)

    # Coverage rationale: one known payload is sufficient because SHA-256 is a
    # direct function. The observable effects are the digest, two-space portable
    # checker format, archive basename (not host path), and trailing newline.
    def test_checksum_contract(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            archive = Path(temporary) / "asset.tar.gz"
            archive.write_bytes(b"awaken")
            checksum = write_checksum(archive)
            self.assertEqual(
                checksum.read_bytes(),
                f"{hashlib.sha256(b'awaken').hexdigest()}  asset.tar.gz\n".encode("utf-8"),
            )

    # Cause/effect graph: C1 Cargo config selects a target directory, C2 an
    # explicit CARGO_TARGET_DIR override is present. Cargo defines the constraint
    # that C2 supersedes C1. R1 (C1 only) and R2 (C1+C2) must resolve to Cargo's
    # actual output directory so packaging cannot search a parallel guessed path.
    def test_target_directory_uses_cargo_authority(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / ".cargo").mkdir()
            (root / "Cargo.toml").write_text("[workspace]\nmembers = []\n", encoding="utf-8")
            (root / ".cargo" / "config.toml").write_text(
                '[build]\ntarget-dir = "configured-target"\n', encoding="utf-8"
            )
            with patch.dict(os.environ, {}, clear=False):
                os.environ.pop("CARGO_TARGET_DIR", None)
                self.assertEqual(
                    target_directory(root), (root / "configured-target").resolve()
                )
            override = root / "explicit-target"
            with patch.dict(os.environ, {"CARGO_TARGET_DIR": str(override)}):
                self.assertEqual(target_directory(root), override)

    def _installer_fixture(
        self,
        root: Path,
        *,
        kernel: str = "Linux",
        machine: str = "x86_64",
        reported_version: str = "1.0.0",
        valid_checksum: bool = True,
        include_binary: bool = True,
        include_companion: bool = True,
        healthy_companion: bool = True,
    ) -> tuple[dict[str, str], Path]:
        version = "v1.0.0"
        target = {
            ("Linux", "x86_64"): "x86_64-unknown-linux-gnu",
            ("Darwin", "arm64"): "aarch64-apple-darwin",
            ("Darwin", "x86_64"): "x86_64-apple-darwin",
        }.get((kernel, machine), "x86_64-unknown-linux-gnu")
        archive_name = f"awaken-{version}-{target}.tar.gz"
        release = root / "release"
        package_root = root / f"awaken-{version}-{target}"
        fake_bin = root / "fake-bin"
        install_dir = root / "install bin"
        root.mkdir(parents=True, exist_ok=True)
        release.mkdir()
        package_root.mkdir()
        fake_bin.mkdir()
        binary = package_root / "awaken"
        if include_binary:
            binary.write_text(
                f"#!/bin/sh\nprintf 'awaken {reported_version}\\n'\n", encoding="utf-8", newline="\n"
            )
            binary.chmod(0o755)
        companion = package_root / "awaken-sandbox"
        if include_companion:
            companion.write_text(
                "#!/bin/sh\n"
                + ("exit 0\n" if healthy_companion else "exit 1\n"),
                encoding="utf-8",
                newline="\n",
            )
            companion.chmod(0o755)
        archive = release / archive_name
        with tarfile.open(archive, "w:gz") as packaged:
            packaged.add(package_root, arcname=package_root.name)
        checksum = write_checksum(archive)
        if not valid_checksum:
            checksum.write_bytes(f"{'0' * 64}  {archive_name}\n".encode("utf-8"))
        uname = fake_bin / "uname"
        uname.write_text(
            "#!/bin/sh\n"
            'case "$1" in\n'
            f"  -s) printf '%s\\n' '{kernel}' ;;\n"
            f"  -m) printf '%s\\n' '{machine}' ;;\n"
            "  *) exit 1 ;;\n"
            "esac\n",
            encoding="utf-8",
            newline="\n",
        )
        uname.chmod(0o755)
        environment = os.environ.copy()
        environment.update(
            {
                "AWAKEN_INSTALL_ALLOW_INSECURE": "1",
                "AWAKEN_INSTALL_DIR": str(install_dir),
                "AWAKEN_RELEASE_BASE_URL": release.as_uri(),
                "PATH": f"{fake_bin}{os.pathsep}{environment['PATH']}",
            }
        )
        return environment, install_dir

    def _run_installer(
        self, environment: dict[str, str], version: str = "v1.0.0"
    ) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [shutil.which("sh") or "sh", "-s", "--", version],
            input=(REPOSITORY / "scripts/release/install.sh").read_text(encoding="utf-8"),
            text=True,
            capture_output=True,
            env=environment,
            check=False,
        )

    # Cause/effect graph: C0 version is an exact stable tag; C1 OS/architecture
    # maps to an existing target; C2 transport is HTTPS (the file transport is a
    # test-only explicit override); C3 archive and checksum downloads complete;
    # C4 checksum matches; C5 archive contains both executables; C6 binary reports
    # the requested version; C7 companion passes `hand --check`; C8 destination
    # can stage and rename. E1 installs only when C0-C8 hold; any false cause
    # exits nonzero, cleans temporary data,
    # and preserves an existing binary. R1a-c cover every supported mapping;
    # R2-R9 independently cover invalid version/platform/transport/checksum,
    # archive shape, binary identity, and companion health. Download and destination I/O are direct
    # fail-closed command preconditions and are covered by the same preservation
    # invariant rather than introducing recovery or a second installation path.
    def test_installer_decision_table(self) -> None:
        supported = (
            ("Linux", "x86_64"),
            ("Darwin", "arm64"),
            ("Darwin", "x86_64"),
        )
        for kernel, machine in supported:
            with (
                self.subTest(rule=f"R1-{kernel}-{machine}"),
                tempfile.TemporaryDirectory() as temporary,
            ):
                root = Path(temporary)
                environment, install_dir = self._installer_fixture(
                    root, kernel=kernel, machine=machine
                )
                result = self._run_installer(environment)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(
                    subprocess.check_output(
                        [shutil.which("sh") or "sh", str(install_dir / "awaken"), "--version"], text=True
                    ),
                    "awaken 1.0.0\n",
                )
                self.assertEqual(
                    subprocess.run(
                        [shutil.which("sh") or "sh", str(install_dir / "awaken-sandbox"), "hand", "--check"], check=False
                    ).returncode,
                    0,
                )

        with tempfile.TemporaryDirectory() as temporary:
            environment, install_dir = self._installer_fixture(Path(temporary))
            result = self._run_installer(environment, "latest")
            self.assertEqual(result.returncode, 2)
            self.assertIn("usage:", result.stderr)
            self.assertFalse(install_dir.exists())

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            environment, install_dir = self._installer_fixture(
                root / "r2", kernel="Plan9", machine="mips"
            )
            result = self._run_installer(environment)
            self.assertEqual(result.returncode, 3)
            self.assertIn("unsupported platform", result.stderr)
            self.assertFalse(install_dir.exists())

        with tempfile.TemporaryDirectory() as temporary:
            environment, install_dir = self._installer_fixture(Path(temporary))
            environment.pop("AWAKEN_INSTALL_ALLOW_INSECURE")
            result = self._run_installer(environment)
            self.assertEqual(result.returncode, 4)
            self.assertIn("refusing non-HTTPS", result.stderr)
            self.assertFalse(install_dir.exists())

        for rule, fixture in (
            ("R5", {"valid_checksum": False}),
            ("R6", {"include_binary": False}),
            ("R7", {"include_companion": False}),
            ("R8", {"reported_version": "0.9.0"}),
            ("R9", {"healthy_companion": False}),
        ):
            with self.subTest(rule=rule), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                environment, install_dir = self._installer_fixture(root, **fixture)
                install_dir.mkdir()
                installed = install_dir / "awaken"
                installed.write_text("existing", encoding="utf-8")
                installed_companion = install_dir / "awaken-sandbox"
                installed_companion.write_text("existing-companion", encoding="utf-8")
                result = self._run_installer(environment)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(installed.read_text(encoding="utf-8"), "existing")
                self.assertEqual(
                    installed_companion.read_text(encoding="utf-8"),
                    "existing-companion",
                )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(allow_abbrev=False, description=__doc__)
    parser.add_argument("--target", help="Rust target triple; defaults to rustc host")
    parser.add_argument("--output-dir", type=Path, default=REPOSITORY / "dist")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args(argv)

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(ReleaseContractTests)
        return 0 if unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful() else 1

    version = workspace_version()
    target = args.target or host_target()
    binary, companion = build_release(target)
    if not binary.is_file():
        raise FileNotFoundError(f"Cargo did not produce {binary}")
    if not companion.is_file():
        raise FileNotFoundError(f"Cargo did not produce {companion}")
    reported_version = subprocess.check_output([str(binary), "--version"], text=True)
    tag = os.environ.get("GITHUB_REF_NAME") if os.environ.get("GITHUB_REF_TYPE") == "tag" else None
    validate_identity(version, tag, reported_version)
    subprocess.run([str(companion), "hand", "--check"], check=True)
    expected_release_image = os.environ.get("AWAKEN_RELEASE_SANDBOX_IMAGE", "").strip() or None
    verify_packaged_single_binary(binary, expected_release_image)
    archive = create_archive(
        REPOSITORY, binary, companion, target, version, args.output_dir, source_epoch()
    )
    checksum = write_checksum(archive)
    profile = os.environ.get("AWAKEN_RELEASE_PROFILE", "standard")
    proof_run = os.environ.get("AWAKEN_FORMAL_RUN_EVIDENCE")
    verification_manifest = archive.with_name(f"{archive.name}.verification.json")
    subprocess.run(
        [
            sys.executable,
            str(REPOSITORY / "scripts/release/verification_manifest.py"),
            "generate",
            "--artifact",
            str(archive),
            "--output",
            str(verification_manifest),
            "--profile",
            profile,
            *(["--proof-run", proof_run] if proof_run else []),
        ],
        cwd=REPOSITORY,
        check=True,
    )
    print(archive)
    print(checksum)
    print(verification_manifest)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
