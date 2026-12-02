use anyhow::Result;

pub const ENV_VAR: &str = "FACTORDB_TOKEN";
pub const KEYCHAIN_SERVICE: &str = "factordb";

/// Where the token came from, for the startup message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Env,
    Keychain,
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::Env => write!(f, "${ENV_VAR}"),
            Source::Keychain => write!(f, "the macOS Keychain (service \"{KEYCHAIN_SERVICE}\")"),
        }
    }
}

/// The environment wins so a server can inject the token without a keychain.
pub fn find() -> Result<Option<(String, Source)>> {
    if let Some(token) = from_env(std::env::var(ENV_VAR).ok()) {
        return Ok(Some((token, Source::Env)));
    }
    Ok(from_keychain()?.map(|token| (token, Source::Keychain)))
}

fn from_env(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

#[cfg(target_os = "macos")]
fn from_keychain() -> Result<Option<String>> {
    use anyhow::{bail, Context};
    use std::process::Command;

    let output = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", KEYCHAIN_SERVICE, "-w"])
        .output()
        .context("could not run /usr/bin/security")?;
    // Exit status 44 is errSecItemNotFound: no token stored, which is not an error.
    match output.status.code() {
        Some(0) => Ok(from_env(Some(String::from_utf8(output.stdout)?))),
        Some(44) => Ok(None),
        _ => bail!(
            "reading the Keychain failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

#[cfg(not(target_os = "macos"))]
fn from_keychain() -> Result<Option<String>> {
    Ok(None)
}

pub fn missing_message() -> String {
    format!(
        "no factordb token found, so reports would be anonymous.\n\
         Store one in the macOS Keychain with\n    \
         security add-generic-password -U -s {KEYCHAIN_SERVICE} -a \"$USER\" -w\n\
         (it prompts for the token), or set {ENV_VAR}.\n\
         Pass --anonymous to report without credit."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_value_is_trimmed_and_blank_ignored() {
        assert_eq!(from_env(Some(" abc \n".into())), Some("abc".into()));
        assert_eq!(from_env(Some("  ".into())), None);
        assert_eq!(from_env(None), None);
    }
}
