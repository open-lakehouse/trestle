//! **Apps**: how a service module runs as a Databricks App (see
//! [`Provides::app`](crate::Provides::app)).
//!
//! An [`AppSpec`] is what the environment's asset bundle needs to deploy the module in a
//! workspace: the app's name, the command its `app.yaml` runs, its environment, and the
//! workspace resources it is granted (a Lakebase database, secrets, Unity Catalog volumes).
//! It is plain data, so a `module.yaml` can declare it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// How a module runs as a Databricks App (see the [module docs](self)).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSpec {
    /// The app's name in the workspace, and its key in the bundle: 2 to 30 lowercase letters,
    /// digits and `-` (e.g. `factory-server`).
    pub name: String,
    /// What the app's page in the workspace says it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// What `app.yaml` runs, in the app's source directory.
    pub command: Vec<String>,
    /// The environment `app.yaml` sets. A value may read the platform's variables
    /// (`$DATABRICKS_HOST`); never a secret.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The secrets the app reads, each from the bundle's secret scope.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<AppSecret>,
    /// How it is granted the database its `relational_db` demand binds, when that is a
    /// Lakebase database on the app's own workspace. `None` binds no database resource.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<AppDatabase>,
    /// The Unity Catalog volumes it is granted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<AppVolume>,
    /// The user authorization scopes it asks for (`sql`, …): with one, the Apps proxy forwards
    /// each caller's own token.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_api_scopes: Vec<String>,
    /// The files to put in the app's source directory before deploying it, such as a build
    /// artifact: the bundle uploads the directory as it is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<AppFile>,
}

/// A secret an app reads (see [`AppSpec::secrets`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSecret {
    /// The variable it is read into.
    pub env: String,
    /// Its key in the bundle's secret scope.
    pub key: String,
}

/// The database resource an app is granted (see [`AppSpec::database`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppDatabase {
    /// The resource's name within the app.
    #[serde(default = "default_database_resource")]
    pub resource: String,
    /// What the app may do with it.
    #[serde(default = "default_database_permission")]
    pub permission: String,
}

impl Default for AppDatabase {
    fn default() -> Self {
        AppDatabase {
            resource: default_database_resource(),
            permission: default_database_permission(),
        }
    }
}

fn default_database_resource() -> String {
    "database".into()
}

fn default_database_permission() -> String {
    "CAN_CONNECT_AND_CREATE".into()
}

/// A Unity Catalog volume an app is granted (see [`AppSpec::volumes`]). The bundle creates it
/// as a managed volume when it doesn't exist.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppVolume {
    /// The resource's name within the app, and the volume's key in the bundle.
    pub resource: String,
    /// The catalog it is in.
    pub catalog: String,
    /// The schema it is in.
    pub schema: String,
    /// Its name.
    pub name: String,
    /// What the app may do with it: `READ_VOLUME` or `WRITE_VOLUME`.
    #[serde(default = "default_volume_permission")]
    pub permission: String,
    /// The variable its path is read into, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
}

fn default_volume_permission() -> String {
    "READ_VOLUME".into()
}

/// A file an app's source directory must hold before it is deployed (see
/// [`AppSpec::files`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppFile {
    /// Its path in the source directory.
    pub path: String,
    /// How to make it (a build command, where to copy it from).
    pub how: String,
}

impl AppSpec {
    /// Whether [`name`](Self::name) is a valid app name.
    pub fn has_valid_name(&self) -> bool {
        let n = self.name.as_bytes();
        (2..=30).contains(&n.len())
            && n[0].is_ascii_lowercase()
            && n.iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
            && !self.name.ends_with('-')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_names_follow_the_workspace_rule() {
        let named = |name: &str| AppSpec {
            name: name.into(),
            ..AppSpec::default()
        };
        assert!(named("factory-server").has_valid_name());
        assert!(!named("Factory").has_valid_name());
        assert!(!named("x").has_valid_name());
        assert!(!named("trailing-").has_valid_name());
    }

    #[test]
    fn a_database_grant_defaults_to_connect_and_create() {
        let db: AppDatabase = serde_json::from_str("{}").unwrap();
        assert_eq!(db, AppDatabase::default());
        assert_eq!(db.permission, "CAN_CONNECT_AND_CREATE");
    }
}
