//! The names that often hold secrets. The gateway is built from this file
//! too (`crates/gateway/src/lib.rs`), so the policy and the gateway can't
//! differ on a name: what the policy asks about as one file, the gateway
//! leaves out of a directory.

/// Whether a file or directory with this name often holds secrets.
pub(crate) fn may_hold_secret(name: &str) -> bool {
    const NAMES: [&str; 25] = [
        ".aws",
        ".azure",
        ".boto",
        ".docker",
        ".dockercfg",
        ".git",
        ".git-credentials",
        ".gnupg",
        ".htpasswd",
        ".kube",
        ".netrc",
        ".npmrc",
        ".pgpass",
        ".pypirc",
        ".s3cfg",
        ".ssh",
        ".vault-token",
        "_netrc",
        "application_default_credentials.json",
        "id_dsa",
        // Not all that start so: `secret.py` is a source file.
        "secret",
        "secret.json",
        "secret.toml",
        "secret.yaml",
        "secret.yml",
    ];
    const STARTS: [&str; 7] = [
        ".env",
        "credentials",
        "id_ecdsa",
        "id_ed25519",
        "id_rsa",
        "kubeconfig",
        "secrets",
    ];
    const ENDS: [&str; 12] = [
        ".env",
        ".jks",
        ".kdbx",
        ".key",
        ".keystore",
        ".p12",
        ".p8",
        ".pem",
        ".pfx",
        ".ppk",
        ".tfstate",
        ".tfvars",
    ];
    /// Of the keys that a cloud gives as JSON.
    const JSON: [&str; 2] = ["client_secret", "service-account"];
    let name = name.to_lowercase();
    NAMES.contains(&name.as_str())
        || STARTS.iter().any(|s| name.starts_with(s))
        || ENDS.iter().any(|e| name.ends_with(e))
        || name.ends_with(".json") && JSON.iter().any(|s| name.starts_with(s))
}
