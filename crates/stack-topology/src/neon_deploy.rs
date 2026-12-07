//! The Neon deploy repository of an environment with Neon-hosted functions (#364).
//!
//! The functions an environment runs on a Neon branch come from a release of a distribution
//! (a GitHub repository publishing a [distribution manifest](crate::distribution)), deployed
//! with `trestle deploy` from a repository of the deployer's own: a `deploy.toml`
//! ([`DeployConfig`]) pinning the release, a `neon.ts`, a `package.json`, a `.gitignore` and a
//! deploy workflow (what `trestle init` writes). Given the release pin
//! ([`PlanCtx::neon_release`]) and that release's [distribution manifest](crate::distribution)
//! ([`PlanCtx::release_manifest`], passed in as data: the
//! planner does no I/O), the plan carries a [`NeonDeploy`] and the bundle gets that repository
//! under [`NEON_DEPLOY_DIR`]; each function's env and secrets then come from the manifest.
//! Without a manifest, each function whose deployment authenticates its callers gets a markdown
//! deploy step, and a function that doesn't is refused (its URL is public).
//!
//! [`PlanCtx::neon_release`]: crate::PlanCtx::neon_release
//! [`PlanCtx::release_manifest`]: crate::PlanCtx::release_manifest

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::deploy_config::{
    Auth, BranchRule, DEFAULT_BRANCH_MATCH, DEPLOY_CONFIG_SCHEMA, DeployConfig, FunctionSettings,
    Release, Web,
};
use crate::distribution::DistributionManifest;

/// Where, under the environment's root, the deploy repository is written.
pub const NEON_DEPLOY_DIR: &str = "neon";

/// The file, beside `env.toml`, a consumer reads the release's `manifest.json` from.
pub const RELEASE_MANIFEST_FILE: &str = "neon-manifest.json";

/// The release an environment's Neon Functions are deployed from (`[context.neon_release]`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NeonRelease {
    /// The release's version (`0.0.6`; a leading `v` is fine).
    pub version: String,
    /// The GitHub repository whose releases it is (`owner/name`). When `None`, the front end's
    /// default: a desktop app's own distribution, `TRESTLE_RELEASE_REPOSITORY` for the CLI.
    /// The planner passes it through, so a deploy repository rendered without one deploys only
    /// once its `deploy.toml` names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// The origin serving the Neon Auth pages: `https`, no path or port. When `None`, the
    /// front end's default (`TRESTLE_RELEASE_WEB_ORIGIN` for the CLI); a deploy repository
    /// needs one (`deploy.toml`'s `[web] origin`), so a plan with Neon Functions to deploy
    /// and no origin is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_origin: Option<String>,
}

impl NeonRelease {
    /// The version without a leading `v`.
    pub fn version(&self) -> &str {
        self.version.strip_prefix('v').unwrap_or(&self.version)
    }
}

/// How an environment's Neon Functions are deployed: from the release
/// [`version`](Self::version), with the deploy repository under [`NEON_DEPLOY_DIR`] (see the
/// [module docs](self)). A template reads it as `stack.neon_deploy`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NeonDeploy {
    /// The release's version, without a leading `v`.
    pub version: String,
    /// The repository whose release it is, when the pin names one.
    pub repository: Option<String>,
    /// The Neon Auth pages' origin.
    pub web_origin: String,
    /// The commit the release was built from.
    pub commit: Option<String>,
    /// The slugs of the functions the environment runs, in plan order.
    pub functions: Vec<String>,
    /// Where the deploy repository is written ([`NEON_DEPLOY_DIR`]).
    pub dir: String,
    /// The env the plan sets on a function beyond (or over) its release's, by slug: where its
    /// active integrations reach their providers. `deploy.toml`'s `[function.<slug>] env`.
    pub env: BTreeMap<String, BTreeMap<String, String>>,
    /// The secrets the plan needs on a function beyond its release's, by slug. `trestle secrets
    /// check` reads the release's only, so the deploy step names them.
    pub secrets: BTreeMap<String, Vec<String>>,
    /// The release's secrets each function runs without, by slug, each with what needs it
    /// ([`optional_secrets`](crate::distribution::DistributionFunction::optional_secrets)):
    /// `trestle secrets check` notes them instead of failing.
    pub optional_secrets: BTreeMap<String, BTreeMap<String, String>>,
    /// Origins each branch's Neon Auth must trust besides the web origin: the stack gateway's,
    /// when it signs users in with Neon Auth. `deploy.toml`'s `[auth] trusted_domains`.
    pub trusted_domains: Vec<String>,
    /// The trestle release the repository's workflow installs to deploy. The planner leaves it
    /// unset (it doesn't know which trestle renders), and the CLI sets its own version before
    /// rendering; unset, the workflow takes the latest trestle release.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trestle_version: Option<String>,
}

impl NeonDeploy {
    /// Record what `functions` (as the plan settled them) hold beyond `manifest`'s.
    pub(crate) fn add_plan_wiring<'a>(
        &mut self,
        functions: impl IntoIterator<Item = &'a crate::HostedFunction>,
        manifest: &DistributionManifest,
    ) {
        for function in functions {
            let released = manifest.functions.get(&function.slug);
            let env: BTreeMap<String, String> = function
                .env
                .iter()
                .filter(|(k, v)| released.and_then(|r| r.env.get(*k)) != Some(*v))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if !env.is_empty() {
                self.env.insert(function.slug.clone(), env);
            }
            let secrets: Vec<String> = function
                .secrets
                .iter()
                .filter(|s| !released.is_some_and(|r| r.secrets.contains(s)))
                .cloned()
                .collect();
            if !secrets.is_empty() {
                self.secrets.insert(function.slug.clone(), secrets);
            }
        }
    }
}

/// The [`NeonDeploy`] of an environment running the functions `slugs`, from `release` and
/// `manifest`: `None` without a manifest or a function. An error (as text) when the manifest
/// isn't `release`'s, there is no release to pin, it lacks one of `slugs`, one of `slugs`
/// [requires](crate::distribution::DistributionFunction::requires) a function `slugs` leaves out,
/// or `release` names no web origin.
pub(crate) fn resolve(
    release: Option<&NeonRelease>,
    manifest: Option<&DistributionManifest>,
    slugs: &[String],
) -> Result<Option<NeonDeploy>, String> {
    let Some(manifest) = manifest else {
        return Ok(None);
    };
    let release = release.ok_or(
        "a release manifest was given, but no `[context.neon_release]` pins the release it is \
         from",
    )?;
    let manifest_version = manifest.version();
    if manifest_version != release.version() {
        return Err(format!(
            "the release manifest is v{manifest_version}'s, but `[context.neon_release]` pins \
             v{}",
            release.version()
        ));
    }
    if slugs.is_empty() {
        return Ok(None);
    }
    let missing: Vec<&str> = slugs
        .iter()
        .filter(|s| !manifest.functions.contains_key(*s))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "release v{} has no function {} (it ships {})",
            release.version(),
            quoted(missing.iter().copied()),
            quoted(manifest.functions.keys().map(String::as_str)),
        ));
    }
    let unmet: Vec<String> = slugs
        .iter()
        .filter_map(|slug| {
            let lacking: Vec<&str> = manifest.functions[slug]
                .requires
                .iter()
                .filter(|r| !slugs.contains(r))
                .map(String::as_str)
                .collect();
            (!lacking.is_empty()).then(|| format!("`{slug}` needs {}", quoted(lacking.into_iter())))
        })
        .collect();
    if !unmet.is_empty() {
        return Err(format!(
            "in release v{}, {}, which the environment doesn't run as Neon Functions; add the \
             modules that provide them",
            release.version(),
            unmet.join("; "),
        ));
    }
    let web_origin = release.web_origin.clone().ok_or(
        "`[context.neon_release]` names no `web_origin`, the https origin serving the Neon Auth \
         pages, which the deploy repository's deploy.toml needs (`[web] origin`)",
    )?;
    Ok(Some(NeonDeploy {
        version: release.version().to_owned(),
        repository: release.repository.clone(),
        web_origin,
        commit: manifest.commit.clone(),
        functions: slugs.to_vec(),
        dir: NEON_DEPLOY_DIR.to_owned(),
        env: BTreeMap::new(),
        secrets: BTreeMap::new(),
        optional_secrets: slugs
            .iter()
            .map(|slug| (slug, &manifest.functions[slug].optional_secrets))
            .filter(|(_, optional)| !optional.is_empty())
            .map(|(slug, optional)| (slug.clone(), optional.clone()))
            .collect(),
        trusted_domains: Vec::new(),
        trestle_version: None,
    }))
}

fn quoted<'a>(names: impl Iterator<Item = &'a str>) -> String {
    names
        .map(|n| format!("`{n}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

impl NeonDeploy {
    /// The deploy repository's `deploy.toml`: the release and functions, the plan's env and
    /// trusted domains, and `trestle init`'s starter branch policy (the default branch
    /// protected, `preview/*` expiring after 7 days). The Neon project comes from
    /// `NEON_PROJECT_ID`.
    pub fn deploy_config(&self) -> DeployConfig {
        DeployConfig {
            schema: DEPLOY_CONFIG_SCHEMA,
            functions: Some(self.functions.clone()),
            release: Release {
                version: self.version.clone(),
                repository: self.repository.clone(),
            },
            neon: Default::default(),
            web: Web {
                origin: self.web_origin.clone(),
            },
            function: self
                .env
                .iter()
                .map(|(slug, env)| {
                    let settings = FunctionSettings {
                        env: env.clone(),
                        ..FunctionSettings::default()
                    };
                    (slug.clone(), settings)
                })
                .collect(),
            auth: Auth {
                trusted_domains: self.trusted_domains.clone(),
                cli_client: None,
            },
            branches: vec![
                BranchRule {
                    pattern: DEFAULT_BRANCH_MATCH.into(),
                    protected: Some(true),
                    parent: None,
                    ttl: None,
                    compute: None,
                },
                BranchRule {
                    pattern: "preview/*".into(),
                    protected: None,
                    parent: None,
                    ttl: Some("7d".into()),
                    compute: None,
                },
            ],
        }
    }

    /// [`deploy_config`](Self::deploy_config) as the file, with a header.
    pub fn deploy_config_file(&self) -> String {
        let body = self.deploy_config().to_toml();
        format!(
            "# The release this repository deploys to Neon.\n\
             # `trestle deploy <branch>` deploys it; bump `release.version` to upgrade.\n\
             # Rendered by `trestle env render` from env.toml's `[context.neon_release]`.\n\n\
             {body}"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> DistributionManifest {
        crate::distribution::tests::shipping("0.0.6", &["authz", "unitycatalog"])
    }

    fn release(version: &str) -> NeonRelease {
        NeonRelease {
            version: version.into(),
            repository: None,
            web_origin: Some(ORIGIN.into()),
        }
    }

    const ORIGIN: &str = "https://auth.example.com";

    #[test]
    fn a_manifest_is_checked_against_the_pin_and_the_functions() {
        let slugs = vec!["unitycatalog".to_owned()];
        assert_eq!(resolve(Some(&release("0.0.6")), None, &slugs), Ok(None));
        let deploy = resolve(Some(&release("v0.0.6")), Some(&manifest()), &slugs)
            .unwrap()
            .unwrap();
        assert_eq!(deploy.version, "0.0.6");
        assert_eq!(deploy.web_origin, ORIGIN);
        assert!(deploy.optional_secrets.is_empty());
        // No functions: nothing to deploy.
        assert_eq!(
            resolve(Some(&release("0.0.6")), Some(&manifest()), &[]),
            Ok(None)
        );

        let err = resolve(None, Some(&manifest()), &slugs).unwrap_err();
        assert!(err.contains("[context.neon_release]"), "{err}");
        let err = resolve(Some(&release("0.0.7")), Some(&manifest()), &slugs).unwrap_err();
        assert!(err.contains("v0.0.6's") && err.contains("v0.0.7"), "{err}");
        let err = resolve(
            Some(&release("0.0.6")),
            Some(&manifest()),
            &["headwaters".to_owned()],
        )
        .unwrap_err();
        assert!(
            err.contains("no function `headwaters`") && err.contains("`authz`, `unitycatalog`"),
            "{err}"
        );
    }

    #[test]
    fn a_deploy_needs_a_web_origin() {
        let bare = NeonRelease {
            web_origin: None,
            ..release("0.0.6")
        };
        let slugs = vec!["unitycatalog".to_owned()];
        let err = resolve(Some(&bare), Some(&manifest()), &slugs).unwrap_err();
        assert!(
            err.contains("names no `web_origin`") && err.contains("`[web] origin`"),
            "{err}"
        );
        // Nothing to deploy, nothing to serve the pages for.
        assert_eq!(resolve(Some(&bare), None, &slugs), Ok(None));
        assert_eq!(resolve(Some(&bare), Some(&manifest()), &[]), Ok(None));
        // The pin's other faults come first.
        let err = resolve(
            Some(&NeonRelease {
                web_origin: None,
                ..release("0.0.7")
            }),
            Some(&manifest()),
            &slugs,
        )
        .unwrap_err();
        assert!(err.contains("v0.0.7"), "{err}");
    }

    #[test]
    fn the_release_s_optional_secrets_are_carried_for_the_planned_functions() {
        let mut released = manifest();
        for slug in ["authz", "unitycatalog"] {
            let f = released.functions.get_mut(slug).unwrap();
            f.secrets = vec!["NEON_API_KEY".into()];
            f.optional_secrets =
                BTreeMap::from([("NEON_API_KEY".into(), "credential vending".into())]);
        }
        let deploy = resolve(
            Some(&release("0.0.6")),
            Some(&released),
            &["unitycatalog".to_owned()],
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            deploy.optional_secrets,
            BTreeMap::from([(
                "unitycatalog".to_owned(),
                BTreeMap::from([("NEON_API_KEY".to_owned(), "credential vending".to_owned())])
            )])
        );
    }

    #[test]
    fn a_function_the_release_requires_must_be_planned_too() {
        let mut released = manifest();
        released
            .functions
            .get_mut("unitycatalog")
            .unwrap()
            .requires
            .push("authz".into());
        let pin = release("0.0.6");
        let err = resolve(Some(&pin), Some(&released), &["unitycatalog".to_owned()]).unwrap_err();
        assert!(
            err.contains("`unitycatalog` needs `authz`") && err.contains("v0.0.6"),
            "{err}"
        );
        let both = ["authz".to_owned(), "unitycatalog".to_owned()];
        let deploy = resolve(Some(&pin), Some(&released), &both)
            .unwrap()
            .unwrap();
        assert_eq!(deploy.functions, both);
    }

    #[test]
    fn the_plans_own_wiring_is_what_the_release_lacks() {
        let mut released = manifest();
        let uc = released.functions.get_mut("unitycatalog").unwrap();
        uc.env
            .insert("UC_SERVER_CONFIG_YAML".into(), "from the release".into());
        uc.secrets.push("UC_SERVER_KEK".into());
        let planned = crate::HostedFunction {
            site: crate::SiteId::of("neon"),
            slug: "unitycatalog".into(),
            url: String::new(),
            env: [
                ("UC_SERVER_CONFIG_YAML", "from the release"),
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "https://otel.example.com"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect(),
            secrets: vec!["UC_SERVER_KEK".into(), "OTEL_TOKEN".into()],
        };
        let mut deploy = resolve(
            Some(&release("0.0.6")),
            Some(&released),
            &["unitycatalog".to_owned()],
        )
        .unwrap()
        .unwrap();
        deploy.add_plan_wiring([&planned], &released);
        assert_eq!(
            deploy.env["unitycatalog"],
            BTreeMap::from([(
                "OTEL_EXPORTER_OTLP_ENDPOINT".to_owned(),
                "https://otel.example.com".to_owned()
            )])
        );
        assert_eq!(deploy.secrets["unitycatalog"], ["OTEL_TOKEN"]);
        let toml = deploy.deploy_config_file();
        assert!(
            toml.contains("[function.unitycatalog.env]")
                && toml.contains("OTEL_EXPORTER_OTLP_ENDPOINT = \"https://otel.example.com\""),
            "{toml}"
        );
        assert_eq!(DeployConfig::parse(&toml).unwrap(), deploy.deploy_config());
        // Nothing beyond the release: nothing recorded.
        let mut plain = resolve(
            Some(&release("0.0.6")),
            Some(&released),
            &["unitycatalog".to_owned()],
        )
        .unwrap()
        .unwrap();
        let same = crate::HostedFunction {
            env: released.functions["unitycatalog"].env.clone(),
            secrets: released.functions["unitycatalog"].secrets.clone(),
            ..planned
        };
        plain.add_plan_wiring([&same], &released);
        assert!(plain.env.is_empty() && plain.secrets.is_empty());
    }
}
