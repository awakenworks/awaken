#![no_main]

use awaken_git_smart_http::normalize_repo_ref;
use awaken_git_smart_http::pkt_line::{
    RefPushPolicy, is_hex_oid, parse_receive_pack_commands, parse_receive_pack_report_status,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // 1. Untrusted `git-receive-pack` command parsing + ref-prefix fence.
    if let Ok(commands) = parse_receive_pack_commands(data) {
        assert!(
            !commands.is_empty(),
            "accepted command list must be nonempty"
        );
        for command in &commands {
            assert!(
                is_hex_oid(&command.old_oid),
                "old_oid must be valid hex OID"
            );
            assert!(
                is_hex_oid(&command.new_oid),
                "new_oid must be valid hex OID"
            );
            assert!(
                command.ref_name.starts_with("refs/")
                    && !command.ref_name.contains("..")
                    && !command
                        .ref_name
                        .bytes()
                        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace()),
                "accepted ref must satisfy structural invariants"
            );
        }

        let policy = RefPushPolicy::allow_prefixes(vec!["refs/heads/awf/".into()]);
        if policy.validate_commands(&commands).is_ok() {
            for command in &commands {
                assert!(
                    !command.is_delete(),
                    "forbid_deletes policy must never admit a delete command"
                );
                assert!(
                    command.ref_name.starts_with("refs/heads/awf/"),
                    "prefix policy must never admit an out-of-prefix ref"
                );
            }
        }
    }

    // 2. Untrusted `report-status` (plain + side-band-64k) response parsing.
    let _ = parse_receive_pack_report_status(data);

    // 3. Untrusted repository URL/ref normalization.
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = normalize_repo_ref(text);
    }
});
