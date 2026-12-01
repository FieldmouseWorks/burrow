//! The one list of credential variables a child must not inherit: every
//! engine plugin and wrapper strips from these, never a copy of its own.
//! (`modules/github.nix`'s App environment blanks the same GitHub tokens.)

/// GitHub credentials, and the socket that mints them: no sandboxed engine
/// run reads or forwards any of these.
pub const FORBIDDEN_GITHUB_ENV: &[&str] = &[
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN_SOCKET",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
];

/// Every variable that carries an Anthropic credential: the API's
/// ([`ANTHROPIC_API_ENV`]) then the subscription login's
/// ([`ANTHROPIC_LOGIN_ENV`]). No other engine's child gets any of them.
pub const FORBIDDEN_ANTHROPIC_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
];

/// The variables that carry an API credential, which bill the API.
pub const ANTHROPIC_API_ENV: &[&str] = FORBIDDEN_ANTHROPIC_ENV.split_at(3).0;

/// The variables that carry the subscription's login.
pub const ANTHROPIC_LOGIN_ENV: &[&str] = FORBIDDEN_ANTHROPIC_ENV.split_at(3).1;

#[cfg(test)]
mod tests {
    use super::*;

    // The engines strip whatever these say, so these are what's pinned:
    // every name, GitHub's enterprise token and all six of Anthropic's.
    #[test]
    fn the_lists_name_every_credential() {
        assert_eq!(
            FORBIDDEN_GITHUB_ENV,
            [
                "GH_TOKEN",
                "GITHUB_TOKEN",
                "GH_TOKEN_SOCKET",
                "GH_ENTERPRISE_TOKEN",
                "GITHUB_ENTERPRISE_TOKEN"
            ]
        );
        assert_eq!(
            ANTHROPIC_API_ENV,
            [
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_AUTH_TOKEN",
                "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR"
            ]
        );
        assert_eq!(
            ANTHROPIC_LOGIN_ENV,
            [
                "CLAUDE_CODE_OAUTH_TOKEN",
                "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
                "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR"
            ]
        );
        assert_eq!(FORBIDDEN_ANTHROPIC_ENV.len(), 6);
    }
}
