//! **The Databricks asset bundle**: how an environment's Databricks Apps are deployed to their
//! workspace (see `docs/hosting.md`, "Rendering per place").
//!
//! When a selection hosts a module as an app ([`HostedConnection::App`]), the plan resolves a
//! [`DatabricksBundle`] ([`StackFacts::databricks_bundle`]). The renderer
//! ([`render::databricks_bundle`](crate::render::databricks_bundle)) turns it into a bundle
//! under [`DATABRICKS_BUNDLE_DIR`]: `databricks.yml` with one `apps` resource per app and the
//! volumes they bind, each app's `app.yaml` in its source directory, and a `.gitignore` for
//! the files the user drops in. One README step validates, deploys and starts it with the
//! Databricks CLI.
//!
//! The workspace it deploys to is the environment's Databricks site, bound by a CLI profile
//! ([`DatabricksSite::profile`], `[context.databricks]` in `env.toml`). Trestle renders the
//! bundle and its steps; deploying it is the user's (or a host's) call.
//!
//! [`HostedConnection::App`]: crate::HostedConnection::App
//! [`StackFacts::databricks_bundle`]: crate::StackFacts::databricks_bundle

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::catalog::app::AppSpec;
use crate::catalog::module::{HostedApp, ModuleId};

/// The directory the bundle is rendered into, relative to the environment's root.
pub const DATABRICKS_BUNDLE_DIR: &str = "databricks";

/// The Databricks workspace an environment deploys its apps to (`[context.databricks]`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabricksSite {
    /// The Databricks CLI profile (`~/.databrickscfg`) the bundle deploys with. `None` leaves it
    /// to the CLI's own default (`DATABRICKS_CONFIG_PROFILE`, the `DEFAULT` profile, or
    /// `DATABRICKS_HOST` and a token).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

/// The asset bundle that deploys an environment's apps (see the [module docs](self)).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DatabricksBundle {
    /// The bundle's name (`trestle_<env>`): the prefix of what it deploys in the workspace, so it
    /// stays stable across deploys.
    pub name: String,
    /// Where it is rendered (see [`DATABRICKS_BUNDLE_DIR`]).
    pub dir: String,
    /// The CLI profile it deploys with (see [`DatabricksSite::profile`]).
    pub profile: Option<String>,
    /// The Lakebase project the apps' databases are in, by default.
    pub lakebase_project: String,
    /// The secret scope the apps' secrets are in, by default.
    pub secret_scope: String,
    /// The apps it deploys, by name.
    pub apps: Vec<BundleApp>,
}

/// One app of a [`DatabricksBundle`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BundleApp {
    /// The module it runs.
    pub module: ModuleId,
    /// The app's resource key in `databricks.yml`: its name with `-` as `_`.
    pub key: String,
    /// How it runs (see [`AppSpec`]).
    pub spec: AppSpec,
    /// The Lakebase database it is granted, by name.
    pub database: Option<String>,
}

impl DatabricksBundle {
    /// Whether any app is granted a Lakebase database: the bundle then has the Lakebase
    /// variables.
    pub fn uses_lakebase(&self) -> bool {
        self.apps.iter().any(|a| a.database.is_some())
    }

    /// Whether any app reads a secret: the bundle then has the secret scope variable.
    pub fn uses_secrets(&self) -> bool {
        self.apps.iter().any(|a| !a.spec.secrets.is_empty())
    }
}

/// The bundle that deploys `apps` for the environment `env_name` to `site`; `None` without apps.
pub(crate) fn resolve(
    env_name: &str,
    site: Option<&DatabricksSite>,
    apps: &BTreeMap<String, HostedApp>,
) -> Option<DatabricksBundle> {
    if apps.is_empty() {
        return None;
    }
    let mut apps: Vec<BundleApp> = apps
        .iter()
        .map(|(module, app)| BundleApp {
            module: ModuleId::from(module.as_str()),
            key: app.spec.name.replace('-', "_"),
            spec: app.spec.clone(),
            database: app.database.as_ref().map(|(name, _)| name.clone()),
        })
        .collect();
    apps.sort_by(|a, b| a.spec.name.cmp(&b.spec.name));
    let env = slug(env_name);
    Some(DatabricksBundle {
        name: format!("trestle_{}", env.replace('-', "_")),
        dir: DATABRICKS_BUNDLE_DIR.into(),
        profile: site.and_then(|s| s.profile.clone()),
        lakebase_project: format!("trestle-{env}"),
        secret_scope: format!("trestle-{env}"),
        apps,
    })
}

/// `name` lowercased, with every character but ASCII letters, digits and `-` as `-`, trimmed
/// of `-`; `env` when nothing is left.
fn slug(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let s = s.trim_matches('-');
    if s.is_empty() { "env".into() } else { s.into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str) -> HostedApp {
        HostedApp {
            spec: AppSpec {
                name: name.into(),
                command: vec!["./server".into()],
                ..AppSpec::default()
            },
            ..HostedApp::default()
        }
    }

    #[test]
    fn no_apps_no_bundle() {
        assert_eq!(resolve("x", None, &BTreeMap::new()), None);
    }

    #[test]
    fn the_bundle_is_named_after_the_environment() {
        let apps = BTreeMap::from([("factory".to_string(), app("factory-server"))]);
        let site = DatabricksSite {
            profile: Some("work".into()),
        };
        let bundle = resolve("My Env", Some(&site), &apps).unwrap();
        assert_eq!(bundle.name, "trestle_my_env");
        assert_eq!(bundle.lakebase_project, "trestle-my-env");
        assert_eq!(bundle.profile.as_deref(), Some("work"));
        assert_eq!(bundle.apps[0].key, "factory_server");
        assert!(!bundle.uses_lakebase() && !bundle.uses_secrets());
    }
}
