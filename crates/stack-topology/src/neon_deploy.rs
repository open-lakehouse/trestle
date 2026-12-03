//! The Neon deploy repository of an environment with Neon-hosted functions (#364).
//!
//! The functions an environment runs on a Neon branch come from a release of
//! [luminescent-lakehouse](https://github.com/open-lakehouse/luminescent-lakehouse), deployed
//! with its `luminescent` CLI from a repository of the deployer's own: a `luminescent.toml`
//! pinning the release, a `neon.ts`, a `package.json`, a `.gitignore` and a deploy workflow
//! (what `luminescent init` writes). Given the release pin ([`PlanCtx::neon_release`]) and
//! that release's `manifest.json` ([`PlanCtx::release_manifest`], passed in as data: the
//! planner does no I/O), the plan carries a [`NeonDeploy`] and the bundle gets that repository
//! under [`NEON_DEPLOY_DIR`]; each function's env and secrets then come from the manifest.
//! Without a manifest nothing changes: each function gets a markdown deploy step.
//!
//! [`PlanCtx::neon_release`]: crate::PlanCtx::neon_release
//! [`PlanCtx::release_manifest`]: crate::PlanCtx::release_manifest

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The schema of a release's `manifest.json` this planner reads.
pub const RELEASE_MANIFEST_SCHEMA: u32 = 1;

/// The schema of the `luminescent.toml` it writes.
pub const LUMINESCENT_CONFIG_SCHEMA: u32 = 1;

/// The repository whose GitHub releases a [`NeonRelease`] names, unless it says otherwise.
pub const DEFAULT_RELEASE_REPOSITORY: &str = "open-lakehouse/luminescent-lakehouse";

/// The origin of the shared Neon Auth pages, unless a [`NeonRelease`] says otherwise.
pub const DEFAULT_WEB_ORIGIN: &str = "https://luminescent-lakehouse.vercel.app";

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
    /// The GitHub repository whose releases it is ([`DEFAULT_RELEASE_REPOSITORY`] when `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// The origin serving the Neon Auth pages: `https`, no path or port
    /// ([`DEFAULT_WEB_ORIGIN`] when `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_origin: Option<String>,
}

impl NeonRelease {
    /// The version without a leading `v`.
    pub fn version(&self) -> &str {
        self.version.strip_prefix('v').unwrap_or(&self.version)
    }
}

/// A release's `manifest.json` (schema 1), as far as the planner reads it: its version and
/// commit, and each function's env and secrets. Other fields are ignored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    /// Its schema ([`RELEASE_MANIFEST_SCHEMA`]).
    pub schema: u32,
    /// The release's version.
    pub version: String,
    /// The commit the release was built from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Its functions, by slug.
    pub functions: BTreeMap<String, ManifestFunction>,
}

/// A function of a [`ReleaseManifest`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFunction {
    /// Its display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The non-secret env it is deployed with.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// The secrets set on it once per branch, by name.
    #[serde(default)]
    pub secrets: Vec<String>,
    /// The database it keeps its state in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// Its OAuth protected resource (the `aud` of the tokens it accepts), when it has one.
    #[serde(
        default,
        rename = "oauthResource",
        skip_serializing_if = "Option::is_none"
    )]
    pub oauth_resource: Option<String>,
    /// The functions (slugs) it doesn't work without, when the release says
    /// (luminescent-lakehouse#304). A plan running it must run them too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
}

impl ReleaseManifest {
    /// Parse a release's `manifest.json`; an error for invalid JSON or a schema other than
    /// [`RELEASE_MANIFEST_SCHEMA`] (checked first, so a newer manifest fails on its schema).
    pub fn from_json(json: &str) -> Result<Self, String> {
        let value: serde_json::Value =
            serde_json::from_str(json).map_err(|e| format!("not JSON: {e}"))?;
        match value.get("schema").and_then(serde_json::Value::as_u64) {
            Some(n) if n == u64::from(RELEASE_MANIFEST_SCHEMA) => {}
            Some(n) => {
                return Err(format!(
                    "`schema = {n}` is not supported (this trestle reads schema \
                     {RELEASE_MANIFEST_SCHEMA})"
                ));
            }
            None => return Err("no integer `schema`".into()),
        }
        serde_json::from_value(value).map_err(|e| e.to_string())
    }
}

/// How an environment's Neon Functions are deployed: from the release
/// [`version`](Self::version), with the deploy repository under [`NEON_DEPLOY_DIR`] (see the
/// [module docs](self)). A template reads it as `stack.neon_deploy`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NeonDeploy {
    /// The release's version, without a leading `v`.
    pub version: String,
    /// The repository whose release it is, when not [`DEFAULT_RELEASE_REPOSITORY`].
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
    /// active integrations reach their providers. `luminescent.toml`'s `[function.<slug>] env`.
    pub env: BTreeMap<String, BTreeMap<String, String>>,
    /// The secrets the plan needs on a function beyond its release's, by slug. The release's
    /// `luminescent secrets check` doesn't know them, so the deploy step names them.
    pub secrets: BTreeMap<String, Vec<String>>,
    /// Origins each branch's Neon Auth must trust besides the web origin: the stack gateway's,
    /// when it signs users in with Neon Auth. `luminescent.toml`'s `[auth] trusted_domains`.
    pub trusted_domains: Vec<String>,
}

impl NeonDeploy {
    /// Record what `functions` (as the plan settled them) hold beyond `manifest`'s.
    pub(crate) fn add_plan_wiring<'a>(
        &mut self,
        functions: impl IntoIterator<Item = &'a crate::HostedFunction>,
        manifest: &ReleaseManifest,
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
/// isn't `release`'s, there is no release to pin, it lacks one of `slugs`, or one of `slugs`
/// [requires](ManifestFunction::requires) a function `slugs` leaves out.
pub(crate) fn resolve(
    release: Option<&NeonRelease>,
    manifest: Option<&ReleaseManifest>,
    slugs: &[String],
) -> Result<Option<NeonDeploy>, String> {
    let Some(manifest) = manifest else {
        return Ok(None);
    };
    let release = release.ok_or(
        "a release manifest was given, but no `[context.neon_release]` pins the release it is \
         from",
    )?;
    let manifest_version = manifest
        .version
        .strip_prefix('v')
        .unwrap_or(&manifest.version);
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
    Ok(Some(NeonDeploy {
        version: release.version().to_owned(),
        repository: release.repository.clone(),
        web_origin: release
            .web_origin
            .clone()
            .unwrap_or_else(|| DEFAULT_WEB_ORIGIN.to_owned()),
        commit: manifest.commit.clone(),
        functions: slugs.to_vec(),
        dir: NEON_DEPLOY_DIR.to_owned(),
        env: BTreeMap::new(),
        secrets: BTreeMap::new(),
        trusted_domains: Vec::new(),
    }))
}

fn quoted<'a>(names: impl Iterator<Item = &'a str>) -> String {
    names
        .map(|n| format!("`{n}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `luminescent.toml`, schema 1: the fields of luminescent's `Config` (its
/// `crates/migrate/src/config.rs`) trestle writes, in its order and with its serde rules, so
/// `toml` serializes it as `luminescent init` does. Strict, as luminescent reads it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LuminescentConfig {
    /// [`LUMINESCENT_CONFIG_SCHEMA`].
    pub schema: u32,
    /// The functions to deploy (all of the release's when `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub functions: Option<Vec<String>>,
    /// `[release]`.
    pub release: LuminescentRelease,
    /// `[web]`.
    pub web: LuminescentWeb,
    /// `[function.<slug>]`, per function.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub function: BTreeMap<String, LuminescentFunction>,
    /// `[auth]`.
    #[serde(default, skip_serializing_if = "LuminescentAuth::is_empty")]
    pub auth: LuminescentAuth,
    /// `[[branches]]`, first match wins.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub branches: Vec<LuminescentBranch>,
}

/// `[release]` of a [`LuminescentConfig`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LuminescentRelease {
    /// The release's version.
    pub version: String,
    /// Whose GitHub releases ([`DEFAULT_RELEASE_REPOSITORY`] when `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
}

/// `[web]` of a [`LuminescentConfig`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LuminescentWeb {
    /// The auth pages' origin.
    pub origin: String,
}

/// A `[function.<slug>]` of a [`LuminescentConfig`]: what trestle sets of it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LuminescentFunction {
    /// Non-secret env, over the release's.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

/// `[auth]` of a [`LuminescentConfig`]: what trestle sets of it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LuminescentAuth {
    /// Trusted domains besides the web origin, which `luminescent auth-setup` adds to each
    /// branch's Neon Auth.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_domains: Vec<String>,
}

impl LuminescentAuth {
    fn is_empty(&self) -> bool {
        self.trusted_domains.is_empty()
    }
}

/// A `[[branches]]` rule of a [`LuminescentConfig`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LuminescentBranch {
    /// A glob over the branch name, or `@default` (the project's default branch).
    #[serde(rename = "match")]
    pub pattern: String,
    /// Neon's branch protection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected: Option<bool>,
    /// The expiry of a branch `deploy` creates (`7d`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<String>,
    /// `never` or `legacy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authz_reset: Option<String>,
}

impl LuminescentConfig {
    /// The `luminescent.toml` of `deploy`: its release and functions, and `luminescent init`'s
    /// starter branch policy (the default branch protected, `preview/*` expiring after 7 days).
    /// The Neon project comes from `NEON_PROJECT_ID`.
    pub fn for_deploy(deploy: &NeonDeploy) -> Self {
        LuminescentConfig {
            schema: LUMINESCENT_CONFIG_SCHEMA,
            functions: Some(deploy.functions.clone()),
            release: LuminescentRelease {
                version: deploy.version.clone(),
                repository: deploy.repository.clone(),
            },
            web: LuminescentWeb {
                origin: deploy.web_origin.clone(),
            },
            function: deploy
                .env
                .iter()
                .map(|(slug, env)| (slug.clone(), LuminescentFunction { env: env.clone() }))
                .collect(),
            auth: LuminescentAuth {
                trusted_domains: deploy.trusted_domains.clone(),
            },
            branches: vec![
                LuminescentBranch {
                    pattern: "@default".into(),
                    protected: Some(true),
                    ttl: None,
                    authz_reset: None,
                },
                LuminescentBranch {
                    pattern: "preview/*".into(),
                    protected: None,
                    ttl: Some("7d".into()),
                    authz_reset: Some("legacy".into()),
                },
            ],
        }
    }

    /// The file, with `luminescent init`'s header.
    pub fn to_file(&self) -> String {
        let body = toml::to_string(self).expect("a LuminescentConfig serializes");
        format!(
            "# The luminescent lakehouse this repository deploys (docs: \
             https://github.com/{DEFAULT_RELEASE_REPOSITORY}/blob/main/docs/deployment.md).\n\
             # `luminescent deploy <branch>` deploys it; bump `release.version` to upgrade.\n\
             # Rendered by `trestle env render` from env.toml's `[context.neon_release]`.\n\n\
             {body}"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> ReleaseManifest {
        ReleaseManifest {
            schema: 1,
            version: "0.0.6".into(),
            commit: Some("abc".into()),
            functions: ["authz", "unitycatalog"]
                .into_iter()
                .map(|s| (s.to_owned(), ManifestFunction::default()))
                .collect(),
        }
    }

    fn release(version: &str) -> NeonRelease {
        NeonRelease {
            version: version.into(),
            repository: None,
            web_origin: None,
        }
    }

    #[test]
    fn a_manifest_is_checked_against_the_pin_and_the_functions() {
        let slugs = vec!["unitycatalog".to_owned()];
        assert_eq!(resolve(Some(&release("0.0.6")), None, &slugs), Ok(None));
        let deploy = resolve(Some(&release("v0.0.6")), Some(&manifest()), &slugs)
            .unwrap()
            .unwrap();
        assert_eq!(deploy.version, "0.0.6");
        assert_eq!(deploy.web_origin, DEFAULT_WEB_ORIGIN);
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
        // A manifest without `requires` (every release before luminescent-lakehouse#304) parses
        // as requiring nothing.
        let json = r#"{"schema": 1, "version": "0.0.6", "functions": {"unitycatalog": {}}}"#;
        let old = ReleaseManifest::from_json(json).unwrap();
        assert!(old.functions["unitycatalog"].requires.is_empty());
        let json = r#"{"schema": 1, "version": "0.0.6",
            "functions": {"unitycatalog": {"requires": ["authz"]}}}"#;
        let new = ReleaseManifest::from_json(json).unwrap();
        assert_eq!(new.functions["unitycatalog"].requires, ["authz"]);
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
        let toml = LuminescentConfig::for_deploy(&deploy).to_file();
        assert!(
            toml.contains("[function.unitycatalog.env]")
                && toml.contains("OTEL_EXPORTER_OTLP_ENDPOINT = \"https://otel.example.com\""),
            "{toml}"
        );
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

    #[test]
    fn only_schema_1_manifests_are_read() {
        let ok = r#"{"schema": 1, "version": "0.0.6", "functions": {}, "cli": {}}"#;
        assert_eq!(ReleaseManifest::from_json(ok).unwrap().version, "0.0.6");
        let newer = r#"{"schema": 2, "version": "0.1.0", "functions": []}"#;
        assert!(
            ReleaseManifest::from_json(newer)
                .unwrap_err()
                .contains("schema = 2")
        );
        assert!(ReleaseManifest::from_json(r#"{"version": "x"}"#).is_err());
        assert!(ReleaseManifest::from_json("nope").is_err());
    }
}
