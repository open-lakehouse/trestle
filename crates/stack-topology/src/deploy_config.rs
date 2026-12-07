//! The deploy config: a deploy repository's `deploy.toml`, which pins the release it deploys
//! and configures how. The deploy engine reads it, and trestle's Neon renderer writes one
//! ([`NeonDeploy::deploy_config`](crate::NeonDeploy::deploy_config)).
//!
//! ```toml
//! schema = 1
//! functions = ["headwaters", "authz", "unitycatalog"]
//!
//! [release]
//! version = "0.0.8"
//! repository = "example-org/example-distribution"
//!
//! [neon]
//! project_id = "example-project-12345678"
//!
//! [web]
//! origin = "https://auth.example.com"
//!
//! [function.unitycatalog]
//! optional_secrets = ["NEON_API_KEY"]
//!
//! [[branches]]
//! match = "@default"
//! protected = true
//!
//! [[branches]]
//! match = "preview/*"
//! parent = "staging"
//! ttl = "7d"
//! compute = { min_cu = 0.25, max_cu = 1, suspend_timeout = "5m" }
//! ```
//!
//! Its JSON Schema is `schema/deploy-config.v1.schema.json`, generated from these types.
//! Schema 1, and strict: an unknown key is an error, and any schema but
//! [`DEPLOY_CONFIG_SCHEMA`] is refused.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::deploy_check::{
    ContractError, check_origin, check_schema, check_slug, function_refs, is_github_name,
    is_version, parse_duration,
};
use crate::distribution::DistributionManifest;

/// The file, at the deploy repository's root.
pub const DEPLOY_CONFIG_FILE: &str = "deploy.toml";

/// The `schema` of the deploy config this crate reads.
pub const DEPLOY_CONFIG_SCHEMA: u32 = 1;

/// The branch rule matching the project's default branch.
pub const DEFAULT_BRANCH_MATCH: &str = "@default";

const FILE: &str = DEPLOY_CONFIG_FILE;

/// A parsed and checked `deploy.toml` (see the [module docs](self)).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(title = "deploy.toml, schema 1")]
pub struct DeployConfig {
    /// The file's schema: 1.
    #[schemars(range(min = 1, max = 1))]
    pub schema: u32,
    /// The functions to deploy, by slug; every function of the release when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub functions: Option<Vec<String>>,
    /// `[release]`.
    pub release: Release,
    /// `[neon]`.
    #[serde(default, skip_serializing_if = "Neon::is_empty")]
    pub neon: Neon,
    /// `[web]`.
    pub web: Web,
    /// `[function.<slug>]`: per-function settings, by slug.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub function: BTreeMap<String, FunctionSettings>,
    /// `[auth]`.
    #[serde(default, skip_serializing_if = "Auth::is_empty")]
    pub auth: Auth,
    /// `[[branches]]`: the branch policy, first match wins.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub branches: Vec<BranchRule>,
}

/// `[release]`: the release deployed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Release {
    /// Its version (`0.0.8`; a leading `v` is allowed).
    pub version: String,
    /// `owner/name` of the GitHub repository its assets are attached to; the distribution's
    /// own default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
}

impl Release {
    /// The version without a leading `v`.
    pub fn version(&self) -> &str {
        self.version.strip_prefix('v').unwrap_or(&self.version)
    }
}

/// `[neon]`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Neon {
    /// The Neon project; the deployer's (a flag, `NEON_PROJECT_ID`) when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

impl Neon {
    fn is_empty(&self) -> bool {
        self.project_id.is_none()
    }
}

/// `[web]`: where the sign-in pages are served.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Web {
    /// An `https://` origin, without a path or port.
    pub origin: String,
}

/// `[function.<slug>]`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FunctionSettings {
    /// The `aud` its tokens carry, in place of the release's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_resource: Option<String>,
    /// Non-secret env, over the release's. A value may refer to a deployed function's URL as
    /// `${<SLUG>_FUNCTION_URL}`, and to nothing else.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Release secrets this deployment can do without, beyond the ones the release itself
    /// marks optional ([`optional_secrets`](crate::distribution::DistributionFunction::optional_secrets)):
    /// a secrets check notes them instead of failing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional_secrets: Vec<String>,
}

/// `[auth]`: the sign-in setup on each branch, beyond what `[web]` implies.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    /// Trusted domains besides the web origin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_domains: Vec<String>,
    /// The public OAuth client of the distribution's CLI; the distribution's default when
    /// absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_client: Option<CliClient>,
}

impl Auth {
    fn is_empty(&self) -> bool {
        *self == Auth::default()
    }
}

/// A public OAuth client.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CliClient {
    /// Its name.
    pub name: String,
    /// Its redirect URIs.
    pub redirect_uris: Vec<String>,
}

/// `[[branches]]`: the policy for the branches it matches.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BranchRule {
    /// A glob over the branch name (`*` matches anything, `/` included), or `@default` for the
    /// project's default branch.
    #[serde(rename = "match")]
    pub pattern: String,
    /// The platform's branch protection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected: Option<bool>,
    /// The branch a missing one is created from; the project's default branch when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// How long it lives (`7d`, `12h`, `30m`): its expiry when a deploy creates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<String>,
    /// Its compute's autoscaling and suspend settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute: Option<Compute>,
}

/// `compute = { … }` of a branch rule.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Compute {
    /// The fewest compute units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_cu: Option<f64>,
    /// The most compute units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cu: Option<f64>,
    /// Idle time before it suspends (`5m`, `1h`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspend_timeout: Option<String>,
}

impl DeployConfig {
    /// Parse and check a `deploy.toml`. The schema is checked first, so a newer file fails on
    /// its schema rather than on a key this crate doesn't know.
    pub fn parse(text: &str) -> Result<Self, ContractError> {
        let syntax = |e: toml::de::Error| ContractError::Syntax {
            file: FILE,
            format: "TOML",
            message: e.to_string(),
        };
        let table: toml::Table = toml::from_str(text).map_err(syntax)?;
        let schema = table.get("schema");
        check_schema(
            FILE,
            schema.and_then(toml::Value::as_integer),
            schema.is_some(),
            DEPLOY_CONFIG_SCHEMA,
        )?;
        let config: Self = toml::from_str(text).map_err(|e| ContractError::Invalid {
            file: FILE,
            message: e.message().to_owned(),
        })?;
        config.validate().map_err(invalid)?;
        Ok(config)
    }

    /// Read and check the [`DEPLOY_CONFIG_FILE`] in `dir`.
    #[cfg(feature = "std-io")]
    pub fn load(dir: &std::path::Path) -> std::io::Result<Result<Self, ContractError>> {
        Ok(Self::parse(&std::fs::read_to_string(
            dir.join(DEPLOY_CONFIG_FILE),
        )?))
    }

    /// The TOML text.
    pub fn to_toml(&self) -> String {
        toml::to_string(self).expect("a DeployConfig serializes")
    }

    /// This config with `version` in place of the pinned release (e.g. a candidate built from
    /// the deploying commit), checked again.
    pub fn with_release(mut self, version: Option<&str>) -> Result<Self, ContractError> {
        if let Some(version) = version {
            self.release.version = version.to_owned();
            self.validate().map_err(invalid)?;
        }
        Ok(self)
    }

    /// The settings of `slug` (the defaults when it has no table).
    pub fn settings(&self, slug: &str) -> FunctionSettings {
        self.function.get(slug).cloned().unwrap_or_default()
    }

    /// The functions of `manifest` this deployment ships: [`functions`](Self::functions) (all
    /// of the release's when absent), each one in the release, with every function it
    /// [requires](crate::distribution::DistributionFunction::requires). Every
    /// `[function.<slug>]` must name one of the release's.
    pub fn deployed<'m>(
        &self,
        manifest: &'m DistributionManifest,
    ) -> Result<Vec<&'m str>, ContractError> {
        let known = || {
            manifest
                .functions
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        };
        let version = manifest.version();
        if let Some(slug) = self
            .function
            .keys()
            .find(|s| !manifest.functions.contains_key(*s))
        {
            return Err(invalid(format!(
                "`[function.{slug}]`: release {version} has no function '{slug}' (it has {})",
                known()
            )));
        }
        let deployed: Vec<&str> = match &self.functions {
            None => manifest.functions.keys().map(String::as_str).collect(),
            Some(list) => list
                .iter()
                .map(|slug| {
                    manifest
                        .functions
                        .get_key_value(slug)
                        .map(|(k, _)| k.as_str())
                        .ok_or_else(|| {
                            invalid(format!(
                                "`functions`: release {version} has no function '{slug}' (it \
                                 has {})",
                                known()
                            ))
                        })
                })
                .collect::<Result<_, _>>()?,
        };
        // A function without one it requires deploys, then fails: refuse the list first.
        let mut missing = Vec::new();
        let mut add = BTreeSet::new();
        for slug in &deployed {
            let left_out: Vec<&str> = manifest.functions[*slug]
                .requires
                .iter()
                .map(String::as_str)
                .filter(|r| !deployed.contains(r))
                .collect();
            if !left_out.is_empty() {
                missing.push(format!("{slug} requires {}", left_out.join(", ")));
                add.extend(left_out);
            }
        }
        if !missing.is_empty() {
            return Err(invalid(format!(
                "`functions`: {}, which the list leaves out (add {})",
                missing.join("; "),
                add.iter()
                    .map(|r| format!("\"{r}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        Ok(deployed)
    }

    fn validate(&self) -> Result<(), String> {
        if !is_version(self.release.version()) {
            return Err(format!(
                "`release.version` '{}' is not a version like 0.0.8",
                self.release.version
            ));
        }
        if let Some(repository) = &self.release.repository
            && !(repository.split('/').count() == 2 && repository.split('/').all(is_github_name))
        {
            return Err(format!(
                "`release.repository` '{repository}' is not `owner/name`"
            ));
        }
        if let Some(project) = &self.neon.project_id
            && (project.is_empty()
                || !project
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-'))
        {
            return Err(format!(
                "`neon.project_id` '{project}' is not a Neon project id"
            ));
        }
        check_origin(&self.web.origin).map_err(|e| format!("`web.origin`: {e}"))?;
        if let Some(functions) = &self.functions {
            let mut seen = BTreeSet::new();
            for slug in functions {
                check_slug(slug).map_err(|e| format!("`functions`: {e}"))?;
                if !seen.insert(slug) {
                    return Err(format!("`functions` lists '{slug}' twice"));
                }
            }
        }
        for (slug, settings) in &self.function {
            check_slug(slug).map_err(|e| format!("`[function.{slug}]`: {e}"))?;
            if let Some(resource) = &settings.oauth_resource {
                url::Url::parse(resource)
                    .map_err(|_| format!("`function.{slug}.oauth_resource` is not a URL"))?;
            }
            for (name, value) in &settings.env {
                function_refs(value).map_err(|e| format!("`function.{slug}.env.{name}`: {e}"))?;
            }
        }
        for domain in &self.auth.trusted_domains {
            url::Url::parse(domain)
                .map_err(|_| format!("`auth.trusted_domains`: '{domain}' is not a URL"))?;
        }
        if let Some(client) = &self.auth.cli_client {
            if client.name.is_empty() {
                return Err("`auth.cli_client.name` is empty".into());
            }
            if client.redirect_uris.is_empty() {
                return Err("`auth.cli_client.redirect_uris` is empty".into());
            }
        }
        let mut patterns = BTreeSet::new();
        for rule in &self.branches {
            let at = format!("`[[branches]]` '{}'", rule.pattern);
            if rule.pattern.is_empty() {
                return Err("a `[[branches]]` rule has an empty `match`".into());
            }
            if !patterns.insert(&rule.pattern) {
                return Err(format!("{at} appears twice"));
            }
            if rule.pattern.starts_with('@') && rule.pattern != DEFAULT_BRANCH_MATCH {
                return Err(format!(
                    "{at}: the only `@` match is `{DEFAULT_BRANCH_MATCH}`"
                ));
            }
            if let Some(ttl) = &rule.ttl {
                parse_duration(ttl).map_err(|e| format!("{at}: `ttl`: {e}"))?;
            }
            if let Some(compute) = &rule.compute {
                if let Some(timeout) = &compute.suspend_timeout {
                    parse_duration(timeout)
                        .map_err(|e| format!("{at}: `compute.suspend_timeout`: {e}"))?;
                }
                if [compute.min_cu, compute.max_cu]
                    .into_iter()
                    .flatten()
                    .any(|cu| cu.is_nan() || cu <= 0.0)
                {
                    return Err(format!("{at}: compute units must be positive"));
                }
                if let (Some(min), Some(max)) = (compute.min_cu, compute.max_cu)
                    && min > max
                {
                    return Err(format!("{at}: `compute.min_cu` is above `max_cu`"));
                }
            }
        }
        Ok(())
    }
}

fn invalid(message: impl Into<String>) -> ContractError {
    ContractError::Invalid {
        file: FILE,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::distribution::tests::shipping;

    const FULL: &str = r#"
schema = 1
functions = ["headwaters", "authz", "unitycatalog"]

[release]
version = "v0.0.8"
repository = "example-org/example-distribution"

[neon]
project_id = "example-project-12345678"

[web]
origin = "https://auth.example.com"

[function.unitycatalog]
oauth_resource = "https://uc.example.com"
env = { AUTHZ_URL = "${AUTHZ_FUNCTION_URL}" }
optional_secrets = ["NEON_API_KEY"]

[auth]
trusted_domains = ["http://localhost:4322"]
cli_client = { name = "my CLI", redirect_uris = ["http://127.0.0.1:9000/cb"] }

[[branches]]
match = "@default"
protected = true

[[branches]]
match = "preview/*"
parent = "staging"
ttl = "7d"
compute = { min_cu = 0.25, max_cu = 1, suspend_timeout = "5m" }
"#;

    fn with(edit: impl FnOnce(&mut toml::Table)) -> String {
        let mut table: toml::Table = toml::from_str(FULL).unwrap();
        edit(&mut table);
        toml::to_string(&table).unwrap()
    }

    fn refused(text: &str) -> String {
        DeployConfig::parse(text).unwrap_err().to_string()
    }

    #[test]
    fn every_key_parses_and_round_trips() {
        let config = DeployConfig::parse(FULL).unwrap();
        assert_eq!(config.release.version(), "0.0.8");
        assert_eq!(
            config.settings("unitycatalog").optional_secrets,
            ["NEON_API_KEY"]
        );
        assert_eq!(config.settings("authz"), FunctionSettings::default());
        assert_eq!(DeployConfig::parse(&config.to_toml()).unwrap(), config);
    }

    #[test]
    fn the_schema_is_checked_first_and_unknown_keys_refused() {
        assert!(
            refused(&with(|t| {
                t.insert("schema".into(), 2.into());
                t.insert("later".into(), true.into());
            }))
            .contains("`schema = 2`")
        );
        assert!(
            refused(&with(|t| {
                t.remove("schema");
            }))
            .contains("missing")
        );
        assert!(
            refused(&with(|t| {
                t.insert("schema".into(), "1".into());
            }))
            .contains("not an integer")
        );
        // `authz_reset` was its predecessor's; deploy.toml has no such key.
        let text = FULL.replace("ttl = \"7d\"", "ttl = \"7d\"\nauthz_reset = \"legacy\"");
        assert!(refused(&text).contains("authz_reset"), "{}", refused(&text));
        assert!(matches!(
            DeployConfig::parse("= nope"),
            Err(ContractError::Syntax { .. })
        ));
    }

    #[test]
    fn bad_values_are_refused() {
        let cases: [(&str, &str); 10] = [
            ("version = \"v0.0.8\"", "version = \"0.8\""),
            (
                "repository = \"example-org/example-distribution\"",
                "repository = \"nope\"",
            ),
            (
                "project_id = \"example-project-12345678\"",
                "project_id = \"no way\"",
            ),
            (
                "origin = \"https://auth.example.com\"",
                "origin = \"https://auth.example.com/x\"",
            ),
            ("\"headwaters\", \"authz\"", "\"authz\", \"authz\""),
            ("${AUTHZ_FUNCTION_URL}", "${HOME}"),
            ("ttl = \"7d\"", "ttl = \"7y\""),
            ("min_cu = 0.25", "min_cu = 2"),
            ("min_cu = 0.25", "min_cu = -1"),
            ("match = \"@default\"", "match = \"@main\""),
        ];
        for (from, to) in cases {
            assert!(FULL.contains(from), "{from}");
            assert!(
                DeployConfig::parse(&FULL.replace(from, to)).is_err(),
                "{to} was accepted"
            );
        }
        let twice = format!("{FULL}\n[[branches]]\nmatch = \"preview/*\"\n");
        assert!(refused(&twice).contains("appears twice"));
        let config = DeployConfig::parse(FULL).unwrap();
        assert!(config.clone().with_release(Some("0.0.9")).is_ok());
        assert!(config.with_release(Some("latest")).is_err());
    }

    #[cfg(feature = "std-io")]
    #[test]
    fn load_reads_deploy_toml_in_a_directory() {
        let dir = std::env::temp_dir().join(format!("deploy-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(DeployConfig::load(&dir).is_err(), "no file is an I/O error");
        std::fs::write(dir.join(DEPLOY_CONFIG_FILE), FULL).unwrap();
        let loaded = DeployConfig::load(&dir).unwrap().unwrap();
        assert_eq!(loaded, DeployConfig::parse(FULL).unwrap());
        std::fs::write(dir.join(DEPLOY_CONFIG_FILE), "schema = 2").unwrap();
        assert!(DeployConfig::load(&dir).unwrap().is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deployed_functions_are_checked_against_the_release() {
        let mut manifest = shipping("0.0.8", &["authz", "headwaters", "unitycatalog"]);
        let config = DeployConfig::parse(FULL).unwrap();
        assert_eq!(
            config.deployed(&manifest).unwrap(),
            ["headwaters", "authz", "unitycatalog"]
        );
        manifest.functions.get_mut("unitycatalog").unwrap().requires = vec!["authz".into()];
        let only_uc = DeployConfig {
            functions: Some(vec!["unitycatalog".into()]),
            ..config.clone()
        };
        let err = only_uc.deployed(&manifest).unwrap_err().to_string();
        assert!(
            err.contains("unitycatalog requires authz") && err.contains("(add \"authz\")"),
            "{err}"
        );
        let all = DeployConfig {
            functions: None,
            ..config.clone()
        };
        assert_eq!(all.deployed(&manifest).unwrap().len(), 3);
        manifest.functions.remove("headwaters");
        let err = config.deployed(&manifest).unwrap_err().to_string();
        assert!(err.contains("no function 'headwaters'"), "{err}");
        manifest.functions.remove("unitycatalog");
        let err = all.deployed(&manifest).unwrap_err().to_string();
        assert!(err.contains("`[function.unitycatalog]`"), "{err}");
    }
}
