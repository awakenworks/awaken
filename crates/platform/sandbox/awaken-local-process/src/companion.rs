// @formal surface exclude=pure_value_object
// @formal reason: Pure value object carrying an already-resolved companion executable path and optional
// @formal reason: fixed prefix arguments (`__sandbox`) for argv assembly; owns no I/O or authority.
//! Typed specification of the sandbox companion command.
//!
//! Host tiers (Namespace, TrustedHost Workdir, Linux scoped execution) invoke
//! either a standalone sibling `awaken-sandbox` binary (`prefix_args = []`) or
//! the single `awaken` executable via multi-call self-reexec
//! (`prefix_args = ["__sandbox"]`). Keeping the executable path and its fixed
//! leading arguments paired in one value object prevents any spawn site from
//! dropping the multi-call prefix or conflating host companions with container
//! image paths.

use std::path::{Path, PathBuf};

/// First CLI argument selecting the embedded multi-call sandbox dispatcher
/// inside the single `awaken` binary.
pub const EMBEDDED_SANDBOX_ARG: &str = "__sandbox";

/// One resolved sandbox companion command (`program` plus zero or more fixed
/// leading arguments before the sandbox role name).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxCompanion {
    program: PathBuf,
    prefix_args: Vec<String>,
}

impl SandboxCompanion {
    /// A standalone `awaken-sandbox` binary invoked directly as
    /// `<program> <role> [args...]`.
    #[must_use]
    pub fn standalone(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            prefix_args: Vec::new(),
        }
    }

    /// Multi-call self-reexec of the `awaken` binary invoked as
    /// `<program> __sandbox <role> [args...]`.
    #[must_use]
    pub fn self_reexec(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            prefix_args: vec![EMBEDDED_SANDBOX_ARG.to_owned()],
        }
    }

    /// Construct from an explicit executable path and fixed prefix arguments.
    #[must_use]
    pub fn new(program: impl Into<PathBuf>, prefix_args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            prefix_args,
        }
    }

    /// Executable path of the companion binary.
    #[must_use]
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// UTF-8 lossy executable path for argv and wire contracts.
    #[must_use]
    pub fn program_string(&self) -> String {
        self.program.to_string_lossy().into_owned()
    }

    /// Fixed arguments placed immediately after `program` and before the role.
    #[must_use]
    pub fn prefix_args(&self) -> &[String] {
        &self.prefix_args
    }

    /// Whether this companion uses embedded `__sandbox` self-reexec.
    #[must_use]
    pub fn is_embedded(&self) -> bool {
        self.prefix_args.first().map(String::as_str) == Some(EMBEDDED_SANDBOX_ARG)
    }

    /// Build `[...prefix_args, role, ...extra]` for `Command::args` or MCP
    /// stdio server `args`.
    #[must_use]
    pub fn role_args(&self, role: &str, extra: impl IntoIterator<Item = String>) -> Vec<String> {
        let mut args = Vec::with_capacity(self.prefix_args.len() + 1);
        args.extend(self.prefix_args.iter().cloned());
        args.push(role.to_owned());
        args.extend(extra);
        args
    }

    /// Build `[program, ...prefix_args, role, ...extra]` for a full process
    /// argv vector.
    #[must_use]
    pub fn role_argv(&self, role: &str, extra: impl IntoIterator<Item = String>) -> Vec<String> {
        let mut argv = Vec::with_capacity(self.prefix_args.len() + 2);
        argv.push(self.program_string());
        argv.extend(self.prefix_args.iter().cloned());
        argv.push(role.to_owned());
        argv.extend(extra);
        argv
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn companion_renders_standalone_and_embedded_role_argv_across_platforms() {
        let standalone = SandboxCompanion::standalone("/opt/awaken/awaken-sandbox");
        assert!(!standalone.is_embedded());
        assert_eq!(standalone.prefix_args(), &[] as &[String]);
        assert_eq!(
            standalone.role_argv("hand", ["--stdio".into()]),
            vec!["/opt/awaken/awaken-sandbox", "hand", "--stdio"]
        );
        assert_eq!(
            standalone.role_args("channel-connect", ["--unix".into(), "/tmp/s.sock".into()]),
            vec!["channel-connect", "--unix", "/tmp/s.sock"]
        );

        let embedded = SandboxCompanion::self_reexec("/usr/local/bin/awaken");
        assert!(embedded.is_embedded());
        assert_eq!(embedded.prefix_args(), &[EMBEDDED_SANDBOX_ARG]);
        assert_eq!(
            embedded.role_argv(
                "hand",
                ["--stdio".into(), "--mount-root".into(), "/mnt".into()]
            ),
            vec![
                "/usr/local/bin/awaken",
                "__sandbox",
                "hand",
                "--stdio",
                "--mount-root",
                "/mnt"
            ]
        );
        assert_eq!(
            embedded.role_args("scoped-exec", []),
            vec!["__sandbox", "scoped-exec"]
        );

        // Windows-style executable path keeps prefix args intact.
        let win = SandboxCompanion::self_reexec(r"C:\Program Files\Awaken\awaken.exe");
        assert!(win.is_embedded());
        assert_eq!(
            win.role_argv("hand", ["--check".into()]),
            vec![
                r"C:\Program Files\Awaken\awaken.exe",
                "__sandbox",
                "hand",
                "--check"
            ]
        );
    }
}
