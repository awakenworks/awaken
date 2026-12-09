// @formal surface requirement=protocol.adapters.adapter_projection
// @formal reason: fail-closed Git Smart-HTTP pkt-line receive-pack command and report-status wire codec with RefPushPolicy enforcement
//! Git Smart-HTTP pkt-line command parsing, ref-prefix fencing, and
//! `report-status` response parsing.
//!
//! Every parser fails closed on truncated frames, non-hex lengths, malformed
//! OIDs, missing flush terminators, or empty command lists.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Zero OID used by Git to signal ref creation (`old_oid`) or deletion (`new_oid`).
pub const ZERO_OID: &str = "0000000000000000000000000000000000000000";

/// One parsed command from the leading pkt-line section of a
/// `POST .../git-receive-pack` request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitReceivePackCommand {
    pub old_oid: String,
    pub new_oid: String,
    pub ref_name: String,
}

impl GitReceivePackCommand {
    /// Returns `true` when this command deletes the target ref.
    #[must_use]
    pub fn is_delete(&self) -> bool {
        self.new_oid == ZERO_OID
    }
}

/// Ref-prefix policy enforced before `git-receive-pack` reaches a backend or
/// credential checkout.
///
/// An empty `allowed_ref_prefixes` list preserves unrestricted ReadWrite
/// compatibility (matching Anthropic Managed Agents' default behavior); a
/// non-empty list requires every pushed ref to match either an exact entry
/// (e.g. `refs/heads/awf/issue-1`) or a slash-terminated prefix (e.g.
/// `refs/heads/awf/`), blocking pushes to protected refs like `refs/heads/main`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefPushPolicy {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_ref_prefixes: Vec<String>,
    #[serde(default)]
    pub forbid_deletes: bool,
}

/// Failure reason returned when a `git-receive-pack` command violates a [`RefPushPolicy`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RefPushRejection {
    #[error("push to ref `{ref_name}` is forbidden by the session ref push policy")]
    RefNotAllowed { ref_name: String },
    #[error("deleting ref `{ref_name}` is forbidden by the session ref push policy")]
    DeleteForbidden { ref_name: String },
}

impl RefPushPolicy {
    /// Construct a fence allowing pushes only to one exact ref or prefix list.
    #[must_use]
    pub fn allow_prefixes(prefixes: Vec<String>) -> Self {
        Self {
            allowed_ref_prefixes: prefixes,
            forbid_deletes: true,
        }
    }

    /// Construct a fence allowing pushes only to one exact branch (`refs/heads/<branch>`).
    #[must_use]
    pub fn exact_branch(branch: &str) -> Self {
        let full = if branch.starts_with("refs/") {
            branch.to_owned()
        } else {
            format!("refs/heads/{branch}")
        };
        Self::allow_prefixes(vec![full])
    }

    /// Validate every configured prefix entry structurally (matches gateway grant law).
    #[must_use]
    pub fn is_structurally_valid(&self) -> bool {
        self.allowed_ref_prefixes.iter().all(|prefix| {
            !prefix.is_empty()
                && prefix.len() <= 256
                && prefix.starts_with("refs/")
                && !prefix.contains("..")
                && !prefix
                    .bytes()
                    .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
        })
    }

    /// Check whether `target_ref` is admitted by this fence.
    #[must_use]
    pub fn admits_ref(&self, target_ref: &str) -> bool {
        if self.allowed_ref_prefixes.is_empty() {
            return true;
        }
        self.allowed_ref_prefixes.iter().any(|prefix| {
            target_ref == prefix || (prefix.ends_with('/') && target_ref.starts_with(prefix))
        })
    }

    /// Validate all commands in a `git-receive-pack` request against this policy.
    pub fn validate_commands(
        &self,
        commands: &[GitReceivePackCommand],
    ) -> Result<(), RefPushRejection> {
        for command in commands {
            if self.forbid_deletes && command.is_delete() {
                return Err(RefPushRejection::DeleteForbidden {
                    ref_name: command.ref_name.clone(),
                });
            }
            if !self.admits_ref(&command.ref_name) {
                return Err(RefPushRejection::RefNotAllowed {
                    ref_name: command.ref_name.clone(),
                });
            }
        }
        Ok(())
    }
}

/// Parse the leading pkt-line command section of a Git Smart-HTTP
/// `git-receive-pack` request body (stopping at flush-pkt `0000`).
///
/// Format of each command pkt-line:
/// `<40-hex-old> SP <40-hex-new> SP <refname> [NUL <capabilities>] [LF]`
///
/// Fails closed on truncated frames, non-hex lengths, malformed OIDs, missing
/// flush terminator, or empty command lists.
pub fn parse_receive_pack_commands(
    body: &[u8],
) -> Result<Vec<GitReceivePackCommand>, &'static str> {
    let mut offset = 0usize;
    let mut commands = Vec::new();
    let mut saw_flush = false;

    while offset < body.len() {
        if body.len() - offset < 4 {
            return Err("truncated git pkt-line length header");
        }
        let len_str = std::str::from_utf8(&body[offset..offset + 4])
            .map_err(|_| "non-utf8 git pkt-line length")?;
        let pkt_len =
            usize::from_str_radix(len_str, 16).map_err(|_| "non-hex git pkt-line length")?;
        if pkt_len == 0 {
            saw_flush = true;
            break;
        }
        if pkt_len < 4 || body.len() - offset < pkt_len {
            return Err("invalid or truncated git pkt-line payload");
        }
        let payload = &body[offset + 4..offset + pkt_len];
        offset += pkt_len;

        // Capabilities follow the first NUL byte on the first command line.
        let command_part = payload.split(|&b| b == 0).next().unwrap_or(payload);
        let command_str = std::str::from_utf8(command_part)
            .map_err(|_| "non-utf8 git receive-pack command")?
            .trim_end_matches('\n');
        let mut fields = command_str.split(' ');
        let old_oid = fields.next().ok_or("missing old oid")?;
        let new_oid = fields.next().ok_or("missing new oid")?;
        let ref_name = fields.next().ok_or("missing target ref")?;
        if fields.next().is_some() {
            return Err("unexpected extra token in receive-pack command");
        }
        if !is_hex_oid(old_oid) || !is_hex_oid(new_oid) {
            return Err("invalid oid in receive-pack command");
        }
        if ref_name.is_empty()
            || !ref_name.starts_with("refs/")
            || ref_name.contains("..")
            || ref_name
                .bytes()
                .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
        {
            return Err("invalid target ref in receive-pack command");
        }
        commands.push(GitReceivePackCommand {
            old_oid: old_oid.to_owned(),
            new_oid: new_oid.to_owned(),
            ref_name: ref_name.to_owned(),
        });
    }

    if !saw_flush {
        return Err("missing flush-pkt terminator in receive-pack body");
    }
    if commands.is_empty() {
        return Err("empty receive-pack command list");
    }
    Ok(commands)
}

/// Convenience wrapper returning only the parsed target ref names from a
/// `git-receive-pack` request body.
pub fn parse_receive_pack_target_refs(body: &[u8]) -> Result<Vec<String>, &'static str> {
    parse_receive_pack_commands(body)
        .map(|commands| commands.into_iter().map(|c| c.ref_name).collect())
}

/// Outcome parsed from a `git-receive-pack` Smart-HTTP response body
/// (`report-status`, supporting both plain pkt-line and `side-band-64k` channel 1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReceivePackReportStatus {
    pub unpack_ok: bool,
    pub accepted_refs: Vec<String>,
    pub rejected_refs: Vec<(String, String)>,
}

/// Parse `unpack ok` / `ok <ref>` / `ng <ref> <reason>` lines from a
/// `git-receive-pack` Smart-HTTP response body.
///
/// Handles both plain pkt-line responses and `side-band-64k` wrapped responses
/// (where channel byte `0x01` wraps inner pkt-lines).
#[must_use]
pub fn parse_receive_pack_report_status(body: &[u8]) -> ReceivePackReportStatus {
    let mut status = ReceivePackReportStatus::default();
    let mut inner_stream = Vec::new();
    let mut saw_sideband = false;

    for payload in iter_pkt_lines(body) {
        if let Some((&channel, rest)) = payload.split_first()
            && matches!(channel, 1..=3)
        {
            saw_sideband = true;
            if channel == 1 {
                inner_stream.extend_from_slice(rest);
            }
            continue;
        }
        parse_report_line(payload, &mut status);
    }

    if saw_sideband && !inner_stream.is_empty() {
        for payload in iter_pkt_lines(&inner_stream) {
            parse_report_line(payload, &mut status);
        }
    }

    status
}

fn iter_pkt_lines(mut data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    while data.len() >= 4 {
        let Ok(len_str) = std::str::from_utf8(&data[..4]) else {
            break;
        };
        let Ok(pkt_len) = usize::from_str_radix(len_str, 16) else {
            break;
        };
        if pkt_len == 0 {
            data = &data[4..];
            continue;
        }
        if pkt_len < 4 || data.len() < pkt_len {
            break;
        }
        out.push(&data[4..pkt_len]);
        data = &data[pkt_len..];
    }
    out
}

fn parse_report_line(payload: &[u8], status: &mut ReceivePackReportStatus) {
    let Ok(line) = std::str::from_utf8(payload) else {
        return;
    };
    let line = line.trim_end_matches(['\r', '\n']);
    if line == "unpack ok" {
        status.unpack_ok = true;
    } else if let Some(ref_name) = line.strip_prefix("ok ") {
        if !ref_name.is_empty() {
            status.accepted_refs.push(ref_name.to_owned());
        }
    } else if let Some(rest) = line.strip_prefix("ng ") {
        let mut parts = rest.splitn(2, ' ');
        let ref_name = parts.next().unwrap_or_default().to_owned();
        let reason = parts.next().unwrap_or_default().to_owned();
        if !ref_name.is_empty() {
            status.rejected_refs.push((ref_name, reason));
        }
    }
}

/// Encode one Git pkt-line frame (`4-hex-len` + payload).
#[must_use]
pub fn encode_pkt_line(payload: &[u8]) -> Vec<u8> {
    let len = payload.len() + 4;
    let mut out = Vec::with_capacity(len);
    out.extend_from_slice(format!("{len:04x}").as_bytes());
    out.extend_from_slice(payload);
    out
}

/// Validate a 40-hex (SHA-1) or 64-hex (SHA-256) Git object ID.
#[must_use]
pub fn is_hex_oid(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_receive_pack(lines: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for line in lines {
            out.extend_from_slice(&encode_pkt_line(line.as_bytes()));
        }
        out.extend_from_slice(b"0000");
        out.extend_from_slice(b"PACK\x00\x00\x00\x02");
        out
    }

    #[test]
    fn parses_receive_pack_commands_and_enforces_ref_fence() {
        let old = ZERO_OID;
        let new = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let body = make_receive_pack(&[&format!(
            "{old} {new} refs/heads/awf/iss-1\0report-status\n"
        )]);
        let commands = parse_receive_pack_commands(&body).expect("valid receive-pack");
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].ref_name, "refs/heads/awf/iss-1");
        assert_eq!(commands[0].new_oid, new);

        let exact = RefPushPolicy::exact_branch("awf/iss-1");
        assert!(exact.is_structurally_valid());
        assert!(exact.validate_commands(&commands).is_ok());

        let other = RefPushPolicy::exact_branch("awf/iss-2");
        assert!(matches!(
            other.validate_commands(&commands),
            Err(RefPushRejection::RefNotAllowed { .. })
        ));

        let prefix = RefPushPolicy::allow_prefixes(vec!["refs/heads/awf/".into()]);
        assert!(prefix.validate_commands(&commands).is_ok());
        assert!(!prefix.admits_ref("refs/heads/main"));

        let delete_body = make_receive_pack(&[&format!("{new} {ZERO_OID} refs/heads/awf/iss-1\n")]);
        let delete_cmds = parse_receive_pack_commands(&delete_body).unwrap();
        assert!(matches!(
            exact.validate_commands(&delete_cmds),
            Err(RefPushRejection::DeleteForbidden { .. })
        ));
    }

    #[test]
    fn parses_plain_and_sideband_report_status() {
        let mut plain = Vec::new();
        plain.extend_from_slice(&encode_pkt_line(b"unpack ok\n"));
        plain.extend_from_slice(&encode_pkt_line(b"ok refs/heads/awf/iss-1\n"));
        plain.extend_from_slice(&encode_pkt_line(b"ng refs/heads/main protected\n"));
        plain.extend_from_slice(b"0000");

        let parsed = parse_receive_pack_report_status(&plain);
        assert!(parsed.unpack_ok);
        assert_eq!(parsed.accepted_refs, vec!["refs/heads/awf/iss-1"]);
        assert_eq!(
            parsed.rejected_refs,
            vec![("refs/heads/main".into(), "protected".into())]
        );

        let mut sideband_payload = vec![0x01u8];
        sideband_payload.extend_from_slice(&plain);
        let mut sideband = encode_pkt_line(&sideband_payload);
        sideband.extend_from_slice(b"0000");

        let parsed_sb = parse_receive_pack_report_status(&sideband);
        assert!(parsed_sb.unpack_ok);
        assert_eq!(parsed_sb.accepted_refs, vec!["refs/heads/awf/iss-1"]);
    }
}
