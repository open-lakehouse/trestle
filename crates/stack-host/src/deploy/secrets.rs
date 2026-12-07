//! The deployed functions' secrets (the manifest's per-function `secrets`) a branch is
//! missing, each with the command that sets it. A secret the release marks optional
//! (`optionalSecrets`, with what needs it) or deploy.toml lists in `optional_secrets` is noted,
//! not counted as missing. Secrets are set once per branch, never in
//! neon.ts: `neon deploy` only writes the env neon.ts declares, and child branches inherit
//! their parent's.

use std::path::Path;

use olai_stack_runtime::neon::NeonControl;
use olai_stack_topology::{DeployConfig, DistributionManifest};

use super::Log;

/// A secret a function on the branch lacks.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
// The name TypeScript sees (the Rust one would shadow a global); JSON carries no type name.
#[serde(rename = "MissingSecret")]
#[serde(rename_all = "camelCase")]
pub struct Missing {
    /// The function (slug).
    pub function: String,
    /// The secret's name.
    pub secret: String,
    /// The release marks it optional, or deploy.toml lists it in `optional_secrets`.
    pub optional: bool,
    /// What needs it, when the release marks it optional.
    pub why: Option<String>,
    /// The function isn't deployed on the branch at all.
    pub undeployed: bool,
}

/// What the branch lacks, in deploy order.
pub async fn check(
    neon: &dyn NeonControl,
    project: &str,
    branch: &str,
    config: &DeployConfig,
    manifest: &DistributionManifest,
) -> anyhow::Result<Vec<Missing>> {
    let mut missing = Vec::new();
    for slug in config.deployed(manifest)? {
        let secrets = &manifest.functions[slug].secrets;
        if secrets.is_empty() {
            continue;
        }
        let optional = config.settings(slug).optional_secrets;
        let released = &manifest.functions[slug].optional_secrets;
        let have = neon.function_env(project, branch, slug).await?;
        for secret in secrets {
            if have.as_ref().is_some_and(|h| h.contains(secret)) {
                continue;
            }
            missing.push(Missing {
                function: slug.to_owned(),
                secret: secret.clone(),
                optional: optional.contains(secret) || released.contains_key(secret),
                why: released.get(secret).cloned(),
                undeployed: have.is_none(),
            });
        }
    }
    Ok(missing)
}

/// The command that sets `m` on the branch: a redeploy of the function's source with the value
/// (`neon deploy` keeps env it doesn't declare).
pub fn set_command(m: &Missing, project: &str, branch: &str, source: &Path) -> String {
    format!(
        "neon functions deploy {} --project-id {} --branch {} --src {} --no-bundle --env {}=<value>",
        m.function,
        shell_quote(project),
        shell_quote(branch),
        shell_quote(&source.display().to_string()),
        m.secret
    )
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:@".contains(c))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// Log the report; whether any required secret is missing. `source` gives a function's source
/// directory, for the commands.
pub fn report(
    missing: &[Missing],
    project: &str,
    branch: &str,
    source: impl Fn(&str) -> std::path::PathBuf,
    log: Log<'_>,
) -> bool {
    let required = missing.iter().filter(|m| !m.optional).count();
    for m in missing {
        let note = if m.undeployed {
            " (the function isn't deployed yet)"
        } else {
            ""
        };
        match (m.optional, &m.why) {
            (false, _) => log(&format!(
                "  missing: {} needs {}{note}",
                m.function, m.secret
            )),
            (true, Some(why)) => log(&format!(
                "  optional: {} can use {} (only {why} needs it){note}",
                m.function, m.secret
            )),
            (true, None) => log(&format!(
                "  optional: {} can use {} (deploy.toml's `optional_secrets`){note}",
                m.function, m.secret
            )),
        }
        // An optional one gets its command too: setting it is how the feature is turned on.
        log(&format!(
            "    {}",
            set_command(m, project, branch, &source(&m.function))
        ));
    }
    if required == 0 {
        log(&format!("→ secrets on {branch}: none missing"));
    } else {
        log(&format!("→ secrets on {branch}: {required} missing"));
    }
    required > 0
}
