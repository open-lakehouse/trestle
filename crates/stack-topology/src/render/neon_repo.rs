//! A Neon deploy repository's files: what `trestle init` writes, and what the Neon renderer
//! puts under the bundle's [`NeonDeploy::dir`] for the plan's release and functions. Both
//! take them from [`deploy_repo_files`], so there is one copy of the templates
//! (`templates/hosted/neon/`).
//!
//! The repository holds a `deploy.toml` (the [deploy config](crate::deploy_config)), a
//! `neon.ts` that spreads the `.trestle/release.ts` `trestle deploy` writes, a `package.json`
//! pinning the Neon CLI and `@neon/config`, a `.gitignore`, and a workflow that installs
//! trestle from its release tarball (sha256 checked) and runs `trestle deploy`. The workflow's
//! checkout doesn't persist its token: the job never pushes, and `npm install` runs package
//! scripts. Pure, like the rest of rendering.

use crate::deploy_config::DEPLOY_CONFIG_FILE;
use crate::neon_deploy::NeonDeploy;
use crate::render::output::OutputFile;

/// The Neon CLI version `package.json` pins.
pub const NEON_CLI_VERSION: &str = "8.16.0";

/// The `@neon/config` version `package.json` pins.
pub const NEON_CONFIG_VERSION: &str = "1.10.0";

const NEON_TS: &str = include_str!("../../templates/hosted/neon/neon.ts");
const PACKAGE_JSON: &str = include_str!("../../templates/hosted/neon/package.json");
const GITIGNORE: &str = include_str!("../../templates/hosted/neon/gitignore");
const WORKFLOW: &str = include_str!("../../templates/hosted/neon/deploy.yml");

/// The workflow's path in a deploy repository.
pub const DEPLOY_WORKFLOW_FILE: &str = ".github/workflows/deploy.yml";

/// What a deploy repository's files are made from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeployRepo<'a> {
    /// `deploy.toml`'s text.
    pub config: &'a str,
    /// A name to make the npm package's name from (see [`package_name`]).
    pub name: &'a str,
    /// The trestle release the workflow installs; the latest when `None`.
    pub trestle_version: Option<&'a str>,
}

/// A deploy repository's files, as paths relative to its root and their contents:
/// `deploy.toml`, `neon.ts`, `package.json`, `.gitignore` and the workflow.
pub fn deploy_repo_files(repo: &DeployRepo<'_>) -> Vec<(&'static str, String)> {
    vec![
        (DEPLOY_CONFIG_FILE, repo.config.to_owned()),
        ("neon.ts", NEON_TS.to_owned()),
        (
            "package.json",
            PACKAGE_JSON
                .replace("{{name}}", &package_name(repo.name))
                .replace("{{neon_config}}", NEON_CONFIG_VERSION)
                .replace("{{neon}}", NEON_CLI_VERSION),
        ),
        (".gitignore", GITIGNORE.to_owned()),
        (
            DEPLOY_WORKFLOW_FILE,
            WORKFLOW.replace(
                "{{trestle_version}}",
                repo.trestle_version.unwrap_or_default(),
            ),
        ),
    ]
}

/// The files of `deploy`'s repository, under its [`dir`](NeonDeploy::dir); `env_name` names the
/// npm package.
pub fn neon_repo_files(deploy: &NeonDeploy, env_name: &str) -> Vec<OutputFile> {
    let config = deploy.deploy_config_file();
    deploy_repo_files(&DeployRepo {
        config: &config,
        name: env_name,
        trestle_version: deploy.trestle_version.as_deref(),
    })
    .into_iter()
    .map(|(path, contents)| OutputFile::plain(format!("{}/{path}", deploy.dir), contents))
    .collect()
}

/// An npm package name from `name` (an environment's, or a directory's):
/// lowercased, every character but ASCII letters, digits and `-` turned into `-`, trimmed of
/// `-`; `lakehouse` when nothing is left.
pub fn package_name(name: &str) -> String {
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

    #[test]
    fn the_workflow_pins_trestle_when_told() {
        let files = |trestle_version| {
            deploy_repo_files(&DeployRepo {
                config: "schema = 1\n",
                name: "My Deploy",
                trestle_version,
            })
        };
        let pinned = files(Some("0.0.45"));
        let paths: Vec<_> = pinned.iter().map(|(p, _)| *p).collect();
        assert_eq!(
            paths,
            [
                "deploy.toml",
                "neon.ts",
                "package.json",
                ".gitignore",
                DEPLOY_WORKFLOW_FILE
            ]
        );
        assert_eq!(pinned[0].1, "schema = 1\n");
        assert!(pinned[2].1.contains(r#""name": "my-deploy""#));
        let workflow = &pinned[4].1;
        assert!(
            workflow.contains(r#"TRESTLE_VERSION: "0.0.45""#),
            "{workflow}"
        );
        assert!(
            workflow.contains(r#"trestle deploy "$BRANCH""#),
            "{workflow}"
        );
        assert!(!workflow.contains("{{trestle_version}}"), "{workflow}");
        let latest = files(None);
        assert!(latest[4].1.contains(r#"TRESTLE_VERSION: """#));
    }
}
