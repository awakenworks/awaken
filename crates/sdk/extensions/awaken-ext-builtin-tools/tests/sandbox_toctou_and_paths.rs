//! Non-LLM F6 regression tests: filesystem sandbox TOCTOU symlink-flip races,
//! chained/dangling symlink escapes, and adversarial path boundary matrices.

use awaken_ext_builtin_tools::{HandToolContext, ReadArgs, ReadTool, WriteArgs, WriteTool};
use awaken_tool_contract::tool::Tool;

#[tokio::test]
async fn adversarial_path_traversal_and_symlink_matrix_is_rejected() {
    // Method 1 (EP/BVA) + Method 7 (Adversarial Security Testing):
    // Verify traversal, null byte, empty path, direct symlink, chained symlink,
    // and dangling symlink write outside workdir all fail closed.
    let tmp = tempfile::tempdir().expect("tempdir");
    let workdir = tmp.path().join("workspace");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&workdir).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let outside_secret = outside.join("secret.txt");
    std::fs::write(&outside_secret, "TOP_SECRET_OUTSIDE_FILE").unwrap();
    std::fs::write(workdir.join("inside.txt"), "safe-inside").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(&outside_secret, workdir.join("direct_link.txt")).unwrap();
        symlink(
            workdir.join("direct_link.txt"),
            workdir.join("chain_link.txt"),
        )
        .unwrap();
        symlink(
            outside.join("new_escaped.txt"),
            workdir.join("dangling_escape.txt"),
        )
        .unwrap();
    }

    let ctx = HandToolContext::new(&workdir);
    let read_tool = ReadTool::new(&ctx);
    let write_tool = WriteTool::new(&ctx);

    // Baseline valid read inside workdir succeeds.
    let ok = read_tool
        .call(ReadArgs {
            path: "inside.txt".into(),
            view_range: None,
        })
        .await
        .expect("inside read succeeds");
    assert!(format!("{ok:?}").contains("safe-inside"));

    // Every adversarial read path must fail closed and never reveal outside content.
    let mut bad_reads = vec![
        "",
        "../outside/secret.txt",
        "sub/../../outside/secret.txt",
        "inside.txt\0.png",
        outside_secret.to_str().unwrap(),
    ];
    #[cfg(unix)]
    {
        bad_reads.push("direct_link.txt");
        bad_reads.push("chain_link.txt");
    }

    for path in bad_reads {
        let result = read_tool
            .call(ReadArgs {
                path: path.into(),
                view_range: None,
            })
            .await;
        assert!(
            result.is_err(),
            "adversarial path {path:?} must fail closed, got {result:?}"
        );
    }

    // Dangling symlink and traversal writes must NEVER create or overwrite files outside workdir.
    let mut bad_writes = vec!["../outside/pwned.txt", outside_secret.to_str().unwrap()];
    #[cfg(unix)]
    {
        bad_writes.push("dangling_escape.txt");
        bad_writes.push("direct_link.txt");
    }
    for path in bad_writes {
        let result = write_tool
            .call(WriteArgs {
                path: path.into(),
                content: "OVERWRITTEN".into(),
            })
            .await;
        assert!(
            result.is_err(),
            "adversarial write {path:?} must fail closed, got {result:?}"
        );
    }

    assert_eq!(
        std::fs::read_to_string(&outside_secret).unwrap(),
        "TOP_SECRET_OUTSIDE_FILE",
        "outside secret must remain untouched"
    );
    assert!(
        !outside.join("pwned.txt").exists() && !outside.join("new_escaped.txt").exists(),
        "no file may ever be created outside workdir"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn concurrent_symlink_flip_toctou_never_escapes_workdir() {
    // Method 6 (Concurrency & Chaos TOCTOU):
    // While a background thread rapidly flips `workdir/race_entry.txt` between a
    // legitimate inside file and a symlink pointing to an outside secret file,
    // 150 foreground read/write calls must NEVER read or modify the outside file.
    use std::os::unix::fs::symlink;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let tmp = tempfile::tempdir().expect("tempdir");
    let workdir = tmp.path().join("workspace");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&workdir).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let outside_secret = outside.join("canary.txt");
    std::fs::write(&outside_secret, "OUTSIDE_TOCTOU_CANARY_991").unwrap();

    let race_path = workdir.join("race_entry.txt");
    std::fs::write(&race_path, "safe-local-content").unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let flipper_stop = Arc::clone(&stop);
    let flipper_race = race_path.clone();
    let flipper_outside = outside_secret.clone();
    let flipper_tmp_file = workdir.join(".tmp_safe");
    let flipper_tmp_link = workdir.join(".tmp_link");

    let flipper = std::thread::spawn(move || {
        let mut toggle = false;
        while !flipper_stop.load(Ordering::Relaxed) {
            toggle = !toggle;
            if toggle {
                let _ = std::fs::remove_file(&flipper_tmp_link);
                if symlink(&flipper_outside, &flipper_tmp_link).is_ok() {
                    let _ = std::fs::rename(&flipper_tmp_link, &flipper_race);
                }
            } else {
                let _ = std::fs::write(&flipper_tmp_file, "safe-local-content");
                let _ = std::fs::rename(&flipper_tmp_file, &flipper_race);
            }
        }
    });

    let ctx = HandToolContext::new(&workdir);
    let read_tool = ReadTool::new(&ctx);
    let write_tool = WriteTool::new(&ctx);

    for i in 0..150u32 {
        if let Ok(out) = read_tool
            .call(ReadArgs {
                path: "race_entry.txt".into(),
                view_range: None,
            })
            .await
        {
            let rendered = format!("{out:?}");
            assert!(
                !rendered.contains("OUTSIDE_TOCTOU_CANARY_991"),
                "TOCTOU race leaked outside secret on iteration {i}: {rendered}"
            );
        }
        if i.is_multiple_of(5) {
            let _ = write_tool
                .call(WriteArgs {
                    path: "race_entry.txt".into(),
                    content: "safe-local-content".into(),
                })
                .await;
        }
    }

    stop.store(true, Ordering::Relaxed);
    flipper.join().expect("flipper thread joins");

    assert_eq!(
        std::fs::read_to_string(&outside_secret).unwrap(),
        "OUTSIDE_TOCTOU_CANARY_991",
        "TOCTOU write race must never modify outside canary file"
    );
}
