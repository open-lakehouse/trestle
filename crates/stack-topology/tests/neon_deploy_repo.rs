//! The Neon deploy repository (#364): an environment whose Neon Functions deploy from a
//! luminescent-lakehouse release gets `neon/` (luminescent.toml, neon.ts, package.json,
//! .gitignore, the workflow) and one deploy step, its functions' env and secrets come from the
//! release's manifest, and an environment without a manifest renders as before.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use olai_stack_topology::{
    EnvManifest, LuminescentConfig, MaterializedOutput, NEON_DEPLOY_DIR, Plan, PlanError,
    PlatformFeature, RELEASE_MANIFEST_FILE, ReleaseManifest, Secrets, baseline_catalog,
};

fn scenario_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/scenarios/neon-hybrid")
}

/// The `neon-hybrid` scenario, with its placeholder secrets and (when `with_manifest`) its
/// release manifest, as `trestle env render` reads them.
fn scenario(with_manifest: bool) -> EnvManifest {
    let dir = scenario_dir();
    let mut manifest =
        EnvManifest::from_toml(&std::fs::read_to_string(dir.join("env.toml")).unwrap()).unwrap();
    let secrets: Secrets = std::fs::read_to_string(dir.join("secrets.env"))
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .collect();
    manifest.context.secrets = Some(secrets);
    if with_manifest {
        manifest.context.release_manifest = Some(release_manifest());
    } else {
        // Neon Auth checks the release's audiences: without its manifest, the scenario as it
        // was before it signed users in (no identity, no policy).
        manifest
            .selection
            .platform
            .set(PlatformFeature::Identity, None);
        manifest
            .selection
            .platform
            .set(PlatformFeature::Policy, None);
    }
    manifest
}

fn release_manifest() -> ReleaseManifest {
    let path = scenario_dir().join(RELEASE_MANIFEST_FILE);
    ReleaseManifest::from_json(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn plan(manifest: &EnvManifest) -> Plan {
    manifest.plan(&baseline_catalog()).unwrap()
}

fn file<'a>(out: &'a MaterializedOutput, path: &str) -> &'a str {
    &out.files
        .iter()
        .find(|f| f.path == path)
        .unwrap_or_else(|| panic!("no {path}"))
        .contents
}

/// Every key path of a TOML document: `a.b` for tables, `a[].b` inside arrays of tables. The
/// keys of `[function.<slug>]` and of a function's `env` are the user's, so they are `*`, and
/// `env`'s are not descended into.
fn key_paths(value: &toml::Value, prefix: &str, out: &mut BTreeSet<String>) {
    match value {
        toml::Value::Table(table) => {
            for (key, value) in table {
                let key = if prefix == "function" { "*" } else { key };
                let path = if prefix.is_empty() {
                    key.to_owned()
                } else {
                    format!("{prefix}.{key}")
                };
                out.insert(path.clone());
                if !path.ends_with(".env") {
                    key_paths(value, &path, out);
                }
            }
        }
        toml::Value::Array(items) if items.iter().all(toml::Value::is_table) => {
            for item in items {
                key_paths(item, &format!("{prefix}[]"), out);
            }
        }
        _ => {}
    }
}

fn keys_of(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    key_paths(&toml::from_str(text).unwrap(), "", &mut out);
    out
}

#[test]
fn the_rendered_luminescent_toml_has_only_schema_1_keys() {
    let out = plan(&scenario(true)).materialize().unwrap();
    let rendered = file(&out, "neon/luminescent.toml");

    // Every key luminescent's schema 1 knows (its documented example sets each one).
    let schema = keys_of(include_str!("fixtures/luminescent/luminescent.toml"));
    let keys = keys_of(rendered);
    let unknown: Vec<_> = keys.difference(&schema).collect();
    assert!(
        unknown.is_empty(),
        "not in schema 1: {unknown:?}\n{rendered}"
    );
    // The keys luminescent requires.
    for key in ["schema", "release", "release.version", "web", "web.origin"] {
        assert!(keys.contains(key), "{key} missing:\n{rendered}");
    }

    // And exactly these values: the release, the plan's functions, `init`'s branch policy.
    let config: LuminescentConfig = toml::from_str(rendered).unwrap();
    assert_eq!(config.schema, 1);
    assert_eq!(config.release.version, "0.0.7");
    assert_eq!(config.release.repository, None);
    assert_eq!(
        config.functions.as_deref(),
        Some(
            &[
                "headwaters".to_owned(),
                "authz".to_owned(),
                "unitycatalog".to_owned()
            ][..]
        )
    );
    assert_eq!(
        config.web.origin,
        "https://luminescent-lakehouse.vercel.app"
    );
    let rules: Vec<_> = config.branches.iter().map(|b| b.pattern.as_str()).collect();
    assert_eq!(rules, ["@default", "preview/*"]);
}

#[test]
fn a_function_section_has_only_schema_1_keys_too() {
    let mut deploy = plan(&scenario(true)).stack_facts.neon_deploy.unwrap();
    deploy.env.insert(
        "unitycatalog".into(),
        [("UC_URL".to_owned(), "https://uc.example.com".to_owned())].into(),
    );
    let rendered = LuminescentConfig::for_deploy(&deploy).to_file();
    let schema = keys_of(include_str!("fixtures/luminescent/luminescent.toml"));
    let keys = keys_of(&rendered);
    assert!(keys.contains("function.*.env"), "{rendered}");
    let unknown: Vec<_> = keys.difference(&schema).collect();
    assert!(
        unknown.is_empty(),
        "not in schema 1: {unknown:?}\n{rendered}"
    );
}

#[test]
fn the_deploy_repo_is_what_luminescent_init_writes() {
    let out = plan(&scenario(true)).materialize().unwrap();
    let repo: BTreeSet<&str> = out
        .files
        .iter()
        .filter_map(|f| f.path.strip_prefix(&format!("{NEON_DEPLOY_DIR}/")))
        .collect();
    assert_eq!(
        repo,
        BTreeSet::from([
            ".github/workflows/deploy.yml",
            ".gitignore",
            "luminescent.toml",
            "neon.ts",
            "package.json",
        ])
    );
    let package: serde_json::Value = serde_json::from_str(file(&out, "neon/package.json")).unwrap();
    assert_eq!(package["name"], "neon-hybrid");
    assert_eq!(package["devDependencies"]["neon"], "8.16.0");
    // Nothing secret in it: it is meant to be pushed.
    assert!(
        out.files
            .iter()
            .filter(|f| f.path.starts_with("neon/"))
            .all(|f| !f.sensitive)
    );
    let workflow = file(&out, "neon/.github/workflows/deploy.yml");
    assert!(!workflow.contains("{{repository}}"));
    // The job never pushes: its checkout keeps no token for `npm install`'s scripts to find.
    assert!(workflow.contains("persist-credentials: false"));

    // One step deploys every function, with `git push` or `luminescent deploy`; the
    // per-function markdown steps are gone.
    let readme = file(&out, "README.md");
    assert!(readme.contains("Deploy the Neon Functions"), "{readme}");
    assert!(readme.contains("luminescent deploy <branch>"));
    assert!(readme.contains("push it as a repository of its own"));
    assert!(!readme.contains("Deploy the function (`"), "{readme}");
    assert!(!readme.contains("neon functions deploy"), "{readme}");
    let script = file(&out, "deploy/neon-deploy.sh");
    assert!(script.contains("cd 'neon'"));
    assert!(script.contains(r#"luminescent deploy "${NEON_BRANCH:-main}""#));
}

#[test]
fn the_functions_env_and_secrets_come_from_the_manifest() {
    let req = plan(&scenario(true)).neon_requirements();
    let uc = req
        .functions
        .iter()
        .find(|f| f.slug == "unitycatalog")
        .unwrap();
    assert_eq!(
        uc.secrets,
        ["UC_SERVER_KEK", "AUTHZ_TOKEN_UNITYCATALOG", "NEON_API_KEY"]
    );
    let released = &release_manifest().functions["unitycatalog"];
    // The policy integration's `AUTHZ_URL` is the release's own `${AUTHZ_FUNCTION_URL}`, so the
    // plan adds nothing to it.
    assert_eq!(uc.env, released.env);
    assert_eq!(uc.env["AUTHZ_URL"], "${AUTHZ_FUNCTION_URL}");
    assert!(uc.env["UC_SERVER_CONFIG_YAML"].contains("AUTHZ_URL"));
    // The decision point too: the release's env replaces trestle's (`PDP_CALLERS`), as for
    // every released function.
    let authz = req.functions.iter().find(|f| f.slug == "authz").unwrap();
    assert_eq!(authz.env, release_manifest().functions["authz"].env);
    assert_eq!(authz.secrets, ["AUTHZ_TOKEN_UNITYCATALOG"]);

    // Without one, trestle's own configuration: the decision point runs on the branch, but
    // nothing of the plan wires Unity Catalog to it (the release does).
    let req = plan(&scenario(false)).neon_requirements();
    let uc = req
        .functions
        .iter()
        .find(|f| f.slug == "unitycatalog")
        .unwrap();
    assert_eq!(uc.secrets, ["UC_SERVER_KEK"]);
    assert!(!uc.env.contains_key("AUTHZ_URL"));
    let authz = req.functions.iter().find(|f| f.slug == "authz").unwrap();
    assert_eq!(authz.env["PDP_CALLERS"], "UNITYCATALOG=UnityCatalog");
}

#[test]
fn without_a_manifest_the_environment_renders_as_before() {
    let manifest = scenario(false);
    assert!(manifest.context.neon_release.is_some());
    let pinned = plan(&manifest).materialize().unwrap();
    // The pin alone changes nothing: the same files as with no pin at all.
    let mut unpinned = manifest.clone();
    unpinned.context.neon_release = None;
    let unpinned = plan(&unpinned).materialize().unwrap();
    let files = |out: &MaterializedOutput| {
        out.files
            .iter()
            .map(|f| (f.path.clone(), f.contents.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(files(&pinned), files(&unpinned));

    assert!(pinned.files.iter().all(|f| !f.path.starts_with("neon/")));
    assert!(
        pinned
            .files
            .iter()
            .all(|f| f.path != "deploy/neon-deploy.sh")
    );
    let readme = file(&pinned, "README.md");
    for module in ["headwaters", "unity-catalog-rs"] {
        assert!(
            readme.contains(&format!("Deploy the function (`{module}`)")),
            "{readme}"
        );
    }
    assert!(readme.contains("neon functions deploy"));
}

#[test]
fn a_manifest_that_doesnt_fit_is_refused() {
    let refused = |manifest: &EnvManifest| match manifest.plan(&baseline_catalog()) {
        Err(PlanError::NeonRelease(reason)) => reason,
        other => panic!("expected a NeonRelease error, got {:?}", other.map(|_| ())),
    };

    // Another release's manifest.
    let mut other = scenario(true);
    other.context.neon_release.as_mut().unwrap().version = "0.0.8".into();
    assert!(refused(&other).contains("pins v0.0.8"));

    // No pin for it.
    let mut unpinned = scenario(true);
    unpinned.context.neon_release = None;
    assert!(refused(&unpinned).contains("[context.neon_release]"));

    // A release without one of the environment's functions.
    let mut missing = scenario(true);
    missing
        .context
        .release_manifest
        .as_mut()
        .unwrap()
        .functions
        .remove("headwaters");
    let reason = refused(&missing);
    assert!(reason.contains("no function `headwaters`"), "{reason}");

    // A release manifest of another schema doesn't parse at all.
    let newer = std::fs::read_to_string(scenario_dir().join(RELEASE_MANIFEST_FILE))
        .unwrap()
        .replacen("\"schema\": 1", "\"schema\": 2", 1);
    assert!(
        ReleaseManifest::from_json(&newer)
            .unwrap_err()
            .contains("schema = 2")
    );
}

#[test]
fn the_deploy_repo_runs_the_decision_point_unity_catalog_calls() {
    let out = plan(&scenario(true)).materialize().unwrap();
    let toml = file(&out, &format!("{NEON_DEPLOY_DIR}/luminescent.toml"));
    assert!(
        toml.contains(r#"functions = ["headwaters", "authz", "unitycatalog"]"#),
        "{toml}"
    );
    // The release's env already reaches `authz`: no `[function.*]` wiring of the plan's own.
    assert!(!toml.contains("[function."), "{toml}");
}

#[test]
fn the_decision_point_function_brings_no_gateway_sign_in() {
    // Listed and hosted as a function, `olai-pdp` is deployed beside the functions that call
    // it; it doesn't make the gateway a policy engine, so no identity (Authelia) comes along.
    let out = plan(&scenario(true)).materialize().unwrap();
    let envoy = file(&out, "modules/envoy/envoy.yaml");
    assert!(!envoy.contains("ext_authz"), "{envoy}");
    assert!(
        out.files
            .iter()
            .all(|f| !f.path.starts_with("modules/authelia/")),
        "{:?}",
        out.files.iter().map(|f| &f.path).collect::<Vec<_>>()
    );
}

#[test]
fn a_function_the_release_requires_must_run_too() {
    // A release saying `unitycatalog` needs `authz` (luminescent-lakehouse#304) refuses an
    // environment without the decision point.
    let mut manifest = scenario(true);
    manifest
        .context
        .release_manifest
        .as_mut()
        .unwrap()
        .functions
        .get_mut("unitycatalog")
        .unwrap()
        .requires = vec!["authz".into()];
    assert!(manifest.plan(&baseline_catalog()).is_ok());
    manifest
        .selection
        .hosted
        .remove(&olai_stack_topology::ModuleId::from("olai-pdp"));
    manifest
        .selection
        .modules
        .retain(|m| m.as_str() != "olai-pdp");
    match manifest.plan(&baseline_catalog()) {
        Err(PlanError::NeonRelease(reason)) => {
            assert!(reason.contains("`unitycatalog` needs `authz`"), "{reason}")
        }
        other => panic!("expected a NeonRelease error, got {:?}", other.map(|_| ())),
    }
}

#[test]
fn the_release_pin_round_trips_through_env_toml() {
    let scenario = scenario(true);
    // A manifest written now, at the current version (10 added the pin).
    let fresh = EnvManifest::new(scenario.selection.clone(), scenario.context.clone());
    assert_eq!(fresh.version, EnvManifest::current_version());
    assert!(fresh.version >= 10);
    let text = fresh.to_toml().unwrap();
    assert!(text.contains("[context.neon_release]"), "{text}");
    // The release manifest is data for one render, never persisted.
    assert!(!text.contains("unitycatalog"), "{text}");
    let back = EnvManifest::from_toml(&text).unwrap();
    assert_eq!(back.context.neon_release, scenario.context.neon_release);
    assert_eq!(back.context.release_manifest, None);
}

#[test]
fn the_bundle_download_carries_the_deploy_repo_and_its_manifest() {
    use olai_stack_topology::projection::bundle_result_in;
    use olai_stack_topology::{LocalCredentials, PlanCtx};

    // As an editor's host passes it: the context as JSON, the release's manifest.json inside it.
    let scenario = scenario(false);
    let mut context = serde_json::to_value(&scenario.context).unwrap();
    context["release_manifest"] = serde_json::from_str(
        &std::fs::read_to_string(scenario_dir().join(RELEASE_MANIFEST_FILE)).unwrap(),
    )
    .unwrap();
    let ctx: PlanCtx = serde_json::from_value(context).unwrap();
    assert_eq!(ctx.release_manifest, Some(release_manifest()));
    // Serialized, the context never holds it.
    assert!(
        serde_json::to_value(&ctx)
            .unwrap()
            .get("release_manifest")
            .is_none()
    );

    let mut ctx = ctx;
    ctx.secrets = None;
    let bundle = bundle_result_in(&scenario.selection, ctx, &LocalCredentials::new()).unwrap();
    let file = |path: &str| {
        bundle
            .files
            .iter()
            .find(|f| f.path == path)
            .unwrap_or_else(|| panic!("no {path} in the bundle"))
    };
    for path in [
        "neon/luminescent.toml",
        "neon/neon.ts",
        "neon/package.json",
        "neon/.gitignore",
        "neon/.github/workflows/deploy.yml",
    ] {
        assert!(!file(path).sensitive, "{path}");
    }
    assert!(file("deploy/neon-deploy.sh").executable);

    // Unzipped, env.toml and neon-manifest.json render the same repository again.
    let env_toml = &file("env.toml").contents;
    assert!(!env_toml.contains("release_manifest"), "{env_toml}");
    let mut again = EnvManifest::from_toml(env_toml).unwrap();
    again.context.release_manifest =
        Some(ReleaseManifest::from_json(&file(RELEASE_MANIFEST_FILE).contents).unwrap());
    let rendered = plan(&again).materialize().unwrap();
    assert_eq!(
        file("neon/luminescent.toml").contents,
        self::file(&rendered, "neon/luminescent.toml")
    );
}
