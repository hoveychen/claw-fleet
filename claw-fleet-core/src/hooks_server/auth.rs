//! Request authorization for `fleet serve`.
//!
//! Two token tiers back the Fleet Cloud lean deployment:
//!
//! - **admin token** — the existing single `fleet serve --token`. Full access
//!   to every route. Used by the mobile relay and any first-party caller.
//! - **scoped (public) token** — optional, supplied via `FLEET_PUBLIC_TOKEN`.
//!   This is what an *external* customer's integrating service presents. It may
//!   reach ONLY the curated public surface ([`crate::routes::is_public`]);
//!   every other path (proc exec, settings, guidance, file browse, credential
//!   surfaces …) is denied so provider credentials and host internals stay
//!   invisible to the customer.
//!
//! A deployment that fronts this server with its own auth gateway can switch
//! the whole tiering off (`FLEET_SERVE_NO_AUTH`): every request is then treated
//! as admin, because the gateway has already decided who may reach the port.
//! That is opt-in and off by default — nothing changes for existing callers.
//!
//! Keeping the decision in one pure function makes the security boundary unit
//! testable — see the tests below.

/// Outcome of an authorization check for a single request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthOutcome {
    /// Full-access admin token — any route.
    Admin,
    /// Valid scoped token AND the path is on the public whitelist.
    Scoped,
    /// No admin token, but the path carries its own capability
    /// ([`crate::routes::is_tokenless`]) — share links, decision assets.
    Capability,
    /// No/unknown token, or a scoped token reaching a non-public path.
    Denied,
}

impl AuthOutcome {
    pub fn is_allowed(self) -> bool {
        !matches!(self, AuthOutcome::Denied)
    }
}

/// Decide whether a request is authorized.
///
/// `presented` is the bare token the caller supplied (from the
/// `Authorization: Bearer <t>` header or the `?token=<t>` query param, already
/// stripped of the `Bearer ` prefix). `public_token` is `None` when scoped
/// access is not configured (or configured empty), which disables the whole
/// scoped tier.
pub fn authorize(
    path: &str,
    presented: Option<&str>,
    admin_token: &str,
    public_token: Option<&str>,
    auth_disabled: bool,
) -> AuthOutcome {
    // An external gateway owns authentication for this deployment; re-checking
    // a token here would just be a second scheme to keep in sync. Full access,
    // since the gateway has already vetted whoever got this far.
    if auth_disabled {
        return AuthOutcome::Admin;
    }
    // A capability URL is opened by a plain browser with nothing to present,
    // and must keep working if it happens to carry some unrelated (or stale)
    // token too — the secret is the path, not the header. Admin still wins so
    // an admin caller keeps its full outcome.
    let is_admin = |t: &str| !admin_token.is_empty() && t == admin_token;
    if crate::routes::is_tokenless(path) && !presented.is_some_and(is_admin) {
        return AuthOutcome::Capability;
    }
    let presented = match presented {
        Some(t) => t,
        None => return AuthOutcome::Denied,
    };

    // Admin wins regardless of path. Guard against an empty admin token
    // accidentally matching an empty `?token=`.
    if !admin_token.is_empty() && presented == admin_token {
        return AuthOutcome::Admin;
    }

    // Scoped tier: only when a non-empty public token is configured, the
    // presented token matches it, AND the path is on the public whitelist.
    if let Some(pt) = public_token {
        if !pt.is_empty() && presented == pt && crate::routes::is_public(path) {
            return AuthOutcome::Scoped;
        }
    }

    AuthOutcome::Denied
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes;

    const ADMIN: &str = "admin-secret";
    const PUBLIC: &str = "cust-scoped-secret";

    #[test]
    fn admin_token_reaches_any_path_including_internal() {
        // A public path and a dangerous internal one both succeed for admin.
        assert_eq!(
            authorize(
                routes::SPAWN_SESSION,
                Some(ADMIN),
                ADMIN,
                Some(PUBLIC),
                false
            ),
            AuthOutcome::Admin
        );
        assert_eq!(
            authorize(routes::PROC_RUN, Some(ADMIN), ADMIN, Some(PUBLIC), false),
            AuthOutcome::Admin
        );
        assert_eq!(
            authorize(
                routes::APPLY_GUARD_HOOK,
                Some(ADMIN),
                ADMIN,
                Some(PUBLIC),
                false
            ),
            AuthOutcome::Admin
        );
    }

    #[test]
    fn scoped_token_reaches_public_paths() {
        // v2: the scoped surface is the /v1/* tree (+ the health check).
        for p in [
            routes::HEALTH,
            "/v1/responses",
            "/v1/responses/resp_abc",
            "/v1/responses/resp_abc/cancel",
            "/v1/responses/resp_abc/files",
            "/v1/files/file_xyz/content",
        ] {
            assert_eq!(
                authorize(p, Some(PUBLIC), ADMIN, Some(PUBLIC), false),
                AuthOutcome::Scoped,
                "expected scoped access to public path {p}"
            );
        }
    }

    #[test]
    fn scoped_token_denied_on_internal_paths() {
        // The whole point: a customer token must NOT reach command exec,
        // settings, guidance, filesystem browse or credential surfaces.
        for p in [
            routes::PROC_RUN,
            // Spawns a proc on the host just like PROC_RUN, so it must sit on
            // the same side of the boundary — and registering a browse path
            // widens what the explorer will read.
            routes::GIT_CLONE_STREAM,
            // Same again, and then some: these spawn an *installer* — a
            // `curl | sh` from a vendor — on the serving host. Admin-only.
            routes::HARNESS_INSTALL,
            routes::HARNESS_UPDATE,
            routes::HARNESS_INSTALL_NODE,
            routes::BROWSE_PATHS_ADD,
            routes::APPLY_GUARD_HOOK,
            routes::EXPLORER_FILE,
            // Whole-file read, same power as EXPLORER_FILE.
            routes::EXPLORER_BYTES,
            // Same read power as EXPLORER_FILE with no workspace gate at all.
            routes::EXPLORER_EXTERNAL_FILE,
            // Lists what EXPLORER_EXTERNAL_FILE could read one by one.
            routes::EXPLORER_EXTERNAL_DIR,
            // Reads nothing, but answers "does this path exist" for paths
            // outside every workspace — an oracle, and it feeds the read above.
            routes::EXPLORER_RESOLVE,
            routes::BROWSE_DIR,
            // Lists directories on a THIRD machine (an rca executor host), so
            // if anything it is more sensitive than BROWSE_DIR, not less.
            routes::REMOTE_BROWSE_DIR,
            routes::REMOTE_HOST_HEALTH,
            // Writes to a third machine's filesystem.
            routes::REMOTE_CREATE_DIR,
            // Writes to the host filesystem (mkdir), so it belongs on the same
            // side of the boundary as the listing it complements.
            routes::CREATE_DIR,
            routes::LLM_CONFIG,
            routes::SOURCES_CONFIG,
            routes::MEMORIES,
            routes::SKILL_CONTENT,
            routes::REMOTE_WORKSPACES,
            // The host book names machines and key paths, and editing it
            // changes where sessions execute — squarely internal.
            routes::SSH_HOSTS,
            routes::SSH_HOSTS_UPSERT,
            routes::SSH_HOSTS_REMOVE,
            // The host-settings pairs.
            routes::AUTO_RESUME_CONFIG,
            routes::PLAN_REVIVE_CONFIG,
            routes::RESUME_TRIGGERS_CONFIG,
            routes::DECISION_PANEL_CONFIG,
        ] {
            assert_eq!(
                authorize(p, Some(PUBLIC), ADMIN, Some(PUBLIC), false),
                AuthOutcome::Denied,
                "scoped token must be denied on internal path {p}"
            );
        }
    }

    #[test]
    fn scoped_token_denied_on_v1_replaced_raw_routes() {
        // v2 P6 confinement: the raw internal routes the v1 lean whitelist used
        // to expose are now admin-only. A scoped token hitting /spawn_session
        // (etc.) is Denied → the audit holes (unconstrained workspacePath, raw
        // SessionInfo leak) are unreachable by construction.
        for p in [
            routes::SPAWN_SESSION,
            routes::RESUME_SESSION,
            routes::SESSIONS,
            routes::TAIL,
            routes::MESSAGES,
            routes::LIVE_THINKING,
            routes::ENQUEUE_MESSAGE,
            routes::INTERRUPT,
            routes::INTERRUPT_AGENT_SESSION,
            routes::STOP,
            routes::GUARD_RESPOND,
            routes::FLEET_ASK_RESPOND,
            routes::USER_ATTACHMENT,
            routes::USAGE_SUMMARIES,
            "/events",
        ] {
            assert!(
                !routes::is_public(p),
                "v1 raw route {p} must be off the v2 scoped whitelist"
            );
            assert_eq!(
                authorize(p, Some(PUBLIC), ADMIN, Some(PUBLIC), false),
                AuthOutcome::Denied,
                "scoped token must be denied on v1-replaced raw route {p}"
            );
        }
    }

    #[test]
    fn scoped_token_cannot_reach_credential_surfaces() {
        // Invariant guard for the lean cred-isolation model: a scoped customer
        // token must NEVER reach a route that could read provider credentials
        // out of the container. If someone later adds one of these to
        // routes::is_public, this test fails on purpose.
        for p in [
            routes::EXPLORER_FILE,          // reads an arbitrary path
            routes::EXPLORER_BYTES,         // reads an arbitrary path, whole file
            routes::EXPLORER_EXTERNAL_FILE, // reads an arbitrary path, ungated
            routes::EXPLORER_EXTERNAL_DIR,  // lists an arbitrary directory, ungated
            routes::EXPLORER_RESOLVE,       // existence oracle for arbitrary paths
            routes::SCRATCHPAD_FILE,        // reads an arbitrary scratchpad path
            routes::PROC_RUN,               // arbitrary command exec
            routes::PROC_OUTPUT,            // output of arbitrary command
            routes::BROWSE_DIR,             // directory listing
            routes::REMOTE_BROWSE_DIR,      // directory listing on a third host
            routes::REMOTE_HOST_HEALTH,     // reveals ssh reachability of a host
            routes::REMOTE_CREATE_DIR,      // mkdir on a third host
            routes::SOURCES_CONFIG,         // provider source config
            routes::SOURCES_CLAUDE_ACCOUNT, // provider account detail
            "/sources/claude/account",      // SOURCES_PREFIX arm → account/creds info
            "/sources/codex/account",
        ] {
            assert!(
                !routes::is_public(p),
                "credential-adjacent route {p} must not be on the public whitelist"
            );
            assert_eq!(
                authorize(p, Some(PUBLIC), ADMIN, Some(PUBLIC), false),
                AuthOutcome::Denied,
                "scoped token must be denied on credential-adjacent route {p}"
            );
        }
    }

    /// The gateway-fronted deployment: no token presented at all, yet every
    /// route answers. This is what lets the browser UI talk to `fleet serve`
    /// without a credential in the page.
    #[test]
    fn disabling_auth_admits_everything_without_a_token() {
        for p in [
            routes::HEALTH,
            routes::SESSIONS,
            routes::SPAWN_SESSION,
            routes::PROC_RUN,
            "/v1/responses",
            "/index.html",
        ] {
            assert_eq!(
                authorize(p, None, ADMIN, Some(PUBLIC), true),
                AuthOutcome::Admin,
                "with auth disabled every path must be reachable: {p}"
            );
        }
    }

    /// It must be opt-in only — an unrelated config change must never widen the
    /// surface by accident.
    #[test]
    fn the_tiering_still_applies_when_auth_is_not_disabled() {
        assert_eq!(
            authorize(routes::PROC_RUN, None, ADMIN, Some(PUBLIC), false),
            AuthOutcome::Denied
        );
        assert_eq!(
            authorize(routes::PROC_RUN, Some(PUBLIC), ADMIN, Some(PUBLIC), false),
            AuthOutcome::Denied
        );
    }

    #[test]
    fn no_token_is_denied() {
        assert_eq!(
            authorize(routes::SPAWN_SESSION, None, ADMIN, Some(PUBLIC), false),
            AuthOutcome::Denied
        );
    }

    #[test]
    fn wrong_token_is_denied() {
        assert_eq!(
            authorize(
                routes::SPAWN_SESSION,
                Some("nope"),
                ADMIN,
                Some(PUBLIC),
                false
            ),
            AuthOutcome::Denied
        );
    }

    #[test]
    fn scoped_tier_disabled_when_no_public_token() {
        // Without a configured public token, only the admin token works —
        // the scoped secret string is meaningless.
        assert_eq!(
            authorize(routes::SPAWN_SESSION, Some(PUBLIC), ADMIN, None, false),
            AuthOutcome::Denied
        );
        assert_eq!(
            authorize(routes::SPAWN_SESSION, Some(ADMIN), ADMIN, None, false),
            AuthOutcome::Admin
        );
    }

    #[test]
    fn empty_public_token_does_not_enable_scoped_tier() {
        // An empty presented token must not match an empty configured one.
        assert_eq!(
            authorize(routes::SPAWN_SESSION, Some(""), ADMIN, Some(""), false),
            AuthOutcome::Denied
        );
    }

    /// Share links and decision assets are opened in a browser with no token.
    /// Before `is_tokenless` existed, `/decision_asset/` was on the scoped
    /// whitelist but a tokenless request was denied ahead of that check — so
    /// the URL-mode elicitation link answered 401 (reproduced against a live
    /// `fleet serve --token X`).
    #[test]
    fn capability_paths_need_no_token() {
        for p in [
            "/share/AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_abcde",
            "/decision_asset/0b4f-uuid/q0/index.html",
        ] {
            assert_eq!(
                authorize(p, None, ADMIN, Some(PUBLIC), false),
                AuthOutcome::Capability,
                "{p} must be reachable without a token"
            );
            // An unrelated token does not turn the capability into a denial.
            assert_eq!(
                authorize(p, Some("stale"), ADMIN, None, false),
                AuthOutcome::Capability
            );
            assert_eq!(
                authorize(p, Some(ADMIN), ADMIN, None, false),
                AuthOutcome::Admin
            );
        }
    }

    /// The tokenless set must stay exactly the capability prefixes: the share
    /// management routes and the artifact store itself still need the admin
    /// token, and none of them is on the scoped whitelist either.
    #[test]
    fn tokenless_set_does_not_leak_to_neighbouring_routes() {
        for p in [
            routes::ARTIFACTS,
            routes::ARTIFACT,
            routes::ARTIFACT_BLOB,
            routes::ARTIFACT_SHARES,
            routes::ARTIFACT_SHARE_CREATE,
            routes::ARTIFACT_SHARE_REVOKE,
            "/share",
            "/sharex/abc",
            "/decision_asset",
            "/decision_assets",
        ] {
            assert!(!routes::is_tokenless(p), "{p} must not be tokenless");
            assert_eq!(
                authorize(p, None, ADMIN, Some(PUBLIC), false),
                AuthOutcome::Denied,
                "{p} must still be denied without a token"
            );
        }
        for p in [
            routes::ARTIFACT_SHARES,
            routes::ARTIFACT_SHARE_CREATE,
            routes::ARTIFACT_SHARE_REVOKE,
        ] {
            assert!(!routes::is_public(p), "{p} is admin-only");
            assert_eq!(
                authorize(p, Some(PUBLIC), ADMIN, Some(PUBLIC), false),
                AuthOutcome::Denied
            );
        }
    }

    #[test]
    fn empty_admin_token_never_matches() {
        assert_eq!(
            authorize(routes::SPAWN_SESSION, Some(""), "", Some(PUBLIC), false),
            AuthOutcome::Denied
        );
    }
}
