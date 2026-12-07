//! The Neon deploy repository (#364): an environment whose Neon Functions deploy from a
//! luminescent-lakehouse release gets `neon/` (deploy.toml, neon.ts, package.json,
//! .gitignore, the workflow) and one deploy step, its functions' env and secrets come from the
//! release's manifest, and an environment without a manifest renders as before.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use olai_stack_topology::{
    DEPLOY_CONFIG_FILE, DeployConfig, DistributionManifest, EnvManifest, MaterializedOutput,
    NEON_DEPLOY_DIR, Plan, PlanError, PlatformFeature, RELEASE_MANIFEST_FILE, Secrets,
    baseline_catalog,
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

fn release_manifest() -> DistributionManifest {
    let path = scenario_dir().join(RELEASE_MANIFEST_FILE);
    DistributionManifest::from_json(&std::fs::read_to_string(path).unwrap()).unwrap()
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

#[test]
fn the_rendered_deploy_toml_is_a_valid_deploy_config() {
    let out = plan(&scenario(true)).materialize().unwrap();
    let rendered = file(&out, &format!("{NEON_DEPLOY_DIR}/{DEPLOY_CONFIG_FILE}"));

    // It is what trestle's own reader accepts (schema 1, strict), with exactly these values:
    // the release, the plan's functions, `init`'s branch policy.
    let config = DeployConfig::parse(rendered).unwrap_or_else(|e| panic!("{e}\n{rendered}"));
    assert_eq!(config.schema, 1);
    assert_eq!(config.release.version, "0.0.8");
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
    assert_eq!(config.web.origin, "https://auth.example.com");
    let rules: Vec<_> = config.branches.iter().map(|b| b.pattern.as_str()).collect();
    assert_eq!(rules, ["@default", "preview/*"]);
    assert!(!rendered.contains("authz_reset"), "{rendered}");
}

#[test]
fn a_function_section_is_valid_too() {
    let mut deploy = plan(&scenario(true)).stack_facts.neon_deploy.unwrap();
    deploy.env.insert(
        "unitycatalog".into(),
        [("UC_URL".to_owned(), "https://uc.example.com".to_owned())].into(),
    );
    let rendered = deploy.deploy_config_file();
    assert!(
        rendered.contains("[function.unitycatalog.env]"),
        "{rendered}"
    );
    let config = DeployConfig::parse(&rendered).unwrap();
    assert_eq!(
        config.settings("unitycatalog").env["UC_URL"],
        "https://uc.example.com"
    );
}

#[test]
fn the_deploy_repo_is_what_trestle_init_writes() {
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
            "deploy.toml",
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
    assert!(!workflow.contains("{{trestle_version}}"));
    // It deploys with trestle, from its release tarball checked against its sha256; the
    // planner doesn't know which trestle renders, so it takes the latest.
    assert!(
        workflow.contains(r#"trestle deploy "$BRANCH""#),
        "{workflow}"
    );
    assert!(
        workflow.contains(r#"sha256sum -c "$target.sha256""#),
        "{workflow}"
    );
    assert!(workflow.contains(r#"TRESTLE_VERSION: """#), "{workflow}");
    // A push deploys the Neon project's default branch, whatever Neon named it: the name is
    // resolved at deploy time, never assumed to be `main`.
    assert!(
        workflow.contains("BRANCH: ${{ inputs.branch || '@default' }}")
            && workflow.contains(r#"default: "@default""#),
        "{workflow}"
    );
    assert!(!workflow.contains("'main'"), "{workflow}");
    assert!(!workflow.contains("default: main"), "{workflow}");
    assert!(!workflow.contains("luminescent"), "{workflow}");
    assert!(file(&out, "neon/neon.ts").contains("./.trestle/release.ts"));
    // The job never pushes: its checkout keeps no token for `npm install`'s scripts to find.
    assert!(workflow.contains("persist-credentials: false"));

    // One step deploys every function, with `git push` or `trestle deploy`; the
    // per-function markdown steps are gone.
    let readme = file(&out, "README.md");
    assert!(readme.contains("Deploy the Neon Functions"), "{readme}");
    assert!(readme.contains("trestle deploy <branch>"));
    assert!(readme.contains("push it as a repository of its own"));
    assert!(!readme.contains("Deploy the function (`"), "{readme}");
    assert!(!readme.contains("neon functions deploy"), "{readme}");
    let script = file(&out, "deploy/neon-deploy.sh");
    assert!(script.contains("cd 'neon'"));
    assert!(script.contains(r#"trestle deploy "${NEON_BRANCH:-@default}""#));
    assert!(script.contains(r#"trestle secrets check "${NEON_BRANCH:-@default}""#));
    assert!(!script.contains(":-main"), "{script}");
    assert!(
        readme.contains("the Neon project's default branch"),
        "{readme}"
    );
    assert!(!readme.contains("deploys `main`"), "{readme}");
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
}

#[test]
fn without_a_manifest_the_functions_are_refused() {
    // Headwaters and Unity Catalog run as Neon Functions, whose URLs are public, and their
    // deployments don't authenticate their callers: without the release's manifest (which says
    // how each function does), the plan refuses them. A pin alone is no release.
    let refused = |manifest: &EnvManifest| match manifest.plan(&baseline_catalog()) {
        Err(PlanError::UnauthenticatedFunction { modules }) => {
            let mut names: Vec<String> = modules.iter().map(|m| m.to_string()).collect();
            names.sort();
            names
        }
        other => panic!(
            "expected UnauthenticatedFunction, got {:?}",
            other.map(|_| ())
        ),
    };
    let pinned = scenario(false);
    assert!(pinned.context.neon_release.is_some());
    let names = refused(&pinned);
    assert_eq!(names, ["headwaters", "unity-catalog-rs"]);
    let mut unpinned = pinned.clone();
    unpinned.context.neon_release = None;
    assert_eq!(refused(&unpinned), names);
    // With the manifest, the same selection plans, and its functions deploy from the repo.
    assert!(plan(&scenario(true)).stack_facts.neon_deploy.is_some());
}

#[test]
fn a_manifest_that_doesnt_fit_is_refused() {
    let refused = |manifest: &EnvManifest| match manifest.plan(&baseline_catalog()) {
        Err(PlanError::NeonRelease(reason)) => reason,
        other => panic!("expected a NeonRelease error, got {:?}", other.map(|_| ())),
    };

    // Another release's manifest.
    let mut other = scenario(true);
    other.context.neon_release.as_mut().unwrap().version = "0.0.9".into();
    assert!(refused(&other).contains("pins v0.0.9"));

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

    // A pin without the Neon Auth pages' origin: deploy.toml needs `[web] origin`, and
    // trestle has no default of its own.
    let mut originless = scenario(true);
    originless.context.neon_release.as_mut().unwrap().web_origin = None;
    let reason = refused(&originless);
    assert!(
        reason.contains("no `web_origin`") && reason.contains("`[web] origin`"),
        "{reason}"
    );

    // A release manifest of another schema doesn't parse at all.
    let newer = std::fs::read_to_string(scenario_dir().join(RELEASE_MANIFEST_FILE))
        .unwrap()
        .replacen("\"schema\": 1", "\"schema\": 2", 1);
    assert!(
        DistributionManifest::from_json(&newer)
            .unwrap_err()
            .to_string()
            .contains("schema = 2")
    );
}

#[test]
fn the_deploy_repo_runs_the_decision_point_unity_catalog_calls() {
    let out = plan(&scenario(true)).materialize().unwrap();
    let toml = file(&out, &format!("{NEON_DEPLOY_DIR}/deploy.toml"));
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
        "neon/deploy.toml",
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
        Some(DistributionManifest::from_json(&file(RELEASE_MANIFEST_FILE).contents).unwrap());
    let rendered = plan(&again).materialize().unwrap();
    assert_eq!(
        file("neon/deploy.toml").contents,
        self::file(&rendered, "neon/deploy.toml")
    );
}

#[test]
fn the_readme_names_the_release_s_optional_secrets() {
    let mut manifest = scenario(true);
    let mut release = release_manifest();
    release
        .functions
        .get_mut("unitycatalog")
        .unwrap()
        .optional_secrets
        .insert("NEON_API_KEY".into(), "credential vending".into());
    manifest.context.release_manifest = Some(release);
    let out = plan(&manifest).materialize().unwrap();
    let readme = file(&out, "README.md");
    assert!(
        readme.contains(
            "`NEON_API_KEY` on `unitycatalog` is optional: only credential vending needs it"
        ),
        "{readme}"
    );
    // The released manifest doesn't mark it: the README says nothing about it.
    let plain = plan(&scenario(true)).materialize().unwrap();
    assert!(!file(&plain, "README.md").contains("is optional"));
}
