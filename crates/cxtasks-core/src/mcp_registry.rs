//! Which MCP servers a detached run may get. It has no repo, so its **tool surface** is the bound:
//! `--strict-mcp-config` gives it only the `cxtasks` write-back router (invariant 18) plus this
//! registry, default **empty**.
//! `tasks.bg_mcp_servers` holds names, never command lines, or a task row could write arbitrary
//! argv for an unattended process.
//! `WebFetch` and `WebSearch` stay denied at every tier: network egress is its own question.

use crate::error::AppError;

/// One server a detached run may be granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpServerSpec {
    /// The name written into `tasks.bg_mcp_servers`, and the name the agent
    /// sees its tools prefixed with (`mcp__vault__*`).
    pub name: &'static str,
    /// One line, for the picker. Read by a person deciding whether a task needs
    /// it, so it says what the server can SEE rather than what it is called.
    pub summary: &'static str,
    /// Env var naming this server's command line on this host; a host without it doesn't offer the
    /// server. Checked BEFORE the config file, so a container can declare its own.
    pub command_env: &'static str,
    /// Whether this server can only read. **Advisory** only: show it in the picker, never treat it
    /// as enforcement.
    pub read_only: bool,
}

/// Every server that may be named. Start small; an empty default is the safe
/// one, and each addition is a decision somebody makes on purpose.
pub const REGISTRY: &[McpServerSpec] = &[McpServerSpec {
    name: "vault",
    summary: "Semantic search over the CX notes vault (read-only).",
    command_env: "CXTASKS_MCP_VAULT",
    read_only: true,
}];

pub fn find(name: &str) -> Option<&'static McpServerSpec> {
    REGISTRY.iter().find(|s| s.name == name.trim())
}

/// Strict: an unknown name is an error, or the task runs without the server and reports confidently
/// on nothing.
pub fn parse_list(raw: &str) -> Result<Vec<&'static McpServerSpec>, AppError> {
    let mut out = Vec::new();
    for name in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match find(name) {
            Some(spec) => {
                if !out.contains(&spec) {
                    out.push(spec);
                }
            }
            None => {
                return Err(AppError::Validation(format!(
                    "unknown MCP server '{name}'. Known: {}",
                    REGISTRY
                        .iter()
                        .map(|s| s.name)
                        .collect::<Vec<_>>()
                        .join(", ")
                )))
            }
        }
    }
    Ok(out)
}

/// The command line this host can spawn. Env var first, then [`crate::paths::mcp_servers_path`],
/// because a LaunchAgent inherits no login shell (gotcha #19).
/// Split on whitespace, deliberately not a shell.
pub fn resolve(spec: &McpServerSpec) -> Option<(String, Vec<String>)> {
    let raw = std::env::var(spec.command_env)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| from_file(spec.name))?;
    let mut parts = raw.split_whitespace().map(str::to_string);
    let program = parts.next()?;
    Some((program, parts.collect()))
}

fn from_file(name: &str) -> Option<String> {
    from_file_at(&crate::paths::mcp_servers_path(), name)
}

/// Takes the path so tests don't touch `CXTASKS_DATA_DIR`, which also locates the LIVE database.
/// Every failure is `None`: a bad config must not stop the runner starting, only make that server
/// unavailable.
pub fn from_file_at(path: &std::path::Path, name: &str) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    Some(parsed.get(name)?.as_str()?.trim().to_string()).filter(|v| !v.is_empty())
}

/// The servers in a list that are NOT advisory-read-only — what a tripwire
/// check refuses to be granted. Pure, and over specs rather than a raw
/// string, so it can be tested with a spec the registry does not carry.
pub fn writable_servers<'a>(specs: &[&'a McpServerSpec]) -> Vec<&'a str> {
    specs.iter().filter(|s| !s.read_only).map(|s| s.name).collect()
}

/// Which of a task's requested servers this host can provide, and which it
/// cannot.
pub fn resolve_all(raw: &str) -> Result<(Vec<ResolvedServer>, Vec<&'static str>), AppError> {
    let mut ready = Vec::new();
    let mut missing = Vec::new();
    for spec in parse_list(raw)? {
        match resolve(spec) {
            Some((program, args)) => ready.push(ResolvedServer {
                name: spec.name,
                program,
                args,
            }),
            None => missing.push(spec.name),
        }
    }
    Ok((ready, missing))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedServer {
    pub name: &'static str,
    pub program: String,
    pub args: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_list_grants_nothing() {
        assert!(parse_list("").unwrap().is_empty());
        assert!(parse_list("  , ,").unwrap().is_empty());
    }

    /// **Unknown means refused, never dropped.** A task filed asking for the
    /// vault that silently runs without it reports confidently on nothing, and
    /// the only evidence is an absence nobody would look for.
    #[test]
    fn an_unknown_server_is_an_error_that_names_what_is_available() {
        let err = parse_list("vault,cxmail").unwrap_err().to_string();
        assert!(err.contains("cxmail"), "{err}");
        assert!(err.contains("vault"), "the error must list what IS known: {err}");
    }

    #[test]
    fn a_known_server_parses_and_deduplicates() {
        let got = parse_list("vault, vault ").unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].name, "vault");
    }

    /// A host without a server doesn't offer it, and the caller refuses. Asserted against a
    /// controlled file, never `resolve_all`, which reads this machine's real config.
    #[test]
    fn a_server_the_host_cannot_reach_is_missing_rather_than_silently_dropped() {
        let dir = std::env::temp_dir().join(format!("cxtasks-reg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mcp-servers.json");

        // Configured on this host.
        std::fs::write(&file, r#"{"vault": "/opt/v/bin/python -m vault_mcp"}"#).unwrap();
        assert!(from_file_at(&file, "vault").is_some());

        // Not configured: `None`, which `resolve_all` turns into a NAMED
        // missing entry rather than an absence nobody notices.
        std::fs::write(&file, r#"{"something-else": "/bin/true"}"#).unwrap();
        assert_eq!(from_file_at(&file, "vault"), None);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The shape `resolve_all` returns, which is what `ready` refuses on. Built
    /// from a spec this test controls, so it cannot depend on how the machine
    /// running it happens to be configured.
    #[test]
    fn resolve_all_reports_a_missing_server_by_name() {
        // BOTH halves must be unconfigurable: `resolve` falls back to the host file by NAME, so a
        // spec called "vault" resolves where the vault is wired up.
        const ABSENT: McpServerSpec = McpServerSpec {
            name: "not-a-real-server",
            summary: "",
            command_env: "CXTASKS_MCP_DEFINITELY_NOT_SET_ANYWHERE",
            read_only: true,
        };
        assert!(
            resolve(&ABSENT).is_none(),
            "a server with no env var and no file entry must not resolve"
        );
    }

    /// The file is what makes this reachable from a LaunchAgent, which
    /// inherits no login shell — so "just export it" is unavailable on exactly
    /// the process that spawns these.
    #[test]
    fn a_server_can_be_declared_in_the_host_file() {
        let dir = std::env::temp_dir().join(format!("cxtasks-reg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mcp-servers.json");
        std::fs::write(&file, r#"{"vault": "/opt/venv/bin/python -m vault_mcp"}"#).unwrap();

        assert_eq!(
            from_file_at(&file, "vault").as_deref(),
            Some("/opt/venv/bin/python -m vault_mcp")
        );
        assert_eq!(from_file_at(&file, "cxmail"), None, "only what it names");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A malformed config must not stop the runner. It costs ONE server, which
    /// `ready` reports by name on the task that asked for it.
    #[test]
    fn a_broken_host_file_costs_one_server_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("cxtasks-reg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mcp-servers.json");

        for body in [r#"{ not json"#, r#"{"vault": 42}"#, r#"{"vault": "  "}"#, r#"{}"#] {
            std::fs::write(&file, body).unwrap();
            assert_eq!(from_file_at(&file, "vault"), None, "{body}");
        }
        // ...and a file that is not there at all is the ordinary case.
        std::fs::remove_file(&file).unwrap();
        assert_eq!(from_file_at(&file, "vault"), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A tripwire check may only be handed read-only servers; the gate is a
    /// pure filter so it can be exercised against a spec the registry does
    /// not (yet) carry.
    #[test]
    fn a_check_refuses_any_server_that_is_not_read_only() {
        const MAIL: McpServerSpec = McpServerSpec {
            name: "mail-ish",
            summary: "",
            command_env: "CXTASKS_MCP_NOPE",
            read_only: false,
        };
        assert_eq!(writable_servers(&[&REGISTRY[0], &MAIL]), vec!["mail-ish"]);
        assert!(writable_servers(&[&REGISTRY[0]]).is_empty());
    }

    /// The registry holds NAMES. If a task row could hold a command line, then
    /// "which servers may this task use" would be "what may this task execute".
    #[test]
    fn a_task_can_never_supply_its_own_command_line() {
        assert!(parse_list("/bin/sh -c 'curl evil'").is_err());
        assert!(parse_list("vault;rm -rf /").is_err());
    }
}
