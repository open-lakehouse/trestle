//! The distribution manifest (`olai.distribution`): a release's `manifest.json`, which says
//! what each function the release ships needs in order to be deployed. A release pipeline
//! publishes one beside its assets, and the deploy engine and the planner
//! ([`PlanCtx::release_manifest`](crate::PlanCtx::release_manifest)) read it.
//!
//! Its JSON Schema is `schema/distribution.v1.schema.json`, generated from these types
//! (`BLESS=1 cargo test -p olai-stack-topology --test contract_schemas` regenerates it).
//!
//! Schema 1. Fields added within it don't bump it, so a reader ignores fields it doesn't
//! know. A change a reader would misread, such as a new [`StepPhase`] or [`StepEnv`], bumps
//! it, and any schema but [`DISTRIBUTION_SCHEMA`] is refused.
//!
//! [`DistributionManifest::auth`] and [`DistributionFunction::callers`] were added within
//! schema 1. They change what a deploy does, but no schema-1 reader deployed functions or set
//! up sign-in from the manifest before them (the deploy engine in `olai-stack-host` is the
//! first), so a reader that ignores them misleads nobody, and older readers keep parsing newer
//! releases.
//!
//! [`DistributionFunction::optional_secrets`], [`DistributionFunction::schemas`] and
//! [`Step::schemas`] were added within schema 1 too. A reader that ignores `optionalSecrets`
//! treats those secrets as required, which is stricter, not wrong; one that ignores `schemas`
//! skips a check of the manifest, not a deploy step.
//!
//! A step belongs to one function and runs only when that function is deployed. A function
//! that needs what another's step does (a schema it reads) [requires](DistributionFunction::requires)
//! that function, so a deployment of it ships the other, and the step runs as its own. When the
//! manifest says which schemas a step migrates ([`Step::schemas`]) and which a function reads
//! ([`DistributionFunction::schemas`]), [`DistributionManifest::from_json`] refuses one that
//! breaks this rule.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::deploy_check::{
    ContractError, check_schema, check_slug, is_env_name, is_plain_name, is_sha256,
};

/// The `schema` of the distribution manifest this crate reads.
pub const DISTRIBUTION_SCHEMA: u32 = 1;

/// The manifest's file (and release asset) name.
pub const DISTRIBUTION_FILE: &str = "manifest.json";

const FILE: &str = DISTRIBUTION_FILE;

/// A release's `manifest.json` (see the [module docs](self)).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(title = "olai.distribution manifest, schema 1")]
pub struct DistributionManifest {
    /// The manifest's schema: 1.
    #[schemars(range(min = 1, max = 1))]
    pub schema: u32,
    /// The release's version (`0.0.7`; a leading `v` is allowed).
    pub version: String,
    /// The commit the release was built from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// The upstream sources the release was built from, by name.
    #[serde(default)]
    pub upstreams: BTreeMap<String, Upstream>,
    /// The functions it ships, by slug.
    #[schemars(extend("propertyNames" = { "pattern": "^[a-z0-9]{1,20}$" }))]
    pub functions: BTreeMap<String, DistributionFunction>,
    /// The object storage buckets the functions need on every branch, by name, in the
    /// platform's own declaration format.
    #[serde(default)]
    pub buckets: BTreeMap<String, serde_json::Value>,
    /// The release's command-line tarballs, by target triple. A step's program comes from the
    /// one for the deploying host.
    #[serde(default)]
    pub cli: BTreeMap<String, Asset>,
    /// The self-hostable web pages (sign-in and the like), when the release ships them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web: Option<Asset>,
    /// The release's own deploy steps, in the order they run within a phase.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Step>,
    /// What the release's web pages and CLI need from a branch's sign-in setup, when it ships
    /// them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<ReleaseAuth>,
}

/// The sign-in setup a release brings ([`DistributionManifest::auth`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReleaseAuth {
    /// Where its web pages sign a user in, when it ships them (its `web` asset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pages: Option<AuthPages>,
    /// The public OAuth client its CLI signs in with. A deploy config's `[auth] cli_client`
    /// replaces it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_client: Option<CliClient>,
}

/// A release's sign-in and consent pages, as paths under the deployment's web origin. In
/// each, `{auth}` stands for the branch's auth URL without its scheme (`<host><path>`), so one
/// web deployment serves every branch: `/a/{auth}/sign-in`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuthPages {
    /// The sign-in page.
    #[schemars(regex(pattern = "^/"))]
    pub login: String,
    /// The consent page.
    #[schemars(regex(pattern = "^/"))]
    pub consent: String,
}

/// A public OAuth client a release's CLI signs in with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CliClient {
    /// Its name, which a deploy finds it by.
    pub name: String,
    /// Its redirect URIs.
    #[schemars(length(min = 1))]
    pub redirect_uris: Vec<String>,
}

impl From<CliClient> for crate::deploy_config::CliClient {
    fn from(c: CliClient) -> Self {
        crate::deploy_config::CliClient {
            name: c.name,
            redirect_uris: c.redirect_uris,
        }
    }
}

impl AuthPages {
    /// The pages' URLs under `origin` for a branch whose auth URL is `auth` (`https://` and
    /// any trailing `/` dropped before it is put in).
    pub fn resolve(&self, origin: &str, auth: &str) -> (String, String) {
        let origin = origin.trim_end_matches('/');
        let auth = auth
            .strip_prefix("https://")
            .unwrap_or(auth)
            .trim_end_matches('/');
        let at = |path: &str| format!("{origin}{}", path.replace("{auth}", auth));
        (at(&self.login), at(&self.consent))
    }
}

/// An upstream source a release was built from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Upstream {
    /// Its git repository.
    pub git: String,
    /// The commit.
    pub rev: String,
    /// The package within it, when not the entry's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
}

/// A file attached to the release.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Asset {
    /// Its name: a plain file name, no directory part.
    pub name: String,
    /// Its SHA-256, as 64 lowercase hex digits.
    #[schemars(regex(pattern = "^[0-9a-f]{64}$"))]
    pub sha256: String,
    /// Its size in bytes.
    pub size: u64,
}

/// A function the release ships.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DistributionFunction {
    /// Its display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The archive deployed as the function.
    pub asset: Asset,
    /// The non-secret env it is deployed with.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// The env vars set on it once per branch, never in the release, by name.
    #[serde(default)]
    pub secrets: Vec<String>,
    /// The [secrets](Self::secrets) it runs without, each with what needs it (`"credential
    /// vending"`): a secrets check notes them instead of failing.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub optional_secrets: BTreeMap<String, String>,
    /// The database it keeps its state in on the branch; created when missing.
    pub database: String,
    /// Whether it has a schema, which its `migrate` steps apply.
    pub migrate: bool,
    /// The OAuth protected resource it accepts tokens for (their `aud`), when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_resource: Option<String>,
    /// The triggers that call it, by name, in the platform's own declaration format.
    #[serde(default)]
    pub triggers: BTreeMap<String, serde_json::Value>,
    /// The functions (slugs) it doesn't work without: a deployment of it ships them too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
    /// The database schemas it reads, its own included. A schema another function's step
    /// [migrates](Step::schemas) must come with a [`requires`](Self::requires) of that function
    /// (directly or through another), or its steps wouldn't run where this one is deployed.
    #[schemars(inner(regex(pattern = "^[a-z_][a-z0-9_]{0,62}$")))]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schemas: Vec<String>,
    /// How it authenticates its callers. A function's URL is reachable from the internet, so
    /// the deploy engine deploys only a function that says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callers: Option<Callers>,
}

/// How a function authenticates its callers ([`DistributionFunction::callers`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Callers {
    /// Tokens the branch's Neon Auth issues for its OAuth resource
    /// ([`oauth_resource`](DistributionFunction::oauth_resource), or the deploy config's).
    NeonAuth,
    /// A token per caller, which it holds as [secrets](DistributionFunction::secrets).
    Token,
}

/// A command the deploy engine runs for a function of the release: a program from the
/// release's own CLI tarball (`cli`), with the env it reads. This is how
/// a release's migrations and grants reach a deploy without the engine knowing them.
///
/// A step runs only when its [`function`](Self::function) is deployed. So a function that reads
/// a schema another function's step migrates must [require](DistributionFunction::requires) that
/// function: then a deployment of it ships the other, and the step runs. A release that lists
/// the step's [`schemas`](Self::schemas) and each function's
/// [`schemas`](DistributionFunction::schemas) has this checked when it is parsed; one that
/// doesn't relies on the rule alone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Step {
    /// When it runs.
    pub phase: StepPhase,
    /// The function (slug) it belongs to: it runs only when that function is deployed.
    #[schemars(regex(pattern = "^[a-z0-9]{1,20}$"))]
    pub function: String,
    /// The program (a plain name, found in the release's CLI tarball) and its arguments.
    #[schemars(length(min = 1))]
    pub argv: Vec<String>,
    /// The env it is run with, by variable name: what the engine sets each one to.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, StepEnv>,
    /// The database schemas it migrates, which its function owns: no other function's step
    /// may list one of them.
    #[schemars(inner(regex(pattern = "^[a-z_][a-z0-9_]{0,62}$")))]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schemas: Vec<String>,
}

/// When a step runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum StepPhase {
    /// After the branch exists and its databases are created, before the functions deploy.
    Migrate,
    /// After the functions are deployed.
    PostApply,
}

/// A value the deploy engine supplies to a step's env.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum StepEnv {
    /// The branch's direct (unpooled) connection string to its main database.
    DirectUrl,
}

impl DistributionManifest {
    /// Parse and check a `manifest.json`. The schema is checked first, so a newer manifest
    /// fails on its schema. Then each function's slug and asset, its
    /// [`requires`](DistributionFunction::requires) (functions the release ships, not
    /// itself) and [`optional_secrets`](DistributionFunction::optional_secrets) (among its
    /// secrets), every asset name, and each [step](Step) (a shipped function, a program that
    /// is a plain name, env names) are checked, and then the schemas: each one migrated by one
    /// function's steps only, and read only by functions that require that function.
    pub fn from_json(json: &str) -> Result<Self, ContractError> {
        let value: serde_json::Value =
            serde_json::from_str(json).map_err(|e| ContractError::Syntax {
                file: FILE,
                format: "JSON",
                message: e.to_string(),
            })?;
        let schema = value.get("schema");
        check_schema(
            FILE,
            schema
                .and_then(serde_json::Value::as_u64)
                .and_then(|n| i64::try_from(n).ok()),
            schema.is_some(),
            DISTRIBUTION_SCHEMA,
        )?;
        let manifest: Self = serde_json::from_value(value).map_err(|e| ContractError::Invalid {
            file: FILE,
            message: e.to_string(),
        })?;
        manifest
            .validate()
            .map_err(|message| ContractError::Invalid {
                file: FILE,
                message,
            })?;
        Ok(manifest)
    }

    /// The version without a leading `v`.
    pub fn version(&self) -> &str {
        self.version.strip_prefix('v').unwrap_or(&self.version)
    }

    /// The steps of `phase` for the functions `deployed`, in order.
    pub fn steps_for<'a>(
        &'a self,
        phase: StepPhase,
        deployed: &'a [&str],
    ) -> impl Iterator<Item = &'a Step> + 'a {
        self.steps
            .iter()
            .filter(move |s| s.phase == phase && deployed.contains(&s.function.as_str()))
    }

    /// The functions `slug` requires, directly or through another, itself left out.
    pub fn requires_closure(&self, slug: &str) -> BTreeSet<&str> {
        let mut closure = BTreeSet::new();
        let mut todo = vec![slug];
        while let Some(next) = todo.pop() {
            for required in self
                .functions
                .get(next)
                .into_iter()
                .flat_map(|f| &f.requires)
            {
                if required != slug && closure.insert(required.as_str()) {
                    todo.push(required);
                }
            }
        }
        closure
    }

    /// Each schema a step migrates has one owner, the step's function, and a function that
    /// reads it is that function or requires it.
    fn check_schema_owners(&self) -> Result<(), String> {
        let mut owners: BTreeMap<&str, (&str, StepPhase)> = BTreeMap::new();
        for step in &self.steps {
            for schema in &step.schemas {
                match owners.get(schema.as_str()) {
                    Some((owner, _)) if *owner != step.function => {
                        return Err(format!(
                            "schema '{schema}' is migrated by steps of both '{owner}' and '{}'; \
                             a schema has one owner",
                            step.function
                        ));
                    }
                    Some(_) => {}
                    None => {
                        owners.insert(schema, (&step.function, step.phase));
                    }
                }
            }
        }
        for (slug, function) in &self.functions {
            let required = self.requires_closure(slug);
            for schema in &function.schemas {
                let Some((owner, phase)) = owners.get(schema.as_str()) else {
                    continue;
                };
                if owner != slug && !required.contains(owner) {
                    let phase = match phase {
                        StepPhase::Migrate => "migrate",
                        StepPhase::PostApply => "post-apply",
                    };
                    return Err(format!(
                        "function '{slug}' reads schema '{schema}', which a {phase} step of \
                         '{owner}' migrates, but doesn't require '{owner}', so a deployment of \
                         '{slug}' alone would never migrate it (add \"{owner}\" to its \
                         `requires`)"
                    ));
                }
            }
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), String> {
        let asset = |what: &str, asset: &Asset| {
            if !is_plain_name(&asset.name) {
                return Err(format!("{what} names asset '{}'", asset.name));
            }
            if !is_sha256(&asset.sha256) {
                return Err(format!("{what}'s asset '{}' has no sha256", asset.name));
            }
            Ok(())
        };
        for (slug, function) in &self.functions {
            check_slug(slug)?;
            asset(&format!("function '{slug}'"), &function.asset)?;
            if function.callers == Some(Callers::Token) && function.secrets.is_empty() {
                return Err(format!(
                    "function '{slug}' authenticates its callers by token, but holds no secrets \
                     to check them against"
                ));
            }
            for required in &function.requires {
                if required == slug || !self.functions.contains_key(required) {
                    return Err(format!(
                        "function '{slug}' requires '{required}', which the release doesn't ship"
                    ));
                }
            }
            for (secret, why) in &function.optional_secrets {
                if !function.secrets.contains(secret) {
                    return Err(format!(
                        "function '{slug}' lists '{secret}' as an optional secret, but not among \
                         its secrets"
                    ));
                }
                if why.trim().is_empty() {
                    return Err(format!(
                        "function '{slug}': optional secret '{secret}' doesn't say what needs it"
                    ));
                }
            }
            if let Some(schema) = function.schemas.iter().find(|s| !is_schema_name(s)) {
                return Err(format!(
                    "function '{slug}' reads schema '{schema}', which is not a schema name"
                ));
            }
        }
        for (target, cli) in &self.cli {
            asset(&format!("cli '{target}'"), cli)?;
        }
        if let Some(web) = &self.web {
            asset("web", web)?;
        }
        for (i, step) in self.steps.iter().enumerate() {
            let at = format!("steps[{i}]");
            if !self.functions.contains_key(&step.function) {
                return Err(format!(
                    "{at} belongs to '{}', which the release doesn't ship",
                    step.function
                ));
            }
            match step.argv.first() {
                None => return Err(format!("{at} has an empty argv")),
                Some(program) if !is_plain_name(program) => {
                    return Err(format!(
                        "{at}'s program '{program}' is not a plain name (it is found in the \
                         release's CLI tarball)"
                    ));
                }
                Some(_) => {}
            }
            if let Some(name) = step.env.keys().find(|n| !is_env_name(n)) {
                return Err(format!(
                    "{at}'s env names '{name}', which is not a variable"
                ));
            }
            if let Some(schema) = step.schemas.iter().find(|s| !is_schema_name(s)) {
                return Err(format!(
                    "{at} migrates schema '{schema}', which is not a schema name"
                ));
            }
        }
        self.check_schema_owners()?;
        if let Some(auth) = &self.auth {
            if let Some(pages) = &auth.pages {
                for (what, path) in [("login", &pages.login), ("consent", &pages.consent)] {
                    if !path.starts_with('/') {
                        return Err(format!(
                            "auth.pages.{what} '{path}' is not a path (it starts with /)"
                        ));
                    }
                }
            }
            if let Some(client) = &auth.cli_client {
                if client.name.is_empty() {
                    return Err("auth.cli_client.name is empty".into());
                }
                if client.redirect_uris.is_empty() {
                    return Err("auth.cli_client.redirect_uris is empty".into());
                }
            }
        }
        Ok(())
    }
}

/// A Postgres schema name as a release writes one: lowercase ASCII letters, digits and `_`, not
/// starting with a digit, at most 63 bytes.
fn is_schema_name(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && s.chars().next().is_some_and(|c| !c.is_ascii_digit())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A manifest shipping `slugs`, each with an asset and its own database.
    pub(crate) fn shipping(version: &str, slugs: &[&str]) -> DistributionManifest {
        DistributionManifest {
            schema: DISTRIBUTION_SCHEMA,
            version: version.into(),
            commit: Some("abc".into()),
            upstreams: BTreeMap::new(),
            functions: slugs.iter().map(|s| (s.to_string(), function(s))).collect(),
            buckets: BTreeMap::new(),
            cli: BTreeMap::new(),
            web: None,
            steps: Vec::new(),
            auth: None,
        }
    }

    pub(crate) fn function(slug: &str) -> DistributionFunction {
        DistributionFunction {
            name: None,
            asset: Asset {
                name: format!("{slug}.zip"),
                sha256: "0".repeat(64),
                size: 1,
            },
            env: BTreeMap::new(),
            secrets: Vec::new(),
            optional_secrets: BTreeMap::new(),
            database: "neondb".into(),
            migrate: false,
            oauth_resource: None,
            triggers: BTreeMap::new(),
            requires: Vec::new(),
            schemas: Vec::new(),
            callers: None,
        }
    }

    fn json(manifest: &DistributionManifest) -> String {
        serde_json::to_string(manifest).unwrap()
    }

    fn refused(manifest: &DistributionManifest) -> String {
        DistributionManifest::from_json(&json(manifest))
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn a_manifest_round_trips_with_steps() {
        let mut m = shipping("0.0.8", &["authz", "unitycatalog"]);
        m.functions.get_mut("unitycatalog").unwrap().requires = vec!["authz".into()];
        m.steps = vec![Step {
            phase: StepPhase::Migrate,
            function: "authz".into(),
            argv: vec!["migrate".into(), "authz".into()],
            env: BTreeMap::from([("DATABASE_URL".into(), StepEnv::DirectUrl)]),
            schemas: Vec::new(),
        }];
        let text = json(&m);
        assert!(
            text.contains(r#""phase":"migrate""#)
                && text.contains(r#""DATABASE_URL":"direct-url""#),
            "{text}"
        );
        assert_eq!(DistributionManifest::from_json(&text).unwrap(), m);
        assert_eq!(
            m.steps_for(StepPhase::Migrate, &["authz"]).count(),
            1,
            "a deployed function's step runs"
        );
        assert_eq!(
            m.steps_for(StepPhase::Migrate, &["unitycatalog"]).count(),
            0
        );
        assert_eq!(m.steps_for(StepPhase::PostApply, &["authz"]).count(), 0);
    }

    #[test]
    fn unknown_fields_are_ignored_and_other_schemas_refused() {
        let mut value = serde_json::to_value(shipping("0.0.8", &["authz"])).unwrap();
        value["future"] = serde_json::json!({"anything": true});
        value["functions"]["authz"]["future"] = true.into();
        assert!(DistributionManifest::from_json(&value.to_string()).is_ok());
        value["schema"] = 2.into();
        let err = DistributionManifest::from_json(&value.to_string()).unwrap_err();
        assert!(matches!(err, ContractError::Schema { .. }), "{err}");
        assert!(err.to_string().contains("schema = 2"), "{err}");
        value["schema"] = "1".into();
        assert!(DistributionManifest::from_json(&value.to_string()).is_err());
        assert!(matches!(
            DistributionManifest::from_json("nope"),
            Err(ContractError::Syntax { .. })
        ));
        // A missing required field is invalid, not a schema error.
        let err =
            DistributionManifest::from_json(r#"{"schema": 1, "version": "0.0.8"}"#).unwrap_err();
        assert!(matches!(err, ContractError::Invalid { .. }), "{err}");
    }

    #[test]
    fn bad_values_are_refused() {
        let base = shipping("0.0.8", &["authz", "unitycatalog"]);

        let mut m = base.clone();
        m.functions.get_mut("unitycatalog").unwrap().requires = vec!["opensharing".into()];
        assert!(refused(&m).contains("'unitycatalog' requires 'opensharing'"));
        m.functions.get_mut("unitycatalog").unwrap().requires = vec!["unitycatalog".into()];
        assert!(refused(&m).contains("requires 'unitycatalog'"));

        let mut m = base.clone();
        m.functions.get_mut("authz").unwrap().asset.name = "../escape.zip".into();
        assert!(refused(&m).contains("names asset '../escape.zip'"));
        let mut m = base.clone();
        m.functions.get_mut("authz").unwrap().asset.sha256 = "x".into();
        assert!(refused(&m).contains("has no sha256"));
        let mut m = base.clone();
        let f = m.functions.remove("authz").unwrap();
        m.functions.insert("Authz".into(), f);
        assert!(refused(&m).contains("not a function slug"));

        let step = Step {
            phase: StepPhase::PostApply,
            function: "authz".into(),
            argv: vec!["admin".into()],
            env: BTreeMap::new(),
            schemas: Vec::new(),
        };
        let mut m = base.clone();
        m.steps = vec![Step {
            function: "opensharing".into(),
            ..step.clone()
        }];
        assert!(refused(&m).contains("belongs to 'opensharing'"));
        m.steps = vec![Step {
            argv: vec![],
            ..step.clone()
        }];
        assert!(refused(&m).contains("empty argv"));
        m.steps = vec![Step {
            argv: vec!["/bin/sh".into()],
            ..step.clone()
        }];
        assert!(refused(&m).contains("not a plain name"));
        m.steps = vec![Step {
            env: BTreeMap::from([("NOT-A-VAR".into(), StepEnv::DirectUrl)]),
            ..step.clone()
        }];
        assert!(refused(&m).contains("'NOT-A-VAR'"));

        // An unknown phase or env source is a schema change, so it is refused.
        let mut value = serde_json::to_value(&base).unwrap();
        value["steps"] =
            serde_json::json!([{"phase": "later", "function": "authz", "argv": ["x"]}]);
        assert!(DistributionManifest::from_json(&value.to_string()).is_err());
    }

    #[test]
    fn optional_secrets_are_among_the_secrets_and_say_what_needs_them() {
        let mut m = shipping("0.0.8", &["unitycatalog"]);
        let uc = m.functions.get_mut("unitycatalog").unwrap();
        uc.secrets = vec!["UC_SERVER_KEK".into(), "NEON_API_KEY".into()];
        uc.optional_secrets =
            BTreeMap::from([("NEON_API_KEY".into(), "credential vending".into())]);
        let text = json(&m);
        assert!(
            text.contains(r#""optionalSecrets":{"NEON_API_KEY":"credential vending"}"#),
            "{text}"
        );
        assert_eq!(DistributionManifest::from_json(&text).unwrap(), m);

        let mut bad = m.clone();
        let uc = bad.functions.get_mut("unitycatalog").unwrap();
        uc.optional_secrets = BTreeMap::from([("OTHER".into(), "something".into())]);
        assert!(refused(&bad).contains("'OTHER' as an optional secret, but not among"));
        let uc = bad.functions.get_mut("unitycatalog").unwrap();
        uc.optional_secrets = BTreeMap::from([("NEON_API_KEY".into(), " ".into())]);
        assert!(refused(&bad).contains("doesn't say what needs it"));
    }

    /// v0.0.8's shape: the `authz` schema is migrated by a step of `authz`, and `workgraph`
    /// reads it.
    fn shared_schema() -> DistributionManifest {
        let mut m = shipping("0.0.8", &["authz", "unitycatalog", "workgraph"]);
        m.functions.get_mut("authz").unwrap().schemas = vec!["authz".into()];
        let uc = m.functions.get_mut("unitycatalog").unwrap();
        uc.requires = vec!["authz".into()];
        uc.schemas = vec!["authz".into(), "unitycatalog".into()];
        m.functions.get_mut("workgraph").unwrap().schemas = vec!["authz".into()];
        m.steps = vec![
            Step {
                phase: StepPhase::Migrate,
                function: "authz".into(),
                argv: vec!["migrate".into(), "authz".into()],
                env: BTreeMap::new(),
                schemas: vec!["authz".into()],
            },
            Step {
                phase: StepPhase::Migrate,
                function: "unitycatalog".into(),
                argv: vec!["migrate".into(), "unitycatalog".into()],
                env: BTreeMap::new(),
                schemas: vec!["unitycatalog".into()],
            },
        ];
        m
    }

    #[test]
    fn a_function_reading_another_s_schema_must_require_it() {
        let m = shared_schema();
        let err = refused(&m);
        assert!(
            err.contains(
                "function 'workgraph' reads schema 'authz', which a migrate step of 'authz' \
                 migrates, but doesn't require 'authz'"
            ) && err.contains(r#"(add "authz" to its `requires`)"#),
            "{err}"
        );

        let mut ok = m.clone();
        ok.functions.get_mut("workgraph").unwrap().requires = vec!["authz".into()];
        let text = json(&ok);
        assert!(text.contains(r#""schemas":["authz"]"#), "{text}");
        assert_eq!(DistributionManifest::from_json(&text).unwrap(), ok);

        // Through another function is enough: it ships the owner too.
        let mut through = m.clone();
        through.functions.get_mut("workgraph").unwrap().requires = vec!["unitycatalog".into()];
        assert!(DistributionManifest::from_json(&json(&through)).is_ok());
        assert_eq!(
            through.requires_closure("workgraph"),
            BTreeSet::from(["authz", "unitycatalog"])
        );

        // A schema no step migrates is no one's to require.
        let mut unowned = ok.clone();
        unowned.functions.get_mut("workgraph").unwrap().schemas = vec!["scratch".into()];
        unowned
            .functions
            .get_mut("workgraph")
            .unwrap()
            .requires
            .clear();
        assert!(DistributionManifest::from_json(&json(&unowned)).is_ok());
    }

    #[test]
    fn a_schema_has_one_owner_and_a_name() {
        let mut m = shared_schema();
        m.functions.get_mut("workgraph").unwrap().requires = vec!["authz".into()];
        let mut two = m.clone();
        two.steps[1].schemas.push("authz".into());
        assert!(
            refused(&two).contains("migrated by steps of both 'authz' and 'unitycatalog'"),
            "{}",
            refused(&two)
        );
        // Two steps of the same function may share one.
        let mut same = m.clone();
        same.steps.push(Step {
            phase: StepPhase::PostApply,
            ..m.steps[0].clone()
        });
        assert!(DistributionManifest::from_json(&json(&same)).is_ok());

        let mut bad = m.clone();
        bad.steps[0].schemas = vec!["Authz".into()];
        assert!(refused(&bad).contains("migrates schema 'Authz', which is not a schema name"));
        let mut bad = m;
        bad.functions.get_mut("workgraph").unwrap().schemas = vec!["1x".into()];
        assert!(refused(&bad).contains("reads schema '1x', which is not a schema name"));
    }

    #[test]
    fn a_function_says_how_it_authenticates_its_callers() {
        let mut m = shipping("0.0.8", &["api", "pdp"]);
        m.functions.get_mut("api").unwrap().callers = Some(Callers::NeonAuth);
        let pdp = m.functions.get_mut("pdp").unwrap();
        pdp.callers = Some(Callers::Token);
        pdp.secrets = vec!["PDP_TOKEN_API".into()];
        let text = json(&m);
        assert!(text.contains(r#""callers":"neon-auth""#), "{text}");
        assert!(text.contains(r#""callers":"token""#), "{text}");
        assert_eq!(DistributionManifest::from_json(&text).unwrap(), m);

        m.functions.get_mut("pdp").unwrap().secrets.clear();
        assert!(refused(&m).contains("'pdp' authenticates its callers by token"));
        // Another way of authenticating is a schema change, so it is refused.
        let mut value = serde_json::to_value(shipping("0.0.8", &["api"])).unwrap();
        value["functions"]["api"]["callers"] = "public".into();
        assert!(DistributionManifest::from_json(&value.to_string()).is_err());
    }

    #[test]
    fn release_auth_round_trips_and_resolves_its_pages() {
        let mut m = shipping("0.0.8", &["api"]);
        m.auth = Some(ReleaseAuth {
            pages: Some(AuthPages {
                login: "/a/{auth}/sign-in".into(),
                consent: "/a/{auth}/consent".into(),
            }),
            cli_client: Some(CliClient {
                name: "example CLI".into(),
                redirect_uris: vec!["http://127.0.0.1:8765/callback".into()],
            }),
        });
        let text = json(&m);
        assert_eq!(DistributionManifest::from_json(&text).unwrap(), m);
        let pages = m.auth.as_ref().unwrap().pages.as_ref().unwrap();
        assert_eq!(
            pages.resolve(
                "https://app.example.com/",
                "https://ep-1.neonauth.example.com/neondb/auth/"
            ),
            (
                "https://app.example.com/a/ep-1.neonauth.example.com/neondb/auth/sign-in".into(),
                "https://app.example.com/a/ep-1.neonauth.example.com/neondb/auth/consent".into(),
            )
        );

        let mut bad = m.clone();
        bad.auth.as_mut().unwrap().pages.as_mut().unwrap().login = "sign-in".into();
        assert!(refused(&bad).contains("auth.pages.login 'sign-in' is not a path"));
        let mut bad = m.clone();
        bad.auth
            .as_mut()
            .unwrap()
            .cli_client
            .as_mut()
            .unwrap()
            .redirect_uris = vec![];
        assert!(refused(&bad).contains("redirect_uris is empty"));
        let mut bad = m;
        bad.auth.as_mut().unwrap().cli_client.as_mut().unwrap().name = String::new();
        assert!(refused(&bad).contains("auth.cli_client.name is empty"));
    }
}
