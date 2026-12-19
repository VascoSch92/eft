//! The names that often hold secrets. The gateway is built from this file
//! too (`crates/gateway/src/lib.rs`), so the policy and the gateway can't
//! differ on a name: what the policy asks about as one file, the gateway
//! leaves out of a directory.

/// Whether a file or directory with this name often holds secrets.
pub(crate) fn may_hold_secret(name: &str) -> bool {
    const NAMES: [&str; 7] = [
        ".aws",
        ".git",
        ".git-credentials",
        ".gnupg",
        ".netrc",
        ".npmrc",
        ".ssh",
    ];
    const STARTS: [&str; 6] = [
        ".env",
        "credentials",
        "id_ecdsa",
        "id_ed25519",
        "id_rsa",
        "secrets",
    ];
    const ENDS: [&str; 4] = [".key", ".p12", ".pem", ".pfx"];
    let name = name.to_lowercase();
    NAMES.contains(&name.as_str())
        || STARTS.iter().any(|s| name.starts_with(s))
        || ENDS.iter().any(|e| name.ends_with(e))
}
