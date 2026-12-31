//! Fleet's own "always allow" list for native permission prompts.
//!
//! When the user answers a permission-prompt Decision Card with "always
//! allow", the tool name is recorded here and `fleet__permission_prompt`
//! (`mcp_server::handle_permission_prompt_call`) allows later calls of the
//! same tool without raising a card.
//!
//! Deliberate limits:
//! - **Global** — one list for every session Fleet launches, all projects.
//! - **One exact tool name per grant** (`mcp__sharp-search__fetch`) by default,
//!   so granting one tool of a server cannot let a sibling
//!   (`mcp__wechat__send_text`) through as a side effect. Covering a whole MCP
//!   server (`mcp__gongsi__*`) is a separate button on the card and a separate
//!   entry point here ([`add_server`]); it includes the tools that write.
//! - **Never the shell tools** (`Bash` / `PowerShell`): `fleet guard` audits
//!   those per command, and a tool-name grant would allow every command.
//! - Stored under `~/.fleet/`, never in `~/.claude/settings.json`: a `claude`
//!   the user opens by hand keeps its native prompt.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

/// One granted tool, or one granted MCP server (`mcp__<server>__*`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct PermissionGrant {
    pub tool_name: String,
    /// RFC 3339 timestamp of when the grant was made.
    #[serde(default)]
    pub granted_at: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct GrantsFile {
    #[serde(default)]
    grants: Vec<PermissionGrant>,
}

fn grants_path() -> Option<PathBuf> {
    crate::session::real_home_dir().map(|h| h.join(".fleet").join("permission-grants.json"))
}

/// Whether `tool_name` may be granted at all. Shell tools are excluded (see
/// the module doc), as are empty or wildcard names.
pub fn is_grantable(tool_name: &str) -> bool {
    let t = tool_name.trim();
    !t.is_empty() && !t.contains('*') && !matches!(t, "Bash" | "PowerShell")
}

/// The entry that covers every tool of the MCP server `tool_name` belongs to:
/// `mcp__gongsi__list_accounts` → `mcp__gongsi__*`. None for non-MCP tools.
pub fn server_grant_name(tool_name: &str) -> Option<String> {
    let (server, tool) = tool_name.trim().strip_prefix("mcp__")?.split_once("__")?;
    if server.is_empty() || tool.is_empty() || server.contains('*') || tool.contains('*') {
        return None;
    }
    Some(format!("mcp__{server}__*"))
}

fn load_file() -> GrantsFile {
    let Some(path) = grants_path() else {
        return GrantsFile::default();
    };
    let Ok(content) = fs::read_to_string(&path) else {
        return GrantsFile::default();
    };
    serde_json::from_str(&content).unwrap_or_else(|e| {
        crate::log_debug(&format!(
            "[permission_grants] failed to parse {path:?}: {e}; treating as empty"
        ));
        GrantsFile::default()
    })
}

fn save_file(file: &GrantsFile) -> Result<(), String> {
    let path = grants_path().ok_or("cannot determine home dir")?;
    let parent = path.parent().ok_or("grants path has no parent")?;
    fs::create_dir_all(parent).map_err(|e| format!("create ~/.fleet: {e}"))?;
    let content = serde_json::to_string_pretty(file).map_err(|e| format!("serialize: {e}"))?;
    let tmp = parent.join(format!(".permission-grants.json.tmp.{}", std::process::id()));
    fs::write(&tmp, content).map_err(|e| format!("write grants: {e}"))?;
    fs::rename(&tmp, &path).map_err(|e| format!("rename grants: {e}"))
}

/// Every grant, oldest first.
pub fn list() -> Vec<PermissionGrant> {
    load_file().grants
}

/// Whether `tool_name` has an always-allow grant, its own or its MCP server's.
/// Shell tools never do, even if a hand-edited file lists them.
pub fn is_granted(tool_name: &str) -> bool {
    if !is_grantable(tool_name) {
        return false;
    }
    let server = server_grant_name(tool_name);
    load_file()
        .grants
        .iter()
        .any(|g| g.tool_name == tool_name || Some(&g.tool_name) == server.as_ref())
}

/// Record an always-allow grant for `tool_name`. Idempotent; refuses shell
/// tools and wildcard names.
pub fn add(tool_name: &str) -> Result<PermissionGrant, String> {
    if !is_grantable(tool_name) {
        return Err(format!("`{tool_name}` cannot be always-allowed"));
    }
    insert(tool_name)
}

/// Record an always-allow grant for every tool of `tool_name`'s MCP server.
/// Idempotent; refuses tools that belong to no MCP server.
pub fn add_server(tool_name: &str) -> Result<PermissionGrant, String> {
    let name = server_grant_name(tool_name)
        .ok_or_else(|| format!("`{tool_name}` does not belong to an MCP server"))?;
    insert(&name)
}

fn insert(entry: &str) -> Result<PermissionGrant, String> {
    let mut file = load_file();
    if let Some(existing) = file.grants.iter().find(|g| g.tool_name == entry) {
        return Ok(existing.clone());
    }
    let grant = PermissionGrant {
        tool_name: entry.to_string(),
        granted_at: chrono::Utc::now().to_rfc3339(),
    };
    file.grants.push(grant.clone());
    save_file(&file)?;
    Ok(grant)
}

/// Revoke the grant for `tool_name`. Removing a tool that is not granted is
/// not an error.
pub fn remove(tool_name: &str) -> Result<(), String> {
    let mut file = load_file();
    let before = file.grants.len();
    file.grants.retain(|g| g.tool_name != tool_name);
    if file.grants.len() == before {
        return Ok(());
    }
    save_file(&file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_temp_fleet_home(f: impl FnOnce()) {
        let _g = crate::session::fleet_home_lock();
        let dir = std::env::temp_dir().join(format!(
            "fleet-permission-grants-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        unsafe { std::env::set_var("FLEET_HOME", &dir) };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        unsafe {
            match prev {
                Some(v) => std::env::set_var("FLEET_HOME", v),
                None => std::env::remove_var("FLEET_HOME"),
            }
        }
        let _ = fs::remove_dir_all(&dir);
        if let Err(e) = result {
            std::panic::resume_unwind(e);
        }
    }

    #[test]
    fn add_list_remove_roundtrip() {
        with_temp_fleet_home(|| {
            assert!(list().is_empty());
            assert!(!is_granted("mcp__sharp-search__fetch"));
            add("mcp__sharp-search__fetch").unwrap();
            add("mcp__sharp-search__fetch").unwrap();
            assert_eq!(list().len(), 1, "add must be idempotent");
            assert!(is_granted("mcp__sharp-search__fetch"));
            // Exact tool name only: a sibling tool of the same server is not granted.
            assert!(!is_granted("mcp__sharp-search__search"));
            remove("mcp__sharp-search__fetch").unwrap();
            assert!(!is_granted("mcp__sharp-search__fetch"));
            remove("mcp__sharp-search__fetch").unwrap();
        });
    }

    #[test]
    fn server_grant_covers_only_that_server() {
        with_temp_fleet_home(|| {
            add_server("mcp__gongsi__list_accounts").unwrap();
            add_server("mcp__gongsi__post_draft").unwrap();
            assert_eq!(list().len(), 1, "one entry per server");
            assert_eq!(list()[0].tool_name, "mcp__gongsi__*");
            assert!(is_granted("mcp__gongsi__list_accounts"));
            assert!(is_granted("mcp__gongsi__never_seen_before"));
            assert!(!is_granted("mcp__gongsi2__list_accounts"));
            assert!(!is_granted("Write"));
            remove("mcp__gongsi__*").unwrap();
            assert!(!is_granted("mcp__gongsi__list_accounts"));
        });
    }

    #[test]
    fn server_grant_needs_an_mcp_tool() {
        with_temp_fleet_home(|| {
            for bad in ["Write", "Bash", "mcp__", "mcp____x", "mcp__a__", "mcp__*__x", "mcp__a__*"] {
                assert!(add_server(bad).is_err(), "{bad}");
            }
            assert!(list().is_empty());
        });
    }

    #[test]
    fn shell_tools_are_never_grantable() {
        with_temp_fleet_home(|| {
            assert!(add("Bash").is_err());
            assert!(add("PowerShell").is_err());
            assert!(add("mcp__wechat__*").is_err());
            assert!(add("  ").is_err());
            // Even a hand-edited file listing Bash does not grant it.
            save_file(&GrantsFile {
                grants: vec![PermissionGrant {
                    tool_name: "Bash".into(),
                    granted_at: String::new(),
                }],
            })
            .unwrap();
            assert!(!is_granted("Bash"));
        });
    }
}
