//! The Neon deploy repository's files (see [`neon_deploy`](crate::neon_deploy)): what
//! `luminescent init` writes, for the plan's release and functions.
//!
//! `neon.ts`, `package.json`, `.gitignore` and the workflow are luminescent-lakehouse's
//! `crates/migrate/templates/` at commit [`LUMINESCENT_COMMIT`], with `init`'s substitutions,
//! except that the workflow's checkout doesn't persist its token (`persist-credentials: false`:
//! the job never pushes, and `npm install` runs package scripts), and that they name the
//! deploy config `deploy.toml`, not `luminescent.toml`; `deploy.toml` is
//! [`NeonDeploy::deploy_config_file`]. Pure, like the rest of rendering.

use crate::deploy_config::DEPLOY_CONFIG_FILE;
use crate::neon_deploy::{DEFAULT_RELEASE_REPOSITORY, NeonDeploy};
use crate::render::output::OutputFile;

/// The luminescent-lakehouse commit the templates, and the `neon` and `@neon/config` pins, are
/// copied from (its `crates/migrate/templates/` and root `package.json`).
pub const LUMINESCENT_COMMIT: &str = "9b8c882dba683c41303a55ee911f3bd68a067e40";

/// The Neon CLI version `package.json` pins (luminescent-lakehouse's, at [`LUMINESCENT_COMMIT`]).
pub const NEON_CLI_VERSION: &str = "8.16.0";

/// The `@neon/config` version `package.json` pins (luminescent-lakehouse's, at
/// [`LUMINESCENT_COMMIT`]).
pub const NEON_CONFIG_VERSION: &str = "1.10.0";

const NEON_TS: &str = include_str!("../../templates/hosted/neon/neon.ts");
const PACKAGE_JSON: &str = include_str!("../../templates/hosted/neon/package.json");
const GITIGNORE: &str = include_str!("../../templates/hosted/neon/gitignore");
const WORKFLOW: &str = include_str!("../../templates/hosted/neon/deploy.yml");

/// The files of `deploy`'s repository, under its [`dir`](NeonDeploy::dir); `env_name` names the
/// npm package.
pub fn neon_repo_files(deploy: &NeonDeploy, env_name: &str) -> Vec<OutputFile> {
    let at = |path: &str| format!("{}/{path}", deploy.dir);
    let repository = deploy
        .repository
        .as_deref()
        .unwrap_or(DEFAULT_RELEASE_REPOSITORY);
    vec![
        OutputFile::plain(at(DEPLOY_CONFIG_FILE), deploy.deploy_config_file()),
        OutputFile::plain(at("neon.ts"), NEON_TS),
        OutputFile::plain(
            at("package.json"),
            PACKAGE_JSON
                .replace("{{name}}", &package_name(env_name))
                .replace("{{neon_config}}", NEON_CONFIG_VERSION)
                .replace("{{neon}}", NEON_CLI_VERSION),
        ),
        OutputFile::plain(at(".gitignore"), GITIGNORE),
        OutputFile::plain(
            at(".github/workflows/deploy.yml"),
            WORKFLOW.replace("{{repository}}", repository),
        ),
    ]
}

/// An npm package name from `name`, as `luminescent init` makes one from its directory:
/// lowercased, every character but ASCII letters, digits and `-` turned into `-`, trimmed of
/// `-`; `lakehouse` when nothing is left.
fn package_name(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let name = name.trim_matches('-');
    if name.is_empty() {
        "lakehouse".into()
    } else {
        name.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_names_are_npm_names() {
        assert_eq!(package_name("neon-hybrid"), "neon-hybrid");
        assert_eq!(package_name("My Lake_house"), "my-lake-house");
        assert_eq!(package_name("__"), "lakehouse");
    }
}
