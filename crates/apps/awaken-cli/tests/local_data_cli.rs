//! Black-box CLI end-to-end tests for `awaken data status / archive / restore /
//! prune / migrate-layout / export / import` (ADR-0109).

use std::fs;
use std::path::Path;
use std::process::Command;

fn awaken_bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_awaken"))
}

fn run_awaken(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(awaken_bin())
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .output()
        .expect("spawn awaken CLI")
}

#[test]
fn awaken_data_cli_end_to_end_status_archive_restore_prune_export_import() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let data_dir = root.path().join("data-v2");
    let backup_zip = root.path().join("physical-backup.zip");
    let restored_dir = root.path().join("restored-v2");
    let portable_zip = root.path().join("portable-export.zip");
    let imported_dir = root.path().join("imported-v2");
    fs::create_dir_all(&home).unwrap();

    // 1. Initialize a real fresh Layout v2 installation via `awaken database migrate`.
    let init = run_awaken(
        &home,
        &[
            "database",
            "migrate",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ],
    );
    assert!(
        init.status.success(),
        "database migrate failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    assert!(data_dir.join("layout.toml").is_file());
    assert!(data_dir.join("state").join("control.db").is_file());
    assert!(data_dir.join("state").join("sessions.db").is_file());
    assert!(
        data_dir
            .join("identity")
            .join("platform-workspace-id")
            .is_file()
    );

    // 2. `awaken data status --json`
    let status = run_awaken(
        &home,
        &[
            "data",
            "status",
            "--json",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ],
    );
    assert!(
        status.status.success(),
        "data status failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status_json: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status_json["layout_version"], "v2");

    // 3. Physical backup + restore (`awaken data archive` / `restore`)
    let archive = run_awaken(
        &home,
        &[
            "data",
            "archive",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--output",
            backup_zip.to_str().unwrap(),
        ],
    );
    assert!(
        archive.status.success(),
        "data archive failed: {}",
        String::from_utf8_lossy(&archive.stderr)
    );
    let restore = run_awaken(
        &home,
        &[
            "data",
            "restore",
            "--input",
            backup_zip.to_str().unwrap(),
            "--data-dir",
            restored_dir.to_str().unwrap(),
        ],
    );
    assert!(
        restore.status.success(),
        "data restore failed: {}",
        String::from_utf8_lossy(&restore.stderr)
    );
    assert!(restored_dir.join("state").join("control.db").is_file());

    // 4. `awaken data prune --dry-run --json`
    let prune = run_awaken(
        &home,
        &[
            "data",
            "prune",
            "--dry-run",
            "--json",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ],
    );
    assert!(
        prune.status.success(),
        "data prune failed: {}",
        String::from_utf8_lossy(&prune.stderr)
    );
    let prune_json: serde_json::Value = serde_json::from_slice(&prune.stdout).unwrap();
    assert_eq!(prune_json["sandboxes_touched"], false);

    // 5. Portable logical export + dry-run import + real import (`awaken data export` / `import`)
    let export = run_awaken(
        &home,
        &[
            "data",
            "export",
            "--json",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--output",
            portable_zip.to_str().unwrap(),
        ],
    );
    assert!(
        export.status.success(),
        "data export failed: {}",
        String::from_utf8_lossy(&export.stderr)
    );
    let dry_import = run_awaken(
        &home,
        &[
            "data",
            "import",
            "--dry-run",
            "--json",
            "--input",
            portable_zip.to_str().unwrap(),
            "--data-dir",
            imported_dir.to_str().unwrap(),
        ],
    );
    assert!(
        dry_import.status.success(),
        "data import --dry-run failed: {}",
        String::from_utf8_lossy(&dry_import.stderr)
    );
    assert!(!imported_dir.exists());

    let real_import = run_awaken(
        &home,
        &[
            "data",
            "import",
            "--json",
            "--input",
            portable_zip.to_str().unwrap(),
            "--data-dir",
            imported_dir.to_str().unwrap(),
        ],
    );
    assert!(
        real_import.status.success(),
        "data import failed: {}",
        String::from_utf8_lossy(&real_import.stderr)
    );
    assert!(imported_dir.join("layout.toml").is_file());
    assert_eq!(
        fs::read_to_string(imported_dir.join("identity").join("platform-workspace-id")).unwrap(),
        fs::read_to_string(data_dir.join("identity").join("platform-workspace-id")).unwrap()
    );
}
