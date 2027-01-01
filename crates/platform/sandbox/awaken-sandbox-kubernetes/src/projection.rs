//! One effect-fenced completion marker for initial Kubernetes input projection.

use super::{K8sRuntime, backend};
use awaken_container_contract::RuntimeError;
use awaken_provisioning_contract::SandboxEffectFence;
use kube::api::AttachParams;
use tokio::io::AsyncReadExt as _;

/// The isolated sidecar that copies managed input Files into the shared volume.
pub(super) const PROJECTOR: &str = "input-projector";
pub(super) const PROJECTION_VOLUME: &str = "projection-ready";
pub(super) const PROJECTION_ROOT: &str = "/run/awaken-projection";
pub(super) const PROJECTION_FENCE_ENV: &str = "AWAKEN_PROJECTION_FENCE";
pub(super) const PROJECTOR_UID_ENV: &str = "AWAKEN_PROJECTOR_POD_UID";
const PROJECTION_MARKER: &str = "/run/awaken-projection/complete";
/// Distinct non-zero exit code emitted when a delayed or abandoned Sandbox Pod
/// never receives its initial projection completion marker within the bounded
/// gate budget. Allows `restartPolicy: Never` Pods to transition cleanly to
/// `Failed` and release node Pod slots/CPU instead of spinning forever.
pub(super) const PROJECTION_GATE_EXIT_TIMEOUT: u8 = 72;
/// Fast initial polling iterations (`50 * 0.1s = 5s`) preserving sub-100ms
/// wake latency for normal boots before backing off to 1s polls.
pub(super) const PROJECTION_GATE_FAST_POLLS: usize = 50;
/// Total monotonic poll iterations (`50 * 0.1s + 295 * 1s = 300s`), immune to
/// wall-clock jumps (`TimeChaos`) while bounding abandoned Sandbox lifetime.
pub(super) const PROJECTION_GATE_MAX_POLLS: usize = 345;
/// Sidecar projector wait budget (`315s = agent 300s + 15s grace`) so
/// `input-projector` and `memory-projector` also exit on abandoned Pods and
/// never pin a terminated `agent` Pod in `Running`.
pub(super) const PROJECTOR_KEEPALIVE_TIMEOUT_SECS: usize = 315;

pub(super) fn projection_fence_value(effect_fence: &SandboxEffectFence) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"awaken-k8s-projection-fence/v1\0");
    for value in [
        effect_fence.operation_id(),
        effect_fence.owner(),
        effect_fence.runtime_incarnation(),
    ] {
        hasher.update(&(value.len() as u64).to_be_bytes());
        hasher.update(value.as_bytes());
    }
    hasher.update(&effect_fence.epoch().to_be_bytes());
    hasher.finalize().to_hex().to_string()
}

/// Canonical in-image Sandbox executable whose official OCI image guarantees
/// `/usr/bin/tini` alongside the binary.
pub(super) const CANONICAL_SANDBOX_BIN: &str = "/usr/local/bin/awaken-sandbox";
/// Canonical PID-1 reaper baked into the official Sandbox image.
pub(super) const TINI_BIN: &str = "/usr/bin/tini";
/// Exact `tini` prefix restoring the image ENTRYPOINT PID-1 reaper whenever
/// Kubernetes overrides `spec.containers[0].command`.
pub(super) const TINI_PREFIX: [&str; 2] = [TINI_BIN, "--"];

/// Single predicate deciding whether `command` invokes the canonical Sandbox
/// executable (whose image guarantees `/usr/bin/tini`). Shared across fenced
/// (`gated_agent_command`) and unfenced (`unfenced_agent_command`) projections
/// so the two paths can never diverge.
pub(super) fn uses_canonical_sandbox_bin(command: &[String]) -> bool {
    command
        .first()
        .is_some_and(|program| program == CANONICAL_SANDBOX_BIN)
}

fn agent_launch_tail(command: &[String]) -> &'static str {
    // The official Sandbox image already carries tini, but Kubernetes replaces
    // its ENTRYPOINT with this projection gate. Restore the same PID-1 reaper
    // for the canonical Sandbox role after the fence opens. Arbitrary fixture
    // commands retain their declared executable and need no image capability.
    if uses_canonical_sandbox_bin(command) {
        "exec /usr/bin/tini -- \"$@\""
    } else {
        "exec \"$@\""
    }
}

/// Unfenced Kubernetes `agent` command (ephemeral/unattached Pods such as ACP
/// capability probes, restored Pods, and direct `pod_for_plan`). Restores
/// `["/usr/bin/tini", "--", ...]` for the canonical Sandbox executable so
/// Kubernetes `spec.containers[0].command` never strips the image `ENTRYPOINT`
/// and promotes `awaken-sandbox` to PID 1. Arbitrary fixture commands stay
/// byte-for-byte unchanged, matching [`agent_launch_tail`].
pub(super) fn unfenced_agent_command(command: &[String]) -> Vec<String> {
    if uses_canonical_sandbox_bin(command) {
        let mut wrapped = Vec::with_capacity(TINI_PREFIX.len() + command.len());
        wrapped.extend(TINI_PREFIX.into_iter().map(String::from));
        wrapped.extend(command.iter().cloned());
        wrapped
    } else {
        command.to_vec()
    }
}

/// Single source of truth for the Kubernetes `agent` container `command` across
/// both effect-fenced and unfenced Pod projections.
pub(super) fn agent_command(
    command: &[String],
    effect_fence: Option<&SandboxEffectFence>,
) -> Vec<String> {
    match effect_fence {
        Some(effect_fence) => gated_agent_command(command, effect_fence),
        None => unfenced_agent_command(command),
    }
}

pub(super) fn legacy_gated_agent_script(command: &[String]) -> String {
    let launch = agent_launch_tail(command);
    format!(
        "expected=$1; marker={PROJECTION_MARKER}; while [ \"$(cat -- \"$marker\" 2>/dev/null || :)\" != \"$expected\" ]; do sleep 0.1; done; shift; {launch}"
    )
}

#[cfg(test)]
pub(super) fn legacy_gated_agent_command(
    command: &[String],
    effect_fence: &SandboxEffectFence,
) -> Vec<String> {
    let mut gated = vec![
        "/bin/sh".into(),
        "-ec".into(),
        legacy_gated_agent_script(command),
        "awaken-projection-gate".into(),
        projection_fence_value(effect_fence),
    ];
    gated.extend(command.iter().cloned());
    gated
}

pub(super) fn gated_agent_command_with_budget(
    command: &[String],
    effect_fence: &SandboxEffectFence,
    fast_polls: usize,
    max_polls: usize,
) -> Vec<String> {
    let launch = agent_launch_tail(command);
    let mut gated = vec![
        "/bin/sh".into(),
        "-ec".into(),
        format!(
            "pid=''; trap 'if [ -n \"$pid\" ]; then kill \"$pid\" 2>/dev/null || :; wait \"$pid\" 2>/dev/null || :; fi; exit 0' TERM INT; expected=$1; marker={PROJECTION_MARKER}; i=0; while [ \"$(cat -- \"$marker\" 2>/dev/null || :)\" != \"$expected\" ]; do if [ \"$i\" -ge {max_polls} ]; then echo \"awaken-projection-gate: timed out waiting for projection marker\" >&2; exit {PROJECTION_GATE_EXIT_TIMEOUT}; fi; if [ \"$i\" -lt {fast_polls} ]; then sleep 0.1; else sleep 1 & pid=$!; wait \"$pid\"; pid=''; fi; i=$((i + 1)); done; trap - TERM INT; shift; {launch}"
        ),
        "awaken-projection-gate".into(),
        projection_fence_value(effect_fence),
    ];
    gated.extend(command.iter().cloned());
    gated
}

pub(super) fn gated_agent_command(
    command: &[String],
    effect_fence: &SandboxEffectFence,
) -> Vec<String> {
    gated_agent_command_with_budget(
        command,
        effect_fence,
        PROJECTION_GATE_FAST_POLLS,
        PROJECTION_GATE_MAX_POLLS,
    )
}

pub(super) fn projector_keepalive_command_with_timeout(
    effect_fence: &SandboxEffectFence,
    timeout_secs: usize,
) -> Vec<String> {
    vec![
        "/bin/sh".into(),
        "-ec".into(),
        format!(
            "pid=''; trap 'if [ -n \"$pid\" ]; then kill \"$pid\" 2>/dev/null || :; wait \"$pid\" 2>/dev/null || :; fi; exit 0' TERM INT; expected=$1; marker={PROJECTION_MARKER}; i=0; while [ \"$(cat -- \"$marker\" 2>/dev/null || :)\" != \"$expected\" ]; do if [ \"$i\" -ge {timeout_secs} ]; then echo \"awaken-projector: timed out waiting for projection marker\" >&2; exit {PROJECTION_GATE_EXIT_TIMEOUT}; fi; sleep 1 & pid=$!; wait \"$pid\"; pid=''; i=$((i + 1)); done; while :; do sleep 3600 & pid=$!; wait \"$pid\"; pid=''; done"
        ),
        "awaken-projector-keepalive".into(),
        projection_fence_value(effect_fence),
    ]
}

pub(super) fn projector_keepalive_command(effect_fence: &SandboxEffectFence) -> Vec<String> {
    projector_keepalive_command_with_timeout(effect_fence, PROJECTOR_KEEPALIVE_TIMEOUT_SECS)
}

async fn marker_command(
    runtime: &K8sRuntime,
    container_id: &str,
    effect_fence: &SandboxEffectFence,
    script: &str,
) -> Result<Vec<u8>, RuntimeError> {
    runtime.validate_effect_fence(effect_fence)?;
    let expected = projection_fence_value(effect_fence);
    let argv = vec![
        "/bin/sh".into(),
        "-ec".into(),
        script.into(),
        "awaken-projection-marker".into(),
        expected,
        PROJECTION_MARKER.into(),
    ];
    let mut attached = runtime
        .pods()
        .exec(
            container_id,
            argv,
            &AttachParams::default()
                .container(PROJECTOR)
                .stdout(true)
                .stderr(false),
        )
        .await
        .map_err(backend)?;
    let mut stdout = attached
        .stdout()
        .ok_or_else(|| backend("k8s projection marker command has no stdout"))?;
    let status = attached
        .take_status()
        .ok_or_else(|| backend("k8s projection marker command has no completion status"))?;
    let mut bytes = Vec::new();
    let (read, status) = tokio::join!(stdout.read_to_end(&mut bytes), status);
    read.map_err(backend)?;
    if status.as_ref().and_then(|status| status.status.as_deref()) != Some("Success") {
        return Err(backend(
            "k8s projection marker command failed its effect fence",
        ));
    }
    Ok(bytes)
}

pub(super) async fn projection_complete(
    runtime: &K8sRuntime,
    container_id: &str,
    effect_fence: &SandboxEffectFence,
) -> Result<bool, RuntimeError> {
    let expected = projection_fence_value(effect_fence);
    let observed = marker_command(
        runtime,
        container_id,
        effect_fence,
        "expected=$1; marker=$2; [ \"$AWAKEN_PROJECTION_FENCE\" = \"$expected\" ]; if [ -e \"$marker\" ]; then [ -f \"$marker\" ] || exit 71; cat -- \"$marker\"; fi",
    )
    .await?;
    if observed.is_empty() {
        return Ok(false);
    }
    if observed == expected.as_bytes() {
        return Ok(true);
    }
    Err(backend(
        "k8s projection completion marker belongs to a different effect",
    ))
}

pub(super) async fn mark_projection_complete(
    runtime: &K8sRuntime,
    container_id: &str,
    effect_fence: &SandboxEffectFence,
) -> Result<(), RuntimeError> {
    marker_command(
        runtime,
        container_id,
        effect_fence,
        "expected=$1; marker=$2; [ \"$AWAKEN_PROJECTION_FENCE\" = \"$expected\" ]; tmp=\"$marker.tmp.$$\"; umask 077; printf %s \"$expected\" > \"$tmp\"; mv -f -- \"$tmp\" \"$marker\"",
    )
    .await
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fence(
        operation: &str,
        owner: &str,
        runtime: &str,
        epoch: u64,
        expiry: u64,
    ) -> SandboxEffectFence {
        SandboxEffectFence::new(operation, owner, runtime, epoch, expiry).unwrap()
    }

    #[test]
    fn projection_fence_and_agent_gate_decision_table_is_total() {
        /* Projection-gate cause/effect table. Causes: C1 exact operation/owner/
         * runtime/epoch; C2 lease expiry is renewed without changing that physical
         * effect; C3 any immutable effect coordinate differs. Effects: E1 C1 binds
         * the projector environment, marker, and Agent gate to one value; E2 C2
         * preserves that value so response-loss replay cannot clear Memory twice;
         * E3 C3 produces a distinct value and the projector fails before mutation.
         */
        let original = fence("operation-1", "owner-1", "runtime-1", 7, 100);
        let renewed = fence("operation-1", "owner-1", "runtime-1", 7, 200);
        let expected = projection_fence_value(&original);
        assert_eq!(projection_fence_value(&renewed), expected, "E2");

        for foreign in [
            fence("operation-2", "owner-1", "runtime-1", 7, 100),
            fence("operation-1", "owner-2", "runtime-1", 7, 100),
            fence("operation-1", "owner-1", "runtime-2", 7, 100),
            fence("operation-1", "owner-1", "runtime-1", 8, 100),
        ] {
            assert_ne!(projection_fence_value(&foreign), expected, "E3");
        }

        // C4 the official Sandbox role would otherwise replace its image
        // ENTRYPOINT and become PID 1; E4 the gate restores that image's tini
        // before starting the unchanged command. C5 an arbitrary fixture image
        // has no tini contract; E5 it retains its declared executable.
        let command = vec!["/usr/local/bin/awaken-sandbox".into(), "hand".into()];
        let gated = gated_agent_command(&command, &original);
        assert_eq!(gated[0..2], ["/bin/sh", "-ec"], "E1");
        assert_eq!(gated[4], expected, "E1");
        assert_eq!(gated[5..], command, "E1");
        assert!(gated[2].contains("exec /usr/bin/tini -- \"$@\""), "E4");

        let fixture = vec!["sh".into(), "-c".into(), "sleep 1".into()];
        let fixture_gate = gated_agent_command(&fixture, &original);
        assert!(fixture_gate[2].ends_with("shift; exec \"$@\""), "E5");
        assert_eq!(fixture_gate[5..], fixture, "E5");
        assert!(
            fixture_gate[2].contains(&format!("exit {PROJECTION_GATE_EXIT_TIMEOUT}")),
            "bounded projection gate must fail closed with exit {PROJECTION_GATE_EXIT_TIMEOUT}"
        );

        let proj_cmd = projector_keepalive_command(&original);
        assert_eq!(proj_cmd[0..2], ["/bin/sh", "-ec"]);
        assert_eq!(proj_cmd[3], "awaken-projector-keepalive");
        assert_eq!(proj_cmd[4], expected);
        assert!(proj_cmd[2].contains(&format!("exit {PROJECTION_GATE_EXIT_TIMEOUT}")));
    }

    #[test]
    fn projection_gate_and_projector_shell_scripts_execute_and_timeout_fail_closed() {
        // Real /bin/sh execution proof (BVA + equivalence partitioning):
        //   P1: marker absent -> agent gate AND projector keepalive BOTH exit 72 within budget
        //   P2: marker contains foreign fence -> BOTH reject and exit 72
        //   P3: marker contains exact expected fence -> agent executes target command (rc=0)
        //       and projector enters keepalive and exits 0 on SIGTERM.
        let original = fence("op-exec-1", "owner-exec", "runtime-exec", 9, 500);
        let expected = projection_fence_value(&original);
        let foreign =
            projection_fence_value(&fence("op-other", "owner-exec", "runtime-exec", 9, 500));

        let tmp = tempfile::tempdir().expect("tempdir");
        let marker_path = tmp.path().join("complete");
        let marker_str = marker_path.to_str().expect("utf8 path");

        // Helper rewriting PROJECTION_MARKER to our isolated temp file path
        let rewrite_marker = |mut argv: Vec<String>| -> Vec<String> {
            argv[2] = argv[2].replace(PROJECTION_MARKER, marker_str);
            argv
        };

        // P1: marker missing -> bounded timeout -> exit 72
        let agent_cmd = rewrite_marker(gated_agent_command_with_budget(
            &["sh".into(), "-c".into(), "echo SHOULD_NOT_RUN".into()],
            &original,
            2,
            2,
        ));
        let out = std::process::Command::new(&agent_cmd[0])
            .args(&agent_cmd[1..])
            .output()
            .expect("run agent gate timeout");
        assert_eq!(
            out.status.code(),
            Some(i32::from(PROJECTION_GATE_EXIT_TIMEOUT)),
            "missing marker must exit 72: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "target command must never run on timeout"
        );

        let proj_cmd = rewrite_marker(projector_keepalive_command_with_timeout(&original, 1));
        let out = std::process::Command::new(&proj_cmd[0])
            .args(&proj_cmd[1..])
            .output()
            .expect("run projector timeout");
        assert_eq!(
            out.status.code(),
            Some(i32::from(PROJECTION_GATE_EXIT_TIMEOUT)),
            "projector without marker must exit 72: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );

        // P2: marker contains foreign fence -> reject and exit 72
        std::fs::write(&marker_path, &foreign).expect("write foreign fence");
        let out = std::process::Command::new(&agent_cmd[0])
            .args(&agent_cmd[1..])
            .output()
            .expect("run agent gate foreign fence");
        assert_eq!(
            out.status.code(),
            Some(i32::from(PROJECTION_GATE_EXIT_TIMEOUT))
        );
        assert!(out.stdout.is_empty());

        // P3: marker contains exact expected fence -> agent launches target command immediately
        std::fs::write(&marker_path, &expected).expect("write expected fence");
        let agent_ok = rewrite_marker(gated_agent_command_with_budget(
            &["sh".into(), "-c".into(), "printf GATE_OPENED".into()],
            &original,
            5,
            10,
        ));
        let out = std::process::Command::new(&agent_ok[0])
            .args(&agent_ok[1..])
            .output()
            .expect("run agent gate happy path");
        assert!(
            out.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "GATE_OPENED");
    }

    #[test]
    fn projection_gate_constants_and_budget_invariants() {
        // BVA & invariant check: fast polls strictly precede slow polls, total
        // agent gate budget is strictly bounded (< 10m alert threshold), and
        // projector keepalive budget strictly exceeds agent budget so sidecars
        // never terminate while the agent is still waiting on projection.
        const { assert!(PROJECTION_GATE_FAST_POLLS > 0) };
        const { assert!(PROJECTION_GATE_MAX_POLLS > PROJECTION_GATE_FAST_POLLS) };
        let slow_polls = PROJECTION_GATE_MAX_POLLS - PROJECTION_GATE_FAST_POLLS;
        let agent_budget_secs = (PROJECTION_GATE_FAST_POLLS / 10) + slow_polls;
        assert_eq!(agent_budget_secs, 300);
        assert!(
            PROJECTOR_KEEPALIVE_TIMEOUT_SECS > agent_budget_secs,
            "projector timeout ({PROJECTOR_KEEPALIVE_TIMEOUT_SECS}s) must exceed agent gate ({agent_budget_secs}s)"
        );
        assert_eq!(PROJECTION_GATE_EXIT_TIMEOUT, 72);
    }

    #[test]
    fn agent_launch_tail_decision_table_is_total() {
        // Decision table for PID-1 tini restoration vs arbitrary fixture command:
        let canonical = vec![CANONICAL_SANDBOX_BIN.into(), "hand".into()];
        let expected_tail = format!("exec {} {} \"$@\"", TINI_PREFIX[0], TINI_PREFIX[1]);
        assert_eq!(agent_launch_tail(&canonical), expected_tail);
        assert_eq!(
            unfenced_agent_command(&canonical),
            vec![
                TINI_PREFIX[0].to_string(),
                TINI_PREFIX[1].to_string(),
                CANONICAL_SANDBOX_BIN.to_string(),
                "hand".to_string(),
            ]
        );
        let fixture = vec!["/usr/bin/env".into(), "sh".into()];
        assert_eq!(agent_launch_tail(&fixture), "exec \"$@\"");
        assert_eq!(unfenced_agent_command(&fixture), fixture);
        assert_eq!(agent_launch_tail(&[]), "exec \"$@\"");
        assert!(unfenced_agent_command(&[]).is_empty());
    }

    #[test]
    fn projection_gate_marker_equivalence_partitions_fail_closed() {
        // Equivalence Partitioning over invalid marker file states (EP1-EP7):
        // every partition MUST fail closed with exit 72 and ZERO target execution.
        let original = fence("op-ep", "owner-ep", "runtime-ep", 4, 999);
        let expected = projection_fence_value(&original);
        let foreign =
            projection_fence_value(&fence("op-ep-other", "owner-ep", "runtime-ep", 4, 999));

        enum MarkerCase {
            Missing,
            File(Vec<u8>),
            Directory,
        }

        let cases: Vec<(&str, MarkerCase)> = vec![
            ("EP1_missing", MarkerCase::Missing),
            ("EP2_empty_zero_bytes", MarkerCase::File(Vec::new())),
            (
                "EP3_truncated_prefix",
                MarkerCase::File(expected.as_bytes()[..32].to_vec()),
            ),
            (
                "EP4_leading_space",
                MarkerCase::File(format!(" {expected}").into_bytes()),
            ),
            (
                "EP4b_trailing_space",
                MarkerCase::File(format!("{expected} ").into_bytes()),
            ),
            (
                "EP5_uppercase_hex",
                MarkerCase::File(expected.to_uppercase().into_bytes()),
            ),
            ("EP6_foreign_fence", MarkerCase::File(foreign.into_bytes())),
            ("EP7_directory_at_marker_path", MarkerCase::Directory),
        ];

        for (label, case) in cases {
            let tmp = tempfile::tempdir().expect("tempdir");
            let marker_path = tmp.path().join("complete");
            match case {
                MarkerCase::Missing => {}
                MarkerCase::File(bytes) => std::fs::write(&marker_path, bytes).expect("write"),
                MarkerCase::Directory => std::fs::create_dir(&marker_path).expect("mkdir"),
            }
            let marker_str = marker_path.to_str().expect("utf8");
            let mut argv = gated_agent_command_with_budget(
                &["sh".into(), "-c".into(), "printf BREACH".into()],
                &original,
                1,
                1,
            );
            argv[2] = argv[2].replace(PROJECTION_MARKER, marker_str);
            let out = std::process::Command::new(&argv[0])
                .args(&argv[1..])
                .output()
                .expect("run sh");
            assert_eq!(
                out.status.code(),
                Some(i32::from(PROJECTION_GATE_EXIT_TIMEOUT)),
                "{label}: expected exit 72, got {:?}, stderr={}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.stdout.is_empty(), "{label}: target must not execute");
        }
    }

    #[test]
    fn projection_gate_bva_boundaries_and_atomic_rename_argv_preservation() {
        // BVA on max_polls=0, slow-backoff branch (fast_polls=0, max_polls=1),
        // async atomic rename mid-poll, and shell-metacharacter argv injection defense.
        let original = fence("op-bva", "owner-bva", "runtime-bva", 11, 999);
        let expected = projection_fence_value(&original);

        // BVA-1: max_polls=0 & marker absent -> exits 72 immediately on iteration 0
        let tmp = tempfile::tempdir().expect("tempdir");
        let marker_path = tmp.path().join("complete");
        let marker_str = marker_path.to_str().expect("utf8");
        let rewrite = |mut argv: Vec<String>| -> Vec<String> {
            argv[2] = argv[2].replace(PROJECTION_MARKER, marker_str);
            argv
        };

        let zero_absent = rewrite(gated_agent_command_with_budget(
            &["sh".into(), "-c".into(), "printf NO".into()],
            &original,
            0,
            0,
        ));
        let out = std::process::Command::new(&zero_absent[0])
            .args(&zero_absent[1..])
            .output()
            .expect("bva max_polls=0 absent");
        assert_eq!(
            out.status.code(),
            Some(i32::from(PROJECTION_GATE_EXIT_TIMEOUT))
        );
        assert!(out.stdout.is_empty());

        // BVA-2: slow backoff path (fast_polls=0, max_polls=1) executes `sleep 1 & wait $!` then exits 72
        let slow_only = rewrite(gated_agent_command_with_budget(
            &["sh".into(), "-c".into(), "printf NO".into()],
            &original,
            0,
            1,
        ));
        let out = std::process::Command::new(&slow_only[0])
            .args(&slow_only[1..])
            .output()
            .expect("bva slow backoff");
        assert_eq!(
            out.status.code(),
            Some(i32::from(PROJECTION_GATE_EXIT_TIMEOUT))
        );
        assert!(out.stdout.is_empty());

        // BVA-3: max_polls=0 & marker ALREADY valid -> executes immediately without looping
        std::fs::write(&marker_path, &expected).expect("write marker");
        let zero_present = rewrite(gated_agent_command_with_budget(
            &[
                "sh".into(),
                "-c".into(),
                "printf '%s|%s' \"$1\" \"$2\"".into(),
                "arg0".into(),
                "hello world; echo INJECTED".into(),
                "$(id)".into(),
            ],
            &original,
            0,
            0,
        ));
        let out = std::process::Command::new(&zero_present[0])
            .args(&zero_present[1..])
            .output()
            .expect("bva max_polls=0 present");
        assert!(
            out.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "hello world; echo INJECTED|$(id)",
            "exec \"$@\" must preserve literal shell metacharacters without re-evaluation"
        );

        // State-Transition: absent -> foreign temp file ignored -> atomic rename to complete mid-poll
        std::fs::remove_file(&marker_path).expect("remove marker");
        let writer_marker = marker_path.clone();
        let writer_expected = expected.clone();
        let writer = std::thread::spawn(move || {
            let tmp_file = writer_marker.with_extension("tmp.999");
            std::fs::write(&tmp_file, &writer_expected).expect("write tmp");
            // awaken-allow(wait): real POSIX /bin/sh polling-loop test delays atomic marker rename so the gate observes the absent->present transition mid-poll
            std::thread::sleep(std::time::Duration::from_millis(250));
            std::fs::rename(&tmp_file, &writer_marker).expect("atomic rename");
        });
        let async_gate = rewrite(gated_agent_command_with_budget(
            &["sh".into(), "-c".into(), "printf ATOMIC_OK".into()],
            &original,
            25,
            30,
        ));
        let out = std::process::Command::new(&async_gate[0])
            .args(&async_gate[1..])
            .output()
            .expect("async rename wake");
        writer.join().expect("writer thread");
        assert!(
            out.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ATOMIC_OK");
    }

    #[test]
    fn projection_gate_and_projector_state_transition_sigterm_lifecycle() {
        // State-transition & signal-handling matrix (ST1-ST4):
        //   ST1: agent gate waiting (slow branch) + SIGTERM -> exits 0 promptly (no 30s SIGKILL stall)
        //   ST2: projector waiting + SIGTERM -> exits 0 promptly
        //   ST3: projector waiting -> valid marker appears -> enters steady keepalive past timeout ->
        //        SIGTERM -> exits 0 promptly
        //   ST4: projector waiting + foreign fence -> never enters keepalive, exits 72 at timeout
        let original = fence("op-st", "owner-st", "runtime-st", 5, 999);
        let expected = projection_fence_value(&original);
        let foreign = projection_fence_value(&fence("op-st-bad", "owner-st", "runtime-st", 5, 999));

        let send_sigterm = |pid: u32| {
            let status = std::process::Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .status()
                .expect("send SIGTERM");
            assert!(status.success(), "kill -TERM {pid} failed");
        };

        // ST1: agent gate waiting + SIGTERM -> clean exit 0
        {
            let tmp = tempfile::tempdir().expect("tempdir");
            let marker_str = tmp
                .path()
                .join("complete")
                .to_str()
                .expect("utf8")
                .to_owned();
            let mut argv = gated_agent_command_with_budget(
                &["sh".into(), "-c".into(), "printf NO".into()],
                &original,
                0,
                30,
            );
            argv[2] = argv[2].replace(PROJECTION_MARKER, &marker_str);
            let mut child = std::process::Command::new(&argv[0])
                .args(&argv[1..])
                .spawn()
                .expect("spawn agent gate");
            // awaken-allow(wait): real /bin/sh child needs time to register its TERM trap and enter the blocking wait before SIGTERM delivery
            std::thread::sleep(std::time::Duration::from_millis(150));
            send_sigterm(child.id());
            let status = child.wait().expect("wait agent gate");
            assert_eq!(
                status.code(),
                Some(0),
                "ST1 agent gate SIGTERM must exit 0 cleanly"
            );
        }

        // ST2: projector waiting + SIGTERM -> clean exit 0
        {
            let tmp = tempfile::tempdir().expect("tempdir");
            let marker_str = tmp
                .path()
                .join("complete")
                .to_str()
                .expect("utf8")
                .to_owned();
            let mut argv = projector_keepalive_command_with_timeout(&original, 30);
            argv[2] = argv[2].replace(PROJECTION_MARKER, &marker_str);
            let mut child = std::process::Command::new(&argv[0])
                .args(&argv[1..])
                .spawn()
                .expect("spawn projector");
            // awaken-allow(wait): real /bin/sh projector child needs time to register its TERM trap and enter wait before SIGTERM delivery
            std::thread::sleep(std::time::Duration::from_millis(150));
            send_sigterm(child.id());
            let status = child.wait().expect("wait projector");
            assert_eq!(
                status.code(),
                Some(0),
                "ST2 projector waiting SIGTERM must exit 0"
            );
        }

        // ST3: projector waiting -> valid marker appears -> survives past timeout -> SIGTERM exits 0
        {
            let tmp = tempfile::tempdir().expect("tempdir");
            let marker_path = tmp.path().join("complete");
            let marker_str = marker_path.to_str().expect("utf8").to_owned();
            std::fs::write(&marker_path, &expected).expect("write marker");
            let mut argv = projector_keepalive_command_with_timeout(&original, 1);
            argv[2] = argv[2].replace(PROJECTION_MARKER, &marker_str);
            let mut child = std::process::Command::new(&argv[0])
                .args(&argv[1..])
                .spawn()
                .expect("spawn projector keepalive");
            // awaken-allow(wait): real timeout survival test verifies keepalive outlives the 1s wait budget before sending SIGTERM
            std::thread::sleep(std::time::Duration::from_millis(1400));
            assert!(
                child.try_wait().expect("try_wait").is_none(),
                "ST3 projector must stay alive in keepalive after marker matches"
            );
            send_sigterm(child.id());
            let status = child.wait().expect("wait projector keepalive");
            assert_eq!(
                status.code(),
                Some(0),
                "ST3 projector keepalive SIGTERM must exit 0"
            );
        }

        // ST4: projector waiting + foreign fence -> exits 72 at timeout
        {
            let tmp = tempfile::tempdir().expect("tempdir");
            let marker_path = tmp.path().join("complete");
            let marker_str = marker_path.to_str().expect("utf8").to_owned();
            std::fs::write(&marker_path, &foreign).expect("write foreign");
            let mut argv = projector_keepalive_command_with_timeout(&original, 1);
            argv[2] = argv[2].replace(PROJECTION_MARKER, &marker_str);
            let out = std::process::Command::new(&argv[0])
                .args(&argv[1..])
                .output()
                .expect("run projector foreign");
            assert_eq!(
                out.status.code(),
                Some(i32::from(PROJECTION_GATE_EXIT_TIMEOUT)),
                "ST4 projector foreign fence must exit 72"
            );
        }
    }
}
