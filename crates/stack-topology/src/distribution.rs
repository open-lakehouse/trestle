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
//! [`Step::needed_by`] and [`DistributionManifest::auth`] were added within schema 1. Both
//! change what a deploy does, but no schema-1 reader ran steps or set up sign-in from the
//! manifest before them (the deploy engine in `olai-stack-host` is the first), so a reader
//! that ignores them misleads nobody, and older readers keep parsing newer releases.

use std::collections::BTreeMap;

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
}

/// A command the deploy engine runs for a function of the release: a program from the
/// release's own CLI tarball (`cli`), with the env it reads. This is how
/// a release's migrations and grants reach a deploy without the engine knowing them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Step {
    /// When it runs.
    pub phase: StepPhase,
    /// The function (slug) it belongs to: it runs when that function is deployed.
    #[schemars(regex(pattern = "^[a-z0-9]{1,20}$"))]
    pub function: String,
    /// Other functions (slugs) that need what it does, such as a schema they read: it also
    /// runs when any of them is deployed without its own function.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(inner(regex(pattern = "^[a-z0-9]{1,20}$")))]
    pub needed_by: Vec<String>,
    /// The program (a plain name, found in the release's CLI tarball) and its arguments.
    #[schemars(length(min = 1))]
    pub argv: Vec<String>,
    /// The env it is run with, by variable name: what the engine sets each one to.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, StepEnv>,
}

impl Step {
    /// Whether a deployment of the functions `deployed` runs it.
    pub fn runs_for(&self, deployed: &[&str]) -> bool {
        std::iter::once(&self.function)
            .chain(&self.needed_by)
            .any(|slug| deployed.contains(&slug.as_str()))
    }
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
    /// itself), every asset name, and each [step](Step) (a shipped function, a program that
    /// is a plain name, env names) are checked.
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

    /// The steps of `phase` that a deployment of the functions `deployed` runs, in order: those
    /// of a deployed function, and those a deployed function [needs](Step::needed_by).
    pub fn steps_for<'a>(
        &'a self,
        phase: StepPhase,
        deployed: &'a [&str],
    ) -> impl Iterator<Item = &'a Step> + 'a {
        self.steps
            .iter()
            .filter(move |s| s.phase == phase && s.runs_for(deployed))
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
            for required in &function.requires {
                if required == slug || !self.functions.contains_key(required) {
                    return Err(format!(
                        "function '{slug}' requires '{required}', which the release doesn't ship"
                    ));
                }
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
            for (j, slug) in step.needed_by.iter().enumerate() {
                if slug == &step.function {
                    return Err(format!(
                        "{at} is needed by its own function '{slug}'; list only the others"
                    ));
                }
                if !self.functions.contains_key(slug) {
                    return Err(format!(
                        "{at} is needed by '{slug}', which the release doesn't ship"
                    ));
                }
                if step.needed_by[..j].contains(slug) {
                    return Err(format!("{at} lists '{slug}' in needed_by twice"));
                }
            }
        }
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
            database: "neondb".into(),
            migrate: false,
            oauth_resource: None,
            triggers: BTreeMap::new(),
            requires: Vec::new(),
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
            needed_by: Vec::new(),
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
            needed_by: Vec::new(),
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
    fn a_step_runs_for_the_functions_that_need_it() {
        let mut m = shipping("0.0.8", &["pdp", "api", "jobs"]);
        m.steps = vec![
            Step {
                phase: StepPhase::Migrate,
                function: "pdp".into(),
                argv: vec!["migrate".into(), "pdp".into()],
                env: BTreeMap::new(),
                needed_by: vec!["jobs".into()],
            },
            Step {
                phase: StepPhase::Migrate,
                function: "api".into(),
                argv: vec!["migrate".into(), "api".into()],
                env: BTreeMap::new(),
                needed_by: Vec::new(),
            },
        ];
        let text = json(&m);
        assert!(text.contains(r#""needed_by":["jobs"]"#), "{text}");
        assert_eq!(DistributionManifest::from_json(&text).unwrap(), m);
        let run = |deployed: &[&str]| {
            m.steps_for(StepPhase::Migrate, deployed)
                .map(|s| s.function.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(run(&["jobs"]), ["pdp"], "jobs needs pdp's step");
        assert_eq!(run(&["api"]), ["api"]);
        assert_eq!(run(&["api", "jobs"]), ["pdp", "api"], "manifest order");
        assert_eq!(run(&["pdp", "jobs"]), ["pdp"], "once, however many need it");

        let refused_with = |needed_by: &[&str]| {
            let mut bad = m.clone();
            bad.steps[0].needed_by = needed_by.iter().map(|s| s.to_string()).collect();
            refused(&bad)
        };
        assert!(refused_with(&["pdp"]).contains("its own function 'pdp'"));
        assert!(refused_with(&["web"]).contains("needed by 'web', which the release"));
        assert!(refused_with(&["jobs", "jobs"]).contains("'jobs' in needed_by twice"));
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
