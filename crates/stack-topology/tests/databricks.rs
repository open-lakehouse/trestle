//! The Databricks site: a module runs as a Databricks App (`Provides::app`), deployed from the
//! environment's asset bundle, on the workspace's Lakebase; the workspace's Unity Catalog and
//! MLflow stand in for servers the stack runs.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use olai_stack_topology::{
    Catalog, ClientValue, DataModule, DatabricksSite, HostedConnection, HostedResource,
    HostedVendor, ModuleId, Plan, PlanCtx, PlanError, ReachEdge, Selection, SiteId,
    SiteRequirements, UrlPart, baseline_catalog,
};

const FACTORY: &str = "factory-server";

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// luminescent's factory server, from the scenario's module manifest.
fn factory() -> DataModule {
    let path = repo_root().join("test/scenarios/databricks/factory-server.module.yaml");
    let text = std::fs::read_to_string(&path).unwrap();
    serde_yaml::from_str(&text).unwrap()
}

fn catalog_with(module: DataModule) -> Catalog {
    let mut catalog = baseline_catalog();
    catalog.insert(Arc::new(module));
    catalog
}

fn app(site: Option<&str>) -> HostedResource {
    HostedResource {
        cloud: None,
        site: site.map(Into::into),
        vendor: Some(HostedVendor::DatabricksApp),
        connection: HostedConnection::App { url: None },
    }
}

/// The factory server as an app, beside `others`.
fn selection(others: &[&str]) -> Selection {
    let mut modules = vec![FACTORY];
    modules.extend_from_slice(others);
    let mut selection = Selection::modules(modules);
    selection.hosted.insert(ModuleId::from(FACTORY), app(None));
    selection
}

fn plan_with(catalog: &Catalog, selection: &Selection) -> Result<Plan, PlanError> {
    let ctx = PlanCtx {
        env_name: "dbx".into(),
        databricks: Some(DatabricksSite {
            profile: Some("work".into()),
        }),
        ..PlanCtx::default()
    };
    catalog.plan(selection, &ctx)
}

fn plan(selection: &Selection) -> Result<Plan, PlanError> {
    plan_with(&catalog_with(factory()), selection)
}

fn file<'a>(files: &'a [olai_stack_topology::OutputFile], path: &str) -> &'a str {
    &files
        .iter()
        .find(|f| f.path == path)
        .unwrap_or_else(|| panic!("no {path}"))
        .contents
}

#[test]
fn the_factory_manifest_declares_an_app() {
    let app = factory().provides.app.expect("an app");
    assert_eq!(app.name, "factory-server");
    assert!(app.has_valid_name());
    assert_eq!(app.database.unwrap().permission, "CAN_CONNECT_AND_CREATE");
    assert!(app.files.iter().any(|f| f.path == "factory-server.gz"));
}

#[test]
fn an_app_on_its_workspaces_lakebase_plans_and_renders_a_bundle() {
    let plan = plan(&selection(&["lakebase"])).unwrap();
    let app = &plan.stack_facts.apps[FACTORY];
    assert_eq!(app.site, SiteId::of("databricks"));
    assert_eq!(
        app.database,
        Some(("factory".into(), ModuleId::from("lakebase")))
    );
    // Nothing of it runs in the stack.
    let out = plan.materialize().unwrap();
    assert!(!file(&out.files, "compose.yaml").contains(FACTORY));

    let yml = file(&out.files, "databricks/databricks.yml");
    assert!(yml.contains("name: trestle_dbx"), "{yml}");
    assert!(yml.contains("profile: \"work\""), "{yml}");
    assert!(
        yml.contains("source_code_path: ./apps/factory-server"),
        "{yml}"
    );
    assert!(
        yml.contains(
            "database: projects/${var.lakebase_project}/branches/${var.lakebase_branch}/databases/factory"
        ),
        "{yml}"
    );
    assert!(yml.contains("permission: CAN_CONNECT_AND_CREATE"), "{yml}");
    let app_yaml = file(&out.files, "databricks/apps/factory-server/app.yaml");
    assert!(app_yaml.contains("value: \"lakebase\""), "{app_yaml}");
    assert!(
        app_yaml.contains("valueFrom: \"factory-omnigent-client-secret\""),
        "{app_yaml}"
    );
    assert!(
        file(&out.files, "databricks/.gitignore").contains("apps/factory-server/factory-server.gz")
    );

    // The README deploys the bundle, after creating the database the app is granted.
    let titles: Vec<&str> = out.deploy.iter().map(|s| s.title.as_str()).collect();
    let deploy = titles
        .iter()
        .position(|t| *t == "Deploy the Databricks Apps")
        .expect("a bundle step");
    let databases = titles
        .iter()
        .position(|t| *t == "Create the databases")
        .unwrap();
    assert!(databases < deploy, "{titles:?}");
    let script = file(&out.files, "deploy/databricks-deploy.sh");
    for command in [
        "databricks bundle validate -p 'work'",
        "databricks bundle deploy -p 'work'",
        "databricks bundle run 'factory_server' -p 'work'",
    ] {
        assert!(script.contains(command), "{script}");
    }
    let lakebase = file(&out.files, "deploy/lakebase-databases.sh");
    assert!(
        lakebase.contains("databricks postgres create-database"),
        "{lakebase}"
    );
}

#[test]
fn the_workspace_lists_what_it_must_supply() {
    let plan = plan(&selection(&["lakebase"])).unwrap();
    let Some(SiteRequirements::Databricks(req)) = plan.site_requirements(&SiteId::of("databricks"))
    else {
        panic!("the workspace has requirements");
    };
    assert_eq!(req.apps, ["factory-server"]);
    assert_eq!(req.databases, ["factory"]);
    assert!(req.secrets.contains(&"factory-github-app-key".to_string()));
    assert!(
        req.vars.contains(&"LAKEBASE_HOST".to_string()),
        "{:?}",
        req.vars
    );
    // Nothing is on a Neon branch.
    assert!(plan.neon_requirements().is_empty());
}

#[test]
fn an_app_cant_reach_the_stacks_postgres() {
    // Without a Lakebase, the stack's own Postgres serves its database: out of its reach.
    let err = plan(&selection(&[])).unwrap_err();
    let PlanError::Unreachable {
        consumer,
        provider,
        edge,
        hint,
    } = err
    else {
        panic!("{err}");
    };
    assert_eq!(consumer, ModuleId::from(FACTORY));
    assert_eq!(provider, ModuleId::from("postgres"));
    assert_eq!(
        edge,
        ReachEdge::Database {
            name: "factory".into()
        }
    );
    assert!(hint.contains("in the same Databricks workspace"), "{hint}");
}

#[test]
fn an_app_is_granted_only_its_own_workspaces_lakebase() {
    // Another workspace's Lakebase is reachable, but no app resource can grant it.
    let mut other = selection(&["lakebase"]);
    other.hosted.insert(
        ModuleId::from("lakebase"),
        HostedResource {
            cloud: None,
            site: Some("other".into()),
            vendor: Some(HostedVendor::DatabricksLakebase),
            connection: HostedConnection::Postgres {
                host: "${LAKEBASE_HOST}".into(),
                port: 5432,
                database: "{name}".into(),
                username: "${LAKEBASE_USER}".into(),
                password: "${LAKEBASE_PASSWORD}".into(),
                ssl_mode: None,
            },
        },
    );
    let err = plan(&other).unwrap_err();
    assert!(
        matches!(&err, PlanError::InvalidHosted { module, reason }
            if module.as_str() == FACTORY && reason.contains("databricks:other")),
        "{err}"
    );

    // Nor is a Neon database.
    let neon = selection(&["hosted-postgres"]);
    let mut neon = neon;
    neon.hosted.insert(
        ModuleId::from("hosted-postgres"),
        HostedResource {
            cloud: None,
            site: None,
            vendor: Some(HostedVendor::Neon),
            connection: HostedConnection::Postgres {
                host: "${PGHOST}".into(),
                port: 5432,
                database: "{name}".into(),
                username: "${PGUSER}".into(),
                password: "${PGPASSWORD}".into(),
                ssl_mode: None,
            },
        },
    );
    assert!(matches!(
        plan(&neon).unwrap_err(),
        PlanError::InvalidHosted { .. }
    ));
}

#[test]
fn an_app_calling_a_compose_service_is_unreachable() {
    // An app consuming MLflow's tracking API, with MLflow in the stack.
    let mut module = factory();
    module.provides.client_env.insert(
        "MLFLOW_TRACKING_URI".into(),
        ClientValue::module_endpoint("mlflow", "mlflow", "tracking", UrlPart::Origin),
    );
    let catalog = catalog_with(module);
    let err = plan_with(&catalog, &selection(&["lakebase", "mlflow"])).unwrap_err();
    assert!(
        matches!(&err, PlanError::Unreachable { provider, edge: ReachEdge::Api { key }, .. }
            if provider.as_str() == "mlflow" && key == "MLFLOW_TRACKING_URI"),
        "{err}"
    );

    // Its app.yaml naming a function's URL while the module runs in the stack.
    let mut module = factory();
    module.provides.app.as_mut().unwrap().env.insert(
        "UNITY_CATALOG_URL".into(),
        "${UNITYCATALOG_FUNCTION_URL}".into(),
    );
    let catalog = catalog_with(module);
    let err = plan_with(&catalog, &selection(&["lakebase", "unity-catalog-rs"])).unwrap_err();
    assert!(
        matches!(&err, PlanError::Unreachable { provider, edge: ReachEdge::AppEnv { var }, .. }
            if provider.as_str() == "unity-catalog-rs" && var == "UNITYCATALOG_FUNCTION_URL"),
        "{err}"
    );
}

#[test]
fn only_a_module_with_an_app_spec_runs_as_an_app() {
    let mut selection = Selection::modules(["mlflow"]);
    selection.hosted.insert(ModuleId::from("mlflow"), app(None));
    let err = plan(&selection).unwrap_err();
    assert!(
        matches!(&err, PlanError::InvalidHosted { reason, .. } if reason.contains("Databricks App")),
        "{err}"
    );
    // Nor does a function vendor host an app.
    let mut selection = selection_with_vendor(HostedVendor::NeonFunction);
    selection.modules.retain(|m| m.as_str() != "lakebase");
    assert!(matches!(
        plan(&selection).unwrap_err(),
        PlanError::InvalidHosted { .. }
    ));
}

fn selection_with_vendor(vendor: HostedVendor) -> Selection {
    let mut selection = selection(&["lakebase"]);
    selection.hosted.insert(
        ModuleId::from(FACTORY),
        HostedResource {
            vendor: Some(vendor),
            ..app(None)
        },
    );
    selection
}

#[test]
fn the_workspaces_unity_catalog_is_mlflows_registry() {
    let plan = plan_with(
        &baseline_catalog(),
        &Selection::modules(["mlflow", "databricks-unity-catalog", "lakebase"]),
    )
    .unwrap();
    assert_eq!(
        plan.stack_facts
            .serves("unity-catalog")
            .map(ModuleId::as_str),
        Some("databricks-unity-catalog")
    );
    let env = plan.client_env(olai_stack_topology::Vantage::Host);
    assert_eq!(env.get("MLFLOW_REGISTRY_URI"), Some("databricks-uc"));
    let out = plan.materialize().unwrap();
    let mlflow = file(&out.files, "modules/mlflow/compose.yaml");
    assert!(mlflow.contains("- \"databricks-uc\""), "{mlflow}");
    // The registry's SDK fetches its tokens from the launcher's endpoint, on the host.
    let fragment: serde_yaml::Value = serde_yaml::from_str(mlflow).unwrap();
    assert_eq!(
        fragment["services"]["mlflow"]["extra_hosts"],
        serde_yaml::from_str::<serde_yaml::Value>("[\"host.docker.internal:host-gateway\"]")
            .unwrap()
    );
    // UC doesn't run in the stack: MLflow waits for nothing of it.
    assert!(!mlflow.contains("unitycatalog:\n"), "{mlflow}");
    assert!(!file(&out.files, "compose.yaml").contains("unitycatalog"));
    // The workspace's services are drawn in its group.
    let graph = olai_stack_topology::projection::graph_dto(&plan);
    let uc = graph
        .nodes
        .iter()
        .find(|n| n.id == "databricks-unity-catalog")
        .unwrap();
    assert_eq!(uc.group_key().as_deref(), Some("databricks"));
}

/// `databricks bundle validate` on the scenario's rendered bundle, against the workspace of
/// the profile `TRESTLE_DATABRICKS_PROFILE` names. It deploys nothing. Skipped unless the
/// Databricks CLI is installed and the variable is set.
#[test]
fn the_rendered_bundle_validates() {
    let Ok(profile) = std::env::var("TRESTLE_DATABRICKS_PROFILE") else {
        eprintln!("skipped: TRESTLE_DATABRICKS_PROFILE is not set");
        return;
    };
    if Command::new("databricks")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipped: the Databricks CLI is not installed");
        return;
    }
    let plan = plan(&selection(&["lakebase"])).unwrap();
    let out = plan.materialize().unwrap();
    let root = std::env::temp_dir().join(format!("trestle-bundle-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for f in out
        .files
        .iter()
        .filter(|f| f.path.starts_with("databricks/"))
    {
        let path = root.join(&f.path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &f.contents).unwrap();
    }
    // Stand-ins for the files the app's directory gets before a deploy.
    let app = root.join("databricks/apps/factory-server");
    std::fs::write(app.join("factory-server.gz"), b"placeholder").unwrap();
    std::fs::create_dir_all(app.join("control-room")).unwrap();
    std::fs::write(app.join("control-room/index.html"), b"placeholder").unwrap();

    let output = Command::new("databricks")
        .args(["bundle", "validate", "-p", &profile])
        .current_dir(root.join("databricks"))
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        output.status.success(),
        "bundle validate failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
