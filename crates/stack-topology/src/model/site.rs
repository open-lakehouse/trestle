//! **Sites**: the places outside the orchestrator that host an environment's modules or
//! resources (see `docs/hosting.md`).
//!
//! A site is a cloud with an identity: one Neon branch, one Databricks workspace, one cloud
//! account's managed services. Its [`SiteId`] is the cloud's id (`neon`, `databricks`, `aws`,
//! `azure`, or `""` for an unnamed one) and, when an environment uses more than one site of the
//! same cloud, a name telling them apart. Most environments have one site per cloud, so the
//! name is usually absent.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Which site a hosted module or resource is on (see the [module docs](self)).
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SiteId {
    /// The cloud it belongs to (`"neon"`, `"databricks"`, `"aws"`, …), or `""` for an unnamed
    /// one.
    pub cloud: String,
    /// The name of this site among the cloud's (a branch's, a workspace's, an account's), when
    /// the environment names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl SiteId {
    /// The unnamed site of `cloud`.
    pub fn of(cloud: impl Into<String>) -> Self {
        Self {
            cloud: cloud.into(),
            name: None,
        }
    }

    /// The site `name` of `cloud`.
    pub fn named(cloud: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            cloud: cloud.into(),
            name: Some(name.into()),
        }
    }

    /// The key its group in the environment graph has: the cloud's id for its unnamed site,
    /// `<cloud>:<name>` for a named one.
    pub fn key(&self) -> String {
        match &self.name {
            None => self.cloud.clone(),
            Some(name) => format!("{}:{name}", self.cloud),
        }
    }

    /// The name its group is shown under: the cloud's
    /// [display name](crate::cloud_display_name), followed by the site's name in parentheses
    /// when it has one (`Neon (staging)`).
    pub fn display_name(&self) -> String {
        let cloud = crate::cloud_display_name(&self.cloud);
        match &self.name {
            None => cloud.to_string(),
            Some(name) => format!("{cloud} ({name})"),
        }
    }
}

impl fmt::Display for SiteId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.key())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unnamed_site_keys_by_its_cloud() {
        let site = SiteId::of("neon");
        assert_eq!(site.key(), "neon");
        assert_eq!(site.display_name(), "Neon");
        assert_eq!(SiteId::of("").display_name(), "Hosted");
    }

    #[test]
    fn named_site_keys_by_cloud_and_name() {
        let site = SiteId::named("databricks", "prod");
        assert_eq!(site.to_string(), "databricks:prod");
        assert_eq!(site.display_name(), "Databricks (prod)");
    }
}
