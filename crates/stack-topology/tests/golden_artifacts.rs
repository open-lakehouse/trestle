//! End-to-end validation that the planner + renderers materialize *working* artifacts
//! (the compose, Postgres init, `.env`, and Envoy gateway config a Lakehouse dev
//! environment needs).
//!
//! The bar is **behavioral equivalence**, not byte-identity: the planner orders routes
//! most-specific-first and derives cluster names systematically, so these tests compare the
//! *meaning* of the rendered artifacts against the captured fixtures (parsed Envoy
//! routes/clusters, the database set, the env-var set, the include list) and assert the
//! rendered YAML is valid.
//!
//! Fixtures under `tests/fixtures/default/` are captured output for the default lakehouse
//! selection, with RustFS as the S3 store (the fixture's include list names `rustfs`).

mod support;

use std::collections::{BTreeMap, BTreeSet};

use olai_stack_topology::{AppUpstream, Catalog, PlanCtx, Selection, baseline_catalog, render_all};
use serde_yaml::Value;

const ENVOY_FIXTURE: &str = include_str!("fixtures/default/config/envoy.yaml");
const PG_FIXTURE: &str = include_str!("fixtures/default/config/init-databases.sh");
const COMPOSE_FIXTURE: &str = include_str!("fixtures/default/compose.yaml");

/// The default lakehouse selection used to capture the fixtures.
fn default_selection() -> Selection {
    Selection::modules(["envoy", "rustfs", "postgres", "unity-catalog-oss", "mlflow"])
}

fn render(selection: &Selection) -> olai_stack_topology::Artifacts {
    let p = baseline_catalog()
        .plan(
            selection,
            &PlanCtx {
                env_name: "lh-ref".into(),
                ..Default::default()
            },
        )
        .expect("plan should succeed");
    render_all(&p).unwrap()
}

/// One parsed Envoy route: prefix → (cluster, optional rewrite substitution).
type RouteMap = BTreeMap<String, (String, Option<String>)>;

/// Parse an Envoy config's routes into `prefix → (cluster, rewrite)` and its route
/// order (prefixes in declared order), plus its clusters as `name → host:port`.
fn parse_envoy(yaml: &str) -> (RouteMap, Vec<String>, BTreeMap<String, String>) {
    let doc: Value = serde_yaml::from_str(yaml).expect("rendered Envoy must be valid YAML");

    let vh = &doc["static_resources"]["listeners"][0]["filter_chains"][0]["filters"][0]["typed_config"]
        ["route_config"]["virtual_hosts"][0];
    let mut routes = RouteMap::new();
    let mut order = Vec::new();
    // An environment with no surface endpoints emits an empty (null) routes block.
    let empty = Vec::new();
    let route_seq = vh["routes"].as_sequence().unwrap_or(&empty);
    for r in route_seq {
        let prefix = r["match"]["prefix"].as_str().unwrap().to_string();
        let cluster = r["route"]["cluster"].as_str().unwrap().to_string();
        let rewrite = r["route"]["regex_rewrite"]["substitution"]
            .as_str()
            .map(|s| s.to_string());
        order.push(prefix.clone());
        routes.insert(prefix, (cluster, rewrite));
    }

    let mut clusters = BTreeMap::new();
    let no_clusters = Vec::new();
    let cluster_seq = doc["static_resources"]["clusters"]
        .as_sequence()
        .unwrap_or(&no_clusters);
    for c in cluster_seq {
        let name = c["name"].as_str().unwrap().to_string();
        let sock = &c["load_assignment"]["endpoints"][0]["lb_endpoints"][0]["endpoint"]["address"]
            ["socket_address"];
        let host = sock["address"].as_str().unwrap();
        let port = sock["port_value"].as_u64().unwrap();
        clusters.insert(name, format!("{host}:{port}"));
    }
    (routes, order, clusters)
}

#[test]
fn envoy_routes_and_clusters_match_trestle_semantically() {
    let arts = render(&default_selection());
    let (got, order, got_clusters) = parse_envoy(&arts.envoy);
    let (want, _, want_clusters) = parse_envoy(ENVOY_FIXTURE);

    // Same set of client prefixes fronted.
    let got_prefixes: BTreeSet<_> = got.keys().cloned().collect();
    let want_prefixes: BTreeSet<_> = want.keys().cloned().collect();
    assert_eq!(
        got_prefixes, want_prefixes,
        "rendered Envoy fronts a different set of prefixes than trestle"
    );

    // Each prefix routes to the same upstream service and applies the same rewrite
    // (matching by cluster's host:port, since the planner names clusters by service).
    for (prefix, (got_cluster, got_rewrite)) in &got {
        let (want_cluster, want_rewrite) = &want[prefix];
        assert_eq!(
            got_clusters.get(got_cluster),
            want_clusters.get(want_cluster),
            "prefix {prefix} routes to a different upstream than trestle"
        );
        assert_eq!(
            got_rewrite, want_rewrite,
            "prefix {prefix} has a different rewrite than trestle"
        );
    }

    // Behavioral improvement: routes are ordered most-specific (longest) first, so a
    // shorter prefix never shadows a longer one.
    let lens: Vec<usize> = order.iter().map(String::len).collect();
    let mut sorted = lens.clone();
    sorted.sort_by(|a, b| b.cmp(a));
    assert_eq!(
        lens, sorted,
        "rendered Envoy routes must be longest-prefix-first"
    );

    // The OTel route rewrites onto MLflow's OTLP path under its base path.
    assert_eq!(got["/api/2.0/otel"].1.as_deref(), Some("/mlflow\\1"));
    // The MLflow tracking API rewrites under the service base path.
    assert_eq!(
        got["/api/2.0/mlflow"].1.as_deref(),
        Some("/mlflow/api/2.0/mlflow\\1")
    );
}

#[test]
fn postgres_init_creates_the_same_databases() {
    use olai_stack_topology::ModuleId;

    // The Postgres init script is now a module-rendered config file: the postgres module
    // emits it as a `RenderFile` (alias `postgres_init`), templated from the databases the
    // planner hands the provider as `RenderCtx.objects`. Pull it from the render output.
    let p = baseline_catalog()
        .plan(
            &default_selection(),
            &PlanCtx {
                env_name: "lh-ref".into(),
                ..Default::default()
            },
        )
        .expect("plan should succeed");
    let (_, out) = olai_stack_topology::render_all(&p)
        .unwrap()
        .modules
        .into_iter()
        .find(|(id, _)| id == &ModuleId::from("postgres"))
        .expect("postgres is in the render set");
    let init = out
        .files
        .iter()
        .find(|f| f.alias.as_deref() == Some("postgres_init"))
        .expect("postgres declares a `postgres_init` config file");
    // It is co-located under the module's directory.
    assert_eq!(init.path, "modules/postgres/init-databases.sh");

    let dbs = |s: &str| -> BTreeSet<String> {
        s.lines()
            .filter_map(|l| l.trim().strip_prefix("CREATE DATABASE "))
            .map(|l| l.trim_end_matches(';').to_string())
            .collect()
    };
    assert_eq!(
        dbs(&init.contents),
        dbs(PG_FIXTURE),
        "rendered Postgres init creates a different set of databases than trestle"
    );
    // The script is a well-formed heredoc.
    assert!(init.contents.contains("<<-SQL"));
    assert!(init.contents.trim_end().ends_with("SQL"));
}

#[test]
fn env_file_emits_only_keys_referenced_as_compose_substitutions() {
    // The `.env` overlay is audited: it lists a key only when some rendered artifact (a module
    // fragment or a mounted config file) still references it as a `${KEY}` compose
    // substitution. Because the baseline modules render every coordinate *concrete* (the
    // fragments read `{{ db.url }}`, `{{ obj.credential.* }}` directly), nothing defers a value
    // to compose, so the audited `.env` for the default lakehouse is empty of keys.
    let arts = render(&default_selection());
    let kv = |s: &str| -> BTreeMap<String, String> {
        s.lines()
            .filter(|l| !l.trim_start().starts_with('#') && l.contains('='))
            .map(|l| {
                let (k, v) = l.split_once('=').unwrap();
                (k.to_string(), v.to_string())
            })
            .collect()
    };
    let got = kv(&arts.env);

    // Collect every `${KEY}` reference across the rendered corpus (fragments + mounted files +
    // the Envoy bootstrap). Every emitted key must appear here; nothing else may.
    let p = baseline_catalog()
        .plan(
            &default_selection(),
            &PlanCtx {
                env_name: "lh-ref".into(),
                ..Default::default()
            },
        )
        .expect("plan should succeed");
    let mut corpus = vec![arts.envoy.clone()];
    for (_, out) in &olai_stack_topology::render_all(&p).unwrap().modules {
        corpus.push(out.fragment.clone());
        corpus.extend(out.files.iter().map(|f| f.contents.clone()));
    }
    let referenced: BTreeSet<String> = corpus
        .iter()
        .flat_map(|t| {
            t.match_indices("${").filter_map(|(i, _)| {
                let rest = &t[i + 2..];
                let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))?;
                let name = &rest[..end];
                (!name.is_empty() && !name.as_bytes()[0].is_ascii_digit()).then(|| name.to_string())
            })
        })
        .collect();

    for k in got.keys() {
        assert!(
            referenced.contains(k),
            "`{k}` is emitted into .env but referenced by no rendered fragment/file"
        );
    }

    // Concretely-consumed coordinates are read straight from the resolved connection in the
    // fragments, so they are not emitted into `.env`.
    for k in [
        "MLFLOW_ARTIFACTS_DESTINATION",
        "MLFLOW_BACKEND_STORE_URI",
        "S3_ENDPOINT",
        "UC_DATABASE_URL",
        "AWS_ACCESS_KEY_ID",
    ] {
        assert!(
            !got.contains_key(k),
            "`{k}` should no longer be emitted into .env (consumed concretely at render time)"
        );
    }
}

#[test]
fn compose_includes_the_same_fragments() {
    let arts = render(&default_selection());
    // Valid YAML.
    let _: Value =
        serde_yaml::from_str(&arts.compose).expect("rendered compose must be valid YAML");
    // Compare the *set of modules* included, not raw paths: derive the module id from each
    // include path (`./modules/<id>/compose.yaml`) on both sides.
    let module_ids = |s: &str| -> BTreeSet<String> {
        s.lines()
            .filter_map(|l| l.trim().strip_prefix("- path: "))
            .filter_map(|p| {
                let p = p.trim_start_matches("./");
                if let Some(rest) = p.strip_prefix("modules/") {
                    rest.strip_suffix("/compose.yaml").map(str::to_string)
                } else if let Some(rest) = p.strip_prefix("docker/compose/") {
                    rest.strip_suffix(".yaml").map(str::to_string)
                } else {
                    None
                }
            })
            .collect()
    };
    // The fixture predates Unity Catalog's split by implementation: its `unity-catalog` is
    // the OSS server.
    let captured: BTreeSet<String> = module_ids(COMPOSE_FIXTURE)
        .into_iter()
        .map(|id| match id.as_str() {
            "unity-catalog" => "unity-catalog-oss".to_string(),
            _ => id,
        })
        .collect();
    assert_eq!(
        module_ids(&arts.compose),
        captured,
        "rendered compose includes a different set of modules than trestle"
    );
    // Unlike the captured fixture (generated without a name), the planner always
    // names the project.
    assert!(arts.compose.contains("name: lh-ref"));
}

#[test]
fn compose_declares_config_aliases_for_mounted_files() {
    let arts = render(&default_selection());
    let doc: Value =
        serde_yaml::from_str(&arts.compose).expect("rendered compose must be valid YAML");

    // The gateway's Envoy bootstrap and the postgres init script are both declared as
    // top-level `configs:` entries, each pointing at its per-module file.
    let configs = &doc["configs"];
    assert_eq!(
        configs["envoy_config"]["file"].as_str(),
        Some("./modules/envoy/envoy.yaml"),
        "envoy_config must map to the gateway module's bootstrap: {}",
        arts.compose
    );
    assert_eq!(
        configs["postgres_init"]["file"].as_str(),
        Some("./modules/postgres/init-databases.sh"),
        "postgres_init must map to the postgres module's init script: {}",
        arts.compose
    );

    // And the fragments mount them by alias rather than by a bind-mount path.
    let p = baseline_catalog()
        .plan(
            &default_selection(),
            &PlanCtx {
                env_name: "lh-ref".into(),
                ..Default::default()
            },
        )
        .expect("plan should succeed");
    let fragment = |id: &str| -> String {
        use olai_stack_topology::ModuleId;
        olai_stack_topology::render_all(&p)
            .unwrap()
            .modules
            .into_iter()
            .find(|(m, _)| m == &ModuleId::from(id))
            .map(|(_, out)| out.fragment.clone())
            .unwrap_or_default()
    };
    let envoy = fragment("envoy");
    assert!(
        envoy.contains("source: envoy_config"),
        "envoy fragment mounts the config by alias: {envoy}"
    );
    let pg = fragment("postgres");
    assert!(
        pg.contains("source: postgres_init"),
        "postgres fragment mounts the init script by alias: {pg}"
    );
    // No `docker/` bind-mount paths.
    assert!(
        !envoy.contains("docker/envoy") && !pg.contains("docker/postgres"),
        "fragments should no longer reference the old docker/ layout"
    );
}

#[test]
fn unity_catalog_keeps_its_metadata_in_the_relational_db_provider() {
    use olai_stack_topology::ModuleId;

    // Without a `hibernate.properties`, UC silently runs on its embedded H2 file and the
    // provisioned database goes unused. The rendered file points Hibernate at the provider,
    // and the fragment mounts it (as a secret) over the image's own.
    let p = baseline_catalog()
        .plan(
            &Selection::modules(["unity-catalog-oss"]),
            &PlanCtx::default(),
        )
        .expect("plan succeeds");
    let (_, out) = olai_stack_topology::render_all(&p)
        .unwrap()
        .modules
        .into_iter()
        .find(|(id, _)| id == &ModuleId::from("unity-catalog-oss"))
        .expect("UC is in the render set");
    let hibernate = out
        .files
        .iter()
        .find(|file| file.path.ends_with("/secrets/hibernate.properties"))
        .expect("UC hibernate.properties");
    assert!(hibernate.sensitive, "it holds the database password");
    for line in [
        "hibernate.connection.driver_class=org.postgresql.Driver",
        "hibernate.connection.url=jdbc:postgresql://db:5432/unitycatalog",
        "hibernate.connection.username=postgres",
        "hibernate.connection.password=postgres",
    ] {
        assert!(
            hibernate.contents.lines().any(|l| l == line),
            "missing `{line}`:\n{}",
            hibernate.contents
        );
    }
    // UC 0.8 refuses any `hbm2ddl.auto` but `none`: the schema step owns the schema.
    assert!(
        !hibernate
            .contents
            .lines()
            .any(|l| l.starts_with("hibernate.hbm2ddl")),
        "{}",
        hibernate.contents
    );
    let yaml: Value = serde_yaml::from_str(&out.fragment).expect("valid YAML");
    let secret_targets = |service: &str| -> Vec<String> {
        yaml["services"][service]["secrets"]
            .as_sequence()
            .unwrap_or_else(|| panic!("{service} mounts secrets"))
            .iter()
            .filter_map(|s| s["target"].as_str().map(String::from))
            .collect()
    };
    let conf = [
        "/home/unitycatalog/etc/conf/server.properties",
        "/home/unitycatalog/etc/conf/hibernate.properties",
    ];
    for service in ["unitycatalog", "unitycatalog-schema"] {
        let targets = secret_targets(service);
        for target in conf {
            assert!(
                targets.iter().any(|t| t == target),
                "{service}: {targets:?}"
            );
        }
    }
    // The schema step upgrades the database with the server's own image and config, once the
    // database is healthy, and the server starts only after it exits 0.
    let schema = &yaml["services"]["unitycatalog-schema"];
    assert_eq!(schema["image"], yaml["services"]["unitycatalog"]["image"]);
    assert_eq!(
        schema["command"],
        serde_yaml::from_str::<Value>(r#"["./bin/start-uc-server", "--upgrade-schema"]"#).unwrap()
    );
    assert_eq!(schema["restart"].as_str(), Some("no"));
    assert_eq!(
        schema["depends_on"]["db"]["condition"].as_str(),
        Some("service_healthy"),
        "{}",
        out.fragment
    );
    assert_eq!(
        yaml["services"]["unitycatalog"]["depends_on"]["unitycatalog-schema"]["condition"].as_str(),
        Some("service_completed_successfully"),
        "{}",
        out.fragment
    );
    // The database UC points at is the one the provider creates on first boot.
    assert!(
        p.provisioned_by(&"postgres".into())
            .iter()
            .any(|d| d == "unitycatalog")
    );
}

#[test]
fn unity_catalog_template_branches_on_the_object_store_credential() {
    use olai_stack_topology::ModuleId;

    // UC's storage config is a rendered `server.properties` (mounted as a secret), branching
    // on the chosen object-store credential flavour. Select UC + its hard `requires` only,
    // letting the object_store demand resolve via the catalog default / `ctx` preference (so
    // the chosen provider is unambiguous).
    let file_of = |out: &olai_stack_topology::RenderOutput, suffix: &str| -> Option<String> {
        out.files
            .iter()
            .find(|file| file.path.ends_with(suffix))
            .map(|file| file.contents.clone())
    };
    let uc_render = |ctx: PlanCtx, emulate_aws: bool| -> (String, String, Option<String>) {
        let mut sel = Selection::modules(["unity-catalog-oss"]);
        if emulate_aws {
            sel.knob_overrides.insert(
                "rustfs".into(),
                [("emulate_aws".to_string(), "true".to_string())].into(),
            );
        }
        let p = baseline_catalog().plan(&sel, &ctx).expect("plan succeeds");
        let (_, out) = olai_stack_topology::render_all(&p)
            .unwrap()
            .modules
            .into_iter()
            .find(|(id, _)| id == &ModuleId::from("unity-catalog-oss"))
            .expect("UC is in the render set");
        // Valid YAML in either branch.
        let _: Value =
            serde_yaml::from_str(&out.fragment).expect("rendered UC fragment must be valid YAML");
        let props = file_of(&out, "/secrets/server.properties").expect("UC server.properties");
        let storage = file_of(&out, "/storage.txt");
        (out.fragment.clone(), props, storage)
    };

    // RustFS emulating AWS (S3): the master identity with the store's role (no endpoint override,
    // which UC lacks), the bucket registered through the API, a `rustfs-init` dependency, and
    // the gateway's CA trusted.
    let (s3, s3_props, s3_storage) = uc_render(PlanCtx::default(), true);
    let s3_yaml: Value = serde_yaml::from_str(&s3).expect("valid YAML");
    let uc = &s3_yaml["services"]["unitycatalog"];
    assert!(
        !uc["depends_on"]["rustfs-init"].is_null(),
        "S3 init dependency: {s3}"
    );
    assert_eq!(
        uc["depends_on"]["gateway-certs"]["condition"].as_str(),
        Some("service_completed_successfully"),
        "UC waits for the CA it trusts: {s3}"
    );
    assert!(
        uc["environment"]["JAVA_TOOL_OPTIONS"]
            .as_str()
            .is_some_and(|o| o.contains("-Djavax.net.ssl.trustStore=/certs/truststore.p12")),
        "JVM trusts the gateway CA: {s3}"
    );
    assert_eq!(
        uc["volumes"][0].as_str(),
        Some("gateway-certs:/certs:ro"),
        "CA volume mounted read-only: {s3}"
    );
    assert_eq!(
        uc["secrets"][0]["target"].as_str(),
        Some("/home/unitycatalog/etc/conf/server.properties")
    );
    assert!(
        s3.contains("image: unitycatalog/unitycatalog:v0.8.0"),
        "official image pinned inline, not via ${{UC_IMAGE}}: {s3}"
    );
    assert!(
        !s3.contains("rustfs-root"),
        "keys stay out of the fragment: {s3}"
    );
    for line in [
        "aws.accessKey=rustfs-root",
        "aws.secretKey=rustfs-root-secret",
        "aws.region=us-east-1",
        "aws.masterRoleArn=arn:aws:iam::000000000000:role/local-storage",
    ] {
        assert!(
            s3_props.lines().any(|l| l == line),
            "missing `{line}`: {s3_props}"
        );
    }
    assert!(!s3_props.contains("s3."), "no per-bucket keys: {s3_props}");
    let s3_storage = s3_storage.expect("storage.txt under S3");
    assert!(
        s3_storage.lines().any(|l| l
            == "location unity s3://unity unity_storage aws_iam_role arn:aws:iam::000000000000:role/local-storage"),
        "the bucket is registered: {s3_storage}"
    );
    assert_eq!(
        s3_yaml["services"]["unitycatalog-storage"]["depends_on"]["unitycatalog"]["condition"]
            .as_str(),
        Some("service_healthy"),
        "registration waits for the server: {s3}"
    );
    assert!(
        !s3_props
            .lines()
            .any(|l| !l.starts_with('#') && l.to_lowercase().contains("endpoint")),
        "no endpoint override: {s3_props}"
    );

    // Default → RustFS as itself: its keys and role, at its one endpoint, and no CA to trust.
    let (compatible, compatible_props, compatible_storage) = uc_render(PlanCtx::default(), false);
    let compatible_yaml: Value = serde_yaml::from_str(&compatible).expect("valid YAML");
    let uc = &compatible_yaml["services"]["unitycatalog"];
    assert!(!uc["depends_on"]["rustfs-init"].is_null(), "{compatible}");
    assert!(uc["depends_on"]["gateway-certs"].is_null(), "{compatible}");
    assert!(
        uc["environment"]["JAVA_TOOL_OPTIONS"].is_null(),
        "{compatible}"
    );
    assert!(uc["volumes"].is_null(), "{compatible}");
    assert!(
        !compatible.contains("rustfs-root"),
        "keys stay out of the fragment: {compatible}"
    );
    assert!(!compatible_props.contains("aws."), "{compatible_props}");
    let compatible_storage = compatible_storage.expect("storage.txt for RustFS");
    assert!(
        compatible_storage.lines().any(|l| l
            == "location unity s3://unity unity_storage s3_compatible \
                http://s3.lakehouse.localhost:9100 arn:aws:iam::000000000000:role/local-storage \
                rustfs-root rustfs-root-secret"),
        "the bucket is registered at its endpoint: {compatible_storage}"
    );

    // Azurite-preferred → no S3 entries (UC's adls.* config needs a service principal), an
    // `azurite-init` dependency, and no CA trust (nothing is emulated over TLS).
    let mut preference = BTreeMap::new();
    preference.insert(
        "object_store".to_string(),
        vec![ModuleId::from("azurite"), ModuleId::from("rustfs")],
    );
    let (azure, azure_props, azure_storage) = uc_render(
        PlanCtx {
            provider_preference: preference,
            ..Default::default()
        },
        false,
    );
    let azure_yaml: Value = serde_yaml::from_str(&azure).expect("valid YAML");
    let uc = &azure_yaml["services"]["unitycatalog"];
    assert!(
        !uc["depends_on"]["azurite-init"].is_null(),
        "Azure init dependency: {azure}"
    );
    assert!(
        uc["depends_on"]["rustfs-init"].is_null() && uc["depends_on"]["gateway-certs"].is_null(),
        "no S3 init or CA under Azure: {azure}"
    );
    assert!(
        uc["environment"]["JAVA_TOOL_OPTIONS"].is_null(),
        "no JVM truststore under Azure: {azure}"
    );
    assert!(azure_props.contains("server.authorization=disable"));
    assert!(
        !azure_props.contains("aws.") && !azure_props.contains("AccountKey"),
        "no AWS identity or Azure keys: {azure_props}"
    );
    let azure_storage = azure_storage.expect("storage.txt under Azure");
    assert!(
        !azure_storage.lines().any(|l| l.starts_with("location")),
        "nothing to register without an IAM role: {azure_storage}"
    );
}

#[test]
fn mlflow_template_uses_base_path_and_planner_driven_depends_on() {
    use olai_stack_topology::ModuleId;

    // MLflow's fragment is a `RenderSpec`: `--static-prefix` and the healthcheck
    // path come from the planner's chosen `BASE_PATH`, the artifact-store env branches on the
    // object-store credential flavour, and `depends_on` is driven by the chosen providers'
    // gates (db healthy + the object-store init completed) rather than hard-coded.
    let mlflow_render = |ctx: PlanCtx| -> (String, String) {
        let sel = Selection::modules(["mlflow"]);
        let p = baseline_catalog().plan(&sel, &ctx).expect("plan succeeds");
        let (_, out) = olai_stack_topology::render_all(&p)
            .unwrap()
            .modules
            .into_iter()
            .find(|(id, _)| id == &ModuleId::from("mlflow"))
            .expect("MLflow is in the render set");
        let _: Value = serde_yaml::from_str(&out.fragment)
            .expect("rendered MLflow fragment must be valid YAML");
        let env = out
            .files
            .iter()
            .find(|file| file.path.ends_with("/.env/mlflow.env"))
            .expect("MLflow env file")
            .contents
            .clone();
        (out.fragment.clone(), env)
    };

    // Default → RustFS (S3).
    let (s3, s3_env) = mlflow_render(PlanCtx::default());
    let s3_yaml: Value = serde_yaml::from_str(&s3).unwrap();
    let svc = &s3_yaml["services"]["mlflow"];

    // The base path drives both `--static-prefix` and the healthcheck URL — not a literal.
    let command: Vec<String> = svc["command"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let prefix_idx = command.iter().position(|a| a == "--static-prefix").unwrap();
    assert_eq!(
        command[prefix_idx + 1],
        "/mlflow",
        "static-prefix is BASE_PATH"
    );
    let health = svc["healthcheck"]["test"][1].as_str().unwrap();
    assert!(
        health.contains("/mlflow/health"),
        "healthcheck path: {health}"
    );

    // S3 branch: static AWS keys from the typed credential (no `:-` fallback), no Azure leak.
    assert!(s3_env.contains("AWS_ACCESS_KEY_ID=rustfs"));
    assert!(
        !s3.contains("${AWS_ACCESS_KEY_ID:-"),
        "no fallback hack: {s3}"
    );
    assert!(!s3_env.contains("AZURE_STORAGE_CONNECTION_STRING"));
    // The database password reaches libpq on its own line, never inside the URI.
    assert!(
        s3_env.contains("MLFLOW_BACKEND_STORE_URI=postgresql://postgres@db:5432/mlflow\n"),
        "{s3_env}"
    );
    assert!(s3_env.contains("\nPGPASSWORD="), "{s3_env}");

    // depends_on follows the chosen providers: db healthy + rustfs-init completed.
    let dep = &svc["depends_on"];
    assert_eq!(dep["db"]["condition"].as_str(), Some("service_healthy"));
    assert_eq!(
        dep["rustfs-init"]["condition"].as_str(),
        Some("service_completed_successfully")
    );
    assert!(dep["azurite-init"].is_null(), "no Azure init under S3");

    // Azurite-preferred → the object-store gate and env switch to the Azure backend.
    let mut preference = BTreeMap::new();
    preference.insert(
        "object_store".to_string(),
        vec![ModuleId::from("azurite"), ModuleId::from("rustfs")],
    );
    let (azure, azure_env) = mlflow_render(PlanCtx {
        provider_preference: preference,
        ..Default::default()
    });
    let azure_yaml: Value = serde_yaml::from_str(&azure).unwrap();
    let svc = &azure_yaml["services"]["mlflow"];
    assert!(
        azure_env.contains("AZURE_STORAGE_CONNECTION_STRING=DefaultEndpointsProtocol="),
        "Azure connection string present: {azure_env}"
    );
    assert!(
        !azure_env.contains("AWS_ACCESS_KEY_ID"),
        "no AWS keys under Azure"
    );
    assert!(
        !svc["depends_on"]["azurite-init"].is_null(),
        "Azure init dependency: {azure}"
    );
    assert!(
        svc["depends_on"]["rustfs-init"].is_null(),
        "no S3 init under Azure"
    );
}

#[test]
fn azurite_fragment_is_rendered_whole_from_typed_context() {
    use olai_stack_topology::ModuleId;

    // Azurite is a `RenderSpec` rendered entirely from the typed `RenderCtx` — its
    // own connection (the connection string) and the provisioned container names (`objects`)
    // — with no compose `${VAR}` substitution. Prefer Azurite so it is the chosen object_store
    // and its init provisions the demanded containers.
    let mut preference = BTreeMap::new();
    preference.insert(
        "object_store".to_string(),
        vec![ModuleId::from("azurite"), ModuleId::from("rustfs")],
    );
    let sel = Selection::modules(["mlflow"]);
    let p = baseline_catalog()
        .plan(
            &sel,
            &PlanCtx {
                provider_preference: preference,
                ..Default::default()
            },
        )
        .expect("plan succeeds");
    let (_, out) = olai_stack_topology::render_all(&p)
        .unwrap()
        .modules
        .into_iter()
        .find(|(id, _)| id == &ModuleId::from("azurite"))
        .expect("azurite is the chosen object_store provider");
    let frag = &out.fragment;

    // Valid YAML, and the init service exists.
    let doc: Value = serde_yaml::from_str(frag).expect("azurite fragment must be valid YAML");
    let init = &doc["services"]["azurite-init"];

    // The connection string came from the typed credential and is written to the ignored
    // service env file, not the committed fragment.
    let env = out
        .files
        .iter()
        .find(|file| file.path.ends_with("/.env/azurite-init.env"))
        .expect("Azurite init env file");
    assert!(
        env.contents
            .starts_with("AZURE_STORAGE_CONNECTION_STRING=DefaultEndpointsProtocol="),
        "connection string rendered from typed credential: {}",
        env.contents
    );
    // The container-init iterates the provisioned `objects` (MLflow demands one).
    assert!(
        init["entrypoint"][2]
            .as_str()
            .unwrap()
            .contains("az storage container create --name mlflow"),
        "init iterates provisioned container names: {frag}"
    );
    // Durable blob state lives under the stack's data root, baked in at plan time from
    // `{{ env.DATA_ROOT }}` (default ./.data) — not a hard-coded `./.data/azurite`.
    assert!(
        frag.contains("./.data/azurite:/data"),
        "blob state persisted under the stack data root: {frag}"
    );
    // No compose substitution remains anywhere in the rendered fragment body — every value,
    // including the data root, is resolved from the typed/render context at plan time.
    let body: String = frag
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect();
    assert!(
        !body.contains("${"),
        "no leftover ${{VAR}} substitution: {frag}"
    );
}

#[test]
fn object_store_gets_a_dedicated_envoy_listener_fronted_at_root() {
    // An object store is `Gatewayed`: the planner gives it its own Envoy listener serving `/`
    // (not a shared-listener path prefix, which would break S3/Blob URL construction), the
    // gateway publishes that port, and the consumer endpoint points through it.
    let arts = render(&default_selection());
    let doc: Value = serde_yaml::from_str(&arts.envoy).expect("valid Envoy YAML");
    let listeners = doc["static_resources"]["listeners"].as_sequence().unwrap();

    // Two listeners: the shared gateway (port 10000) and the object store's dedicated one.
    let ports: BTreeSet<u64> = listeners
        .iter()
        .map(|l| {
            l["address"]["socket_address"]["port_value"]
                .as_u64()
                .unwrap()
        })
        .collect();
    assert!(ports.contains(&10000), "shared listener present: {ports:?}");
    assert!(
        ports.contains(&9100),
        "dedicated object-store listener present: {ports:?}"
    );

    // The dedicated listener fronts the rustfs cluster at `/` (origin, no prefix/rewrite).
    let dedicated = listeners
        .iter()
        .find(|l| l["address"]["socket_address"]["port_value"].as_u64() == Some(9100))
        .unwrap();
    let route = &dedicated["filter_chains"][0]["filters"][0]["typed_config"]["route_config"]["virtual_hosts"]
        [0]["routes"][0];
    assert_eq!(route["match"]["prefix"].as_str(), Some("/"));
    assert_eq!(route["route"]["cluster"].as_str(), Some("rustfs"));
    assert!(
        route["route"]["regex_rewrite"].is_null(),
        "no rewrite — the store is served at its origin"
    );

    // The rustfs cluster still targets the upstream's real port (9000), not the listener.
    let clusters = doc["static_resources"]["clusters"].as_sequence().unwrap();
    let sw = clusters
        .iter()
        .find(|c| c["name"].as_str() == Some("rustfs"))
        .unwrap();
    let sock = &sw["load_assignment"]["endpoints"][0]["lb_endpoints"][0]["endpoint"]["address"]["socket_address"];
    assert_eq!(sock["address"].as_str(), Some("rustfs"));
    assert_eq!(sock["port_value"].as_u64(), Some(9000));

    // The gateway compose fragment publishes the dedicated port on the host.
    let p = baseline_catalog()
        .plan(
            &default_selection(),
            &PlanCtx {
                env_name: "lh-ref".into(),
                ..Default::default()
            },
        )
        .expect("plan succeeds");
    let (_, envoy_frag) = olai_stack_topology::render_all(&p)
        .unwrap()
        .modules
        .into_iter()
        .find(|(id, _)| id == &olai_stack_topology::ModuleId::from("envoy"))
        .unwrap();
    let envoy_doc: Value = serde_yaml::from_str(&envoy_frag.fragment).unwrap();
    let published: BTreeSet<String> = envoy_doc["services"]["envoy"]["ports"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap().to_string())
        .collect();
    assert!(
        published.contains("9100:9100"),
        "envoy publishes the dedicated port: {published:?}"
    );
}

#[test]
fn adding_jaeger_aggregates_its_routes() {
    // A variant selection exercises route/cluster aggregation beyond the default set.
    let sel = Selection::modules(["envoy", "rustfs", "postgres", "mlflow", "jaeger"]);
    let arts = render(&sel);
    let (routes, order, clusters) = parse_envoy(&arts.envoy);

    // The Jaeger UI is fronted at its base path, with a derived cluster.
    assert!(routes.contains_key("/jaeger"), "missing /jaeger route");
    assert_eq!(
        clusters.get("jaeger").map(String::as_str),
        Some("jaeger:16686")
    );

    // Still longest-first overall.
    let lens: Vec<usize> = order.iter().map(String::len).collect();
    let mut sorted = lens.clone();
    sorted.sort_by(|a, b| b.cmp(a));
    assert_eq!(lens, sorted);
}

#[test]
fn adding_headwaters_fronts_its_whole_surface_under_one_prefix() {
    use olai_stack_topology::ModuleId;

    // With the UI on (the default), Headwaters relocates its whole surface under `/lineage`:
    // the UI is fronted there (prefixable, forwarded unchanged), and its static Databricks-style
    // API path `/api/v1/lineage` is rewritten to carry the base path
    // (`/lineage/api/v1/lineage`), since that is where the relocated server serves it. Both
    // routes target the one headwaters cluster. It demands only a relational_db (named
    // `lineage`); selecting it must auto-provision Postgres and the `lineage` database.
    let sel = Selection::modules(["envoy", "postgres", "headwaters"]);
    let arts = render(&sel);
    let (routes, _, clusters) = parse_envoy(&arts.envoy);

    // The UI route at /lineage, forwarded unchanged, to the headwaters cluster.
    let (ui_cluster, ui_rewrite) = routes
        .get("/lineage")
        .expect("missing /lineage UI route in the rendered Envoy config");
    assert_eq!(ui_cluster, "headwaters");
    assert_eq!(*ui_rewrite, None, "the UI prefix is forwarded unchanged");
    // The API route at the static path, rewritten to carry the base path.
    let (api_cluster, api_rewrite) = routes
        .get("/api/v1/lineage")
        .expect("missing /api/v1/lineage API route in the rendered Envoy config");
    assert_eq!(api_cluster, "headwaters");
    // The rendered Envoy substitution carries the `\1` capture suffix (the matched remainder
    // of the path), so the base-path-prefixed upstream is `/lineage/api/v1/lineage\1`.
    assert_eq!(
        api_rewrite.as_deref(),
        Some(r"/lineage/api/v1/lineage\1"),
        "the API path carries the base path when the UI is on"
    );
    assert_eq!(
        clusters.get("headwaters").map(String::as_str),
        Some("headwaters:8091")
    );

    // The planner provisioned the demanded `lineage` database on Postgres.
    let p = baseline_catalog().plan(&sel, &PlanCtx::default()).unwrap();
    assert!(p.graph.module(&ModuleId::from("postgres")).is_some());
    assert!(
        p.provisioned_by(&"postgres".into())
            .contains(&"lineage".to_string())
    );

    // The chosen base path is injected back for the module's render.
    assert_eq!(
        p.injected
            .get(&ModuleId::from("headwaters"))
            .and_then(|e| e.get("BASE_PATH")),
        Some("/lineage")
    );

    // The rendered fragment keeps the DSN as an env (the secret stays out of the config
    // file), points the container at the mounted `config.toml`, gates on the Postgres
    // healthcheck, and declares its own distroless self-healthcheck — with no leftover ${VAR}.
    let (_, out) = olai_stack_topology::render_all(&p)
        .unwrap()
        .modules
        .into_iter()
        .find(|(id, _)| id == &ModuleId::from("headwaters"))
        .expect("headwaters is in the render set");
    let doc: Value =
        serde_yaml::from_str(&out.fragment).expect("headwaters fragment must be valid YAML");
    let svc = &doc["services"]["headwaters"];
    let env = out
        .files
        .iter()
        .find(|file| file.path.ends_with("/.env/headwaters.env"))
        .expect("Headwaters env file");
    assert!(
        env.contents.lines().any(|line| {
            line.starts_with("DATABASE_URL=postgresql://") && line.ends_with("@db:5432/lineage")
        }),
        "DATABASE_URL comes from the resolved relational_db url: {}",
        env.contents
    );
    // The container invokes the headwaters CLI directly, pointing it at the mounted config.
    let command: Vec<&str> = svc["command"]
        .as_sequence()
        .expect("command is a sequence")
        .iter()
        .map(|v| v.as_str().expect("command entries are strings"))
        .collect();
    assert_eq!(
        command,
        ["serve", "--config", "/etc/headwaters/config.toml"]
    );
    // The config file is mounted via the `headwaters_config` alias at the expected target.
    assert_eq!(
        svc["configs"][0]["source"].as_str(),
        Some("headwaters_config")
    );
    assert_eq!(
        svc["configs"][0]["target"].as_str(),
        Some("/etc/headwaters/config.toml")
    );
    assert_eq!(
        svc["depends_on"]["db"]["condition"].as_str(),
        Some("service_healthy")
    );
    // The distroless self-healthcheck: the binary's own `healthcheck` subcommand.
    let healthcheck_test: Vec<&str> = svc["healthcheck"]["test"]
        .as_sequence()
        .expect("healthcheck.test is a sequence")
        .iter()
        .map(|v| v.as_str().expect("healthcheck.test entries are strings"))
        .collect();
    assert_eq!(
        healthcheck_test,
        [
            "CMD",
            "/usr/local/bin/app",
            "healthcheck",
            "--config",
            "/etc/headwaters/config.toml"
        ]
    );

    // The generated `config.toml` carries the effective config: the UI knob defaults to
    // `true`, and the planner-assigned base path is threaded through.
    let config = out
        .files
        .iter()
        .find(|f| f.alias.as_deref() == Some("headwaters_config"))
        .expect("headwaters renders a config.toml");
    // It is co-located under the module's directory.
    assert_eq!(config.path, "modules/headwaters/config.toml");
    assert!(
        config.contents.contains("serve = true"),
        "UI serve defaults to true: {}",
        config.contents
    );
    assert!(
        config.contents.contains(r#"base_path = "/lineage""#),
        "base_path is the planner-assigned prefix: {}",
        config.contents
    );

    // Network-only backend (no host ports) and no leftover compose substitutions.
    assert!(!out.fragment.contains("ports:"), "{}", out.fragment);
    let body: String = out
        .fragment
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect();
    assert!(
        !body.contains("${"),
        "no leftover ${{VAR}}: {}",
        out.fragment
    );
}

#[test]
fn headwaters_ui_knob_override_turns_off_the_ui() {
    use std::collections::BTreeMap;

    use olai_stack_topology::ModuleId;

    // The `serve_ui` knob is overridable through the selection: a config UI
    // (hydrofoil / Transler) surfaces it, and the chosen value is fed back here and lands
    // in the generated `config.toml` as `ui.serve`.
    let mut knob_overrides = BTreeMap::new();
    knob_overrides.insert(
        ModuleId::from("headwaters"),
        BTreeMap::from([("serve_ui".to_string(), "false".to_string())]),
    );
    let sel = Selection {
        modules: vec!["envoy".into(), "postgres".into(), "headwaters".into()],
        knob_overrides,
        ..Default::default()
    };

    let p = baseline_catalog().plan(&sel, &PlanCtx::default()).unwrap();
    let (_, out) = olai_stack_topology::render_all(&p)
        .unwrap()
        .modules
        .into_iter()
        .find(|(id, _)| id == &ModuleId::from("headwaters"))
        .expect("headwaters is in the render set");
    let config = out
        .files
        .iter()
        .find(|f| f.alias.as_deref() == Some("headwaters_config"))
        .expect("headwaters renders a config.toml");
    assert!(
        config.contents.contains("serve = false"),
        "the override turns the UI off: {}",
        config.contents
    );
    assert!(
        config.contents.contains("base_path = \"/lineage\""),
        "the surface stays under its base path with the UI off: {}",
        config.contents
    );

    // With the UI off, the whole surface is still served under `/lineage` — fronted as an API
    // passthrough, so a custom UI reaches the read API and ConnectRPC service — and ingest is
    // still matched at its static path and rewritten under the base path.
    let surface = p
        .routes
        .get("headwaters", "surface")
        .expect("the headwaters surface is routed with the UI off");
    assert_eq!(surface.prefix, "/lineage");
    assert_eq!(surface.rewrite, None, "the prefix is forwarded unchanged");
    let route = p
        .routes
        .get("headwaters", "api")
        .expect("headwaters api endpoint is routed");
    assert_eq!(route.prefix, "/api/v1/lineage");
    assert_eq!(route.rewrite.as_deref(), Some("/lineage/api/v1/lineage"));
    assert!(
        matches!(route.listener, olai_stack_topology::Listener::Shared),
        "the API stays on the shared listener"
    );
    assert!(
        p.routes.get("headwaters", "ui").is_none(),
        "no UI endpoint is emitted when the UI is off"
    );
    assert_eq!(
        p.injected
            .get(&ModuleId::from("headwaters"))
            .and_then(|e| e.get("BASE_PATH")),
        Some("/lineage"),
        "the base path reaches the render with the UI off too"
    );

    let arts = render_all(&p).unwrap();
    let (routes, _, _) = parse_envoy(&arts.envoy);
    let (cluster, rewrite) = routes
        .get("/api/v1/lineage")
        .expect("the ingest path is fronted with the UI off");
    assert_eq!(cluster, "headwaters");
    assert_eq!(rewrite.as_deref(), Some("/lineage/api/v1/lineage\\1"));
    assert!(
        routes.contains_key("/lineage"),
        "the surface prefix is fronted with the UI off"
    );
}

#[test]
fn headwaters_runs_migrations_in_an_storage_helper_before_serve() {
    use olai_stack_topology::ModuleId;

    // Headwaters' `serve` refuses to start against a schema that is behind, so the fragment
    // emits a one-shot `headwaters-migrate` service (runs `migrate`, then exits) and gates the
    // long-running `headwaters` service on it completing successfully.
    let sel = Selection::modules(["envoy", "postgres", "headwaters"]);
    let p = baseline_catalog().plan(&sel, &PlanCtx::default()).unwrap();
    let (_, out) = olai_stack_topology::render_all(&p)
        .unwrap()
        .modules
        .into_iter()
        .find(|(id, _)| id == &ModuleId::from("headwaters"))
        .expect("headwaters is in the render set");

    let frag: Value =
        serde_yaml::from_str(&out.fragment).expect("the headwaters fragment is valid YAML");
    let services = &frag["services"];

    // The one-shot migrate job: runs `migrate`, does not restart, waits for the DB to be
    // healthy (the planner-injected gate).
    let migrate = &services["headwaters-migrate"];
    assert_eq!(
        migrate["command"],
        serde_yaml::from_str::<Value>(r#"["migrate", "--config", "/etc/headwaters/config.toml"]"#)
            .unwrap(),
        "the init job runs the migrate subcommand"
    );
    assert_eq!(migrate["restart"], Value::from("no"));
    assert_eq!(
        migrate["depends_on"]["db"]["condition"],
        Value::from("service_healthy"),
        "migrations wait for the database to be healthy"
    );

    // The serve service gates on the migrate job completing successfully.
    let serve = &services["headwaters"];
    assert_eq!(
        serve["depends_on"]["headwaters-migrate"]["condition"],
        Value::from("service_completed_successfully"),
        "serve only starts once migrations have applied"
    );
    assert_eq!(
        serve["command"],
        serde_yaml::from_str::<Value>(r#"["serve", "--config", "/etc/headwaters/config.toml"]"#)
            .unwrap(),
    );
}

#[test]
fn extra_resources_are_created_by_the_provider_storage_helpers() {
    use olai_stack_topology::{ExtraResource, ModuleId};

    // An operator declares an extra database and an extra bucket no module consumes — for a
    // host process to query (the bucket through the gateway, the DB directly). They land on the
    // existing providers' init jobs and surface in the plan's resource lists.
    let mut sel = default_selection();
    sel.extra_resources = vec![
        ExtraResource {
            resource: "relational_db".into(),
            name: "analytics".into(),
            provider: None,
        },
        ExtraResource {
            resource: "object_store".into(),
            name: "exports".into(),
            provider: None,
        },
    ];

    let p = baseline_catalog()
        .plan(&sel, &PlanCtx::default())
        .expect("plan should succeed");

    // The extra names join the provider-provisioned sets the plan exposes.
    assert!(
        p.provisioned_by(&"postgres".into())
            .contains(&"analytics".to_string()),
        "extra database is provisioned on postgres: {:?}",
        p.provisioned_by(&"postgres".into())
    );
    assert!(
        p.provisioned_by(&"rustfs".into())
            .contains(&"exports".to_string()),
        "extra bucket is provisioned on rustfs: {:?}",
        p.provisioned_by(&"rustfs".into())
    );

    // ...and reach each provider's existing init job (which iterates `RenderCtx.objects`).
    let arts = olai_stack_topology::render_all(&p).unwrap();
    let render_of = |id: &str| -> &str {
        arts.modules
            .iter()
            .find(|(m, _)| m == &ModuleId::from(id))
            .map(|(_, out)| {
                // Postgres init lives in a mounted file; rustfs init is in the fragment.
                out.files
                    .iter()
                    .find(|f| f.alias.as_deref() == Some("postgres_init"))
                    .map(|f| f.contents.as_str())
                    .unwrap_or(out.fragment.as_str())
            })
            .expect("provider is in the render set")
    };
    assert!(
        render_of("postgres").contains("analytics"),
        "the extra database is created in the postgres init script"
    );
    assert!(
        render_of("rustfs").contains("exports"),
        "the extra bucket is created in the rustfs init job"
    );
}

#[test]
fn empty_catalog_renders_a_valid_empty_envoy() {
    // No modules → a valid, route-less Envoy config (no panic, parses cleanly).
    let p = Catalog::new()
        .plan(&Selection::default(), &PlanCtx::default())
        .unwrap();
    let arts = render_all(&p).unwrap();
    let (routes, _, clusters) = parse_envoy(&arts.envoy);
    assert!(routes.is_empty());
    assert!(clusters.is_empty());

    // A gateway-less plan must not materialize an orphan `modules/envoy/envoy.yaml` — nothing
    // mounts it (no `envoy_config` config is declared without a gateway).
    let materialized = p.materialize().unwrap();
    assert!(
        !materialized
            .files
            .iter()
            .any(|f| f.path == "modules/envoy/envoy.yaml"),
        "gateway-less plan should not write an unreferenced envoy bootstrap"
    );
}

#[test]
fn materialize_flattens_the_full_layout() {
    // `materialize()` is pure and encodes the on-disk layout once: the top-level files, the
    // Envoy bootstrap, and every module's fragment + config files.
    let p = baseline_catalog()
        .plan(&default_selection(), &PlanCtx::default())
        .expect("plan should succeed");
    let out = p.materialize().unwrap();
    let paths: BTreeSet<&str> = out.files.iter().map(|f| f.path.as_str()).collect();

    // The stack-level files and the Envoy bootstrap are always present.
    for expected in ["compose.yaml", ".env", "modules/envoy/envoy.yaml"] {
        assert!(paths.contains(expected), "missing {expected}");
    }
    // Each module's fragment is rooted under its own directory.
    assert!(paths.contains("modules/postgres/compose.yaml"));
    assert!(paths.contains("modules/mlflow/compose.yaml"));
    // A module config file (the Postgres init script) is carried with its module-rooted path.
    assert!(paths.contains("modules/postgres/init-databases.sh"));

    // The flattened contents match what `render_all` produces for the stack files.
    let arts = render_all(&p).unwrap();
    let by_path = |name: &str| {
        out.files
            .iter()
            .find(|f| f.path == name)
            .map(|f| f.contents.as_str())
    };
    assert_eq!(by_path("compose.yaml"), Some(arts.compose.as_str()));
    assert_eq!(
        by_path("modules/envoy/envoy.yaml"),
        Some(arts.envoy.as_str())
    );
}

#[test]
fn app_upstream_becomes_the_gateway_catch_all() {
    // The app upstream is a plan input: setting it on the `PlanCtx` makes the planner emit an
    // `app` cluster and a `/` catch-all route on the shared listener — rendered straight from
    // the gateway config, with no render-time option.
    let p = baseline_catalog()
        .plan(
            &default_selection(),
            &PlanCtx {
                env_name: "lh-ref".into(),
                app: Some(AppUpstream {
                    service: "my-app".into(),
                    port: 8000,
                }),
                ..Default::default()
            },
        )
        .expect("plan should succeed");

    let arts = render_all(&p).unwrap();
    let (routes, order, clusters) = parse_envoy(&arts.envoy);

    let (cluster, rewrite) = routes.get("/").expect("the app catch-all is fronted");
    assert_eq!(cluster, "app");
    assert_eq!(*rewrite, None);
    assert_eq!(
        order.last().map(String::as_str),
        Some("/"),
        "the catch-all is the least-specific route, so it must be emitted last"
    );
    assert_eq!(
        clusters.get("app").map(String::as_str),
        Some("my-app:8000"),
        "the app cluster points at the configured service:port"
    );
}

#[test]
fn data_root_is_injected_and_relocatable() {
    use olai_stack_topology::{DATA_ROOT_DEFAULT, DATA_ROOT_VAR, ModuleId};

    let frag = |p: &olai_stack_topology::Plan, id: &str| {
        olai_stack_topology::render_all(p)
            .unwrap()
            .modules
            .into_iter()
            .find(|(m, _)| m == &ModuleId::from(id))
            .map(|(_, out)| out.fragment.clone())
            .unwrap()
    };

    // The data root is injected into *every* module's render env (not just data-bearing ones),
    // defaulting to `./.data` — render-only, so it's resolved into the fragment at plan time.
    let p = baseline_catalog()
        .plan(&default_selection(), &PlanCtx::default())
        .unwrap();
    for module in ["postgres", "rustfs", "unity-catalog-oss", "mlflow", "envoy"] {
        assert_eq!(
            p.injected
                .get(&ModuleId::from(module))
                .and_then(|e| e.get(DATA_ROOT_VAR)),
            Some(DATA_ROOT_DEFAULT),
            "{module} should see the default DATA_ROOT"
        );
    }

    // Persisting fragments mount under it by convention, with the default root baked in: a
    // Static fragment via `${DATA_ROOT}` substitution, a Template fragment via `{{ env.DATA_ROOT }}`.
    assert!(frag(&p, "postgres").contains("./.data/postgres:/var/lib/postgresql"));
    // RustFS is the exception: it runs as a non-root user, so it persists to a named volume
    // rather than a root-owned bind mount.
    assert!(frag(&p, "rustfs").contains("- rustfs-data:/data"));

    // Azurite is a Template fragment: it bakes the same default root via `{{ env.DATA_ROOT }}`.
    // Prefer it as the object_store so a consumer (mlflow) pulls it in and its fragment renders.
    let p_az = baseline_catalog()
        .plan(
            &Selection::modules(["mlflow"]),
            &PlanCtx {
                provider_preference: BTreeMap::from([(
                    "object_store".to_string(),
                    vec![ModuleId::from("azurite"), ModuleId::from("rustfs")],
                )]),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        frag(&p_az, "azurite").contains("./.data/azurite:/data"),
        "azurite (Template) bakes the default root: {}",
        frag(&p_az, "azurite")
    );

    // A custom root relocates every mount through the single knob — no fragment edits, and the
    // baked path follows. Render-only, so it does NOT leak into `.env`.
    let relocated = baseline_catalog()
        .plan(
            &default_selection(),
            &PlanCtx {
                data_root: "/var/lib/mystack".into(),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(frag(&relocated, "postgres").contains("/var/lib/mystack/postgres:"));
    assert_eq!(
        relocated.env.get(DATA_ROOT_VAR),
        None,
        "DATA_ROOT is render-only (baked at plan time), so it stays out of .env"
    );
}

#[test]
fn fragments_are_rendered_concrete_with_no_compose_fallbacks() {
    use olai_stack_topology::ModuleId;

    // Every fragment is rendered whole from the typed context: concrete ports, concrete
    // credentials, and zero `${VAR}` compose fallbacks left for runtime resolution. Include
    // jaeger explicitly (it is not in the default selection) so its fragment is rendered too.
    let p = baseline_catalog()
        .plan(
            &Selection::modules([
                "envoy",
                "rustfs",
                "postgres",
                "unity-catalog-oss",
                "mlflow",
                "jaeger",
            ]),
            &PlanCtx::default(),
        )
        .unwrap();
    let frag = |id: &str| {
        olai_stack_topology::render_all(&p)
            .unwrap()
            .modules
            .into_iter()
            .find(|(m, _)| m == &ModuleId::from(id))
            .map(|(_, out)| out.fragment.clone())
            .unwrap()
    };
    let rendered_file = |id: &str, suffix: &str| {
        olai_stack_topology::render_all(&p)
            .unwrap()
            .modules
            .into_iter()
            .find(|(module, _)| module == &ModuleId::from(id))
            .and_then(|(_, out)| {
                out.files
                    .into_iter()
                    .find(|file| file.path.ends_with(suffix))
            })
            .map(|file| file.contents)
            .unwrap()
    };

    // No fragment carries a compose `${VAR}` in its rendered body — all values are wired in at
    // plan time. (Header comments may *mention* `${VAR}` explanatorily, so check non-comment
    // lines only.)
    let body = |f: &str| -> String {
        f.lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .collect()
    };
    for id in [
        "postgres",
        "rustfs",
        "jaeger",
        "unity-catalog-oss",
        "mlflow",
    ] {
        let f = frag(id);
        assert!(
            !body(&f).contains("${"),
            "{id} fragment still has a ${{VAR}} in its body: {f}"
        );
        // Each is valid YAML.
        let _: Value = serde_yaml::from_str(&f).expect("fragment must be valid YAML");
    }

    // Backends are network-only: they `expose:` their ports to the compose network (and the
    // gateway) but never `ports:`-publish to the host, so two stacks rendered on one host don't
    // collide. The Envoy gateway is the sole host-facing surface.
    for id in ["postgres", "rustfs", "jaeger"] {
        assert!(
            !frag(id).contains("ports:"),
            "{id} must not publish host ports (network-only): {}",
            frag(id)
        );
    }
    assert!(frag("postgres").contains("expose:"));
    assert!(frag("postgres").contains("\"5432\""));
    assert!(frag("rustfs").contains("\"9000\""));
    assert!(frag("jaeger").contains("\"16686\""));

    // Postgres credentials live in ignored files, not the committed fragment.
    let pg = frag("postgres");
    assert!(!pg.contains("postgres:postgres@"));
    assert!(rendered_file("postgres", "/.env/db.env").contains("POSTGRES_USER=postgres"));

    // RustFS's services read the root keys from an ignored env file, with no `${AWS_*:-…}`
    // fallback, and the init iterates the provisioned buckets directly.
    let sw = frag("rustfs");
    let sw_env = rendered_file("rustfs", "/.env/rustfs.env");
    assert!(sw_env.contains("AWS_ACCESS_KEY_ID=rustfs-root"));
    assert!(sw_env.contains("RUSTFS_SECRET_KEY=rustfs-root-secret"));
    assert!(sw_env.contains("AWS_DEFAULT_REGION=us-east-1"));
    assert!(
        !sw.contains("rustfs-root"),
        "keys stay out of the fragment: {sw}"
    );
    assert!(sw.contains("s3 mb s3://unity"));
    assert!(sw.contains("s3 mb s3://mlflow"));

    // Edge case: rustfs selected with no object_store consumer → it provisions no buckets,
    // so its own connection isn't in the render context. The init service (which reads that
    // credential) must be skipped rather than failing to render.
    let p_bare = baseline_catalog()
        .plan(&Selection::modules(["rustfs"]), &PlanCtx::default())
        .expect("rustfs alone should plan");
    let sw_bare = olai_stack_topology::render_all(&p_bare)
        .unwrap()
        .modules
        .into_iter()
        .find(|(m, _)| m == &ModuleId::from("rustfs"))
        .map(|(_, out)| out.fragment.clone())
        .unwrap();
    let _: Value = serde_yaml::from_str(&sw_bare).expect("bare rustfs fragment must be valid YAML");
    assert!(
        !sw_bare.contains("rustfs-init"),
        "no buckets → no init service: {sw_bare}"
    );

    // Same edge case for azurite (the other object_store provider): preferred but with no
    // consumer, so it provisions no containers. Its init service reads the credential too, so it
    // must likewise be skipped rather than failing to render against an absent connection.
    let p_az_bare = baseline_catalog()
        .plan(
            &Selection::modules(["azurite"]),
            &PlanCtx {
                provider_preference: BTreeMap::from([(
                    "object_store".to_string(),
                    vec![ModuleId::from("azurite"), ModuleId::from("rustfs")],
                )]),
                ..Default::default()
            },
        )
        .expect("azurite alone should plan (no init service when it provisions nothing)");
    let az_bare = olai_stack_topology::render_all(&p_az_bare)
        .unwrap()
        .modules
        .into_iter()
        .find(|(m, _)| m == &ModuleId::from("azurite"))
        .map(|(_, out)| out.fragment.clone())
        .unwrap();
    let _: Value =
        serde_yaml::from_str(&az_bare).expect("bare azurite fragment must be valid YAML");
    assert!(
        !az_bare.contains("azurite-init"),
        "no containers → no init service: {az_bare}"
    );
}

/// Helpers for the forward-auth (`auth` knob) golden tests.
mod auth {
    use super::*;
    use olai_stack_topology::ModuleId;
    use std::collections::BTreeMap;

    /// A selection mixing a gatewayed object store (rustfs → dedicated listener), an API
    /// surface (mlflow), and a UI surface (headwaters), with the gateway's `auth` knob
    /// set to `on`. Exercises the protect/exempt boundary: API/UI on the shared listener get
    /// gated, the object store on its dedicated listener does not.
    fn auth_on_selection() -> Selection {
        let mut knob_overrides = BTreeMap::new();
        knob_overrides.insert(
            ModuleId::from("envoy"),
            BTreeMap::from([("auth".to_string(), "true".to_string())]),
        );
        Selection {
            modules: vec![
                "envoy".into(),
                "rustfs".into(),
                "postgres".into(),
                "mlflow".into(),
                "headwaters".into(),
            ],
            knob_overrides,
            ..Default::default()
        }
    }

    /// The shared listener (port 10000) from a rendered Envoy doc.
    fn shared_listener(doc: &Value) -> &Value {
        doc["static_resources"]["listeners"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|l| l["address"]["socket_address"]["port_value"].as_u64() == Some(10000))
            .expect("shared listener present")
    }

    fn http_filter_names(listener: &Value) -> Vec<String> {
        listener["filter_chains"][0]["filters"][0]["typed_config"]["http_filters"]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|f| f["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn auth_on_gates_only_the_shared_listener() {
        let p = crate::support::forward_auth_catalog()
            .plan(&auth_on_selection(), &PlanCtx::default())
            .unwrap();
        let arts = render_all(&p).unwrap();
        let doc: Value = serde_yaml::from_str(&arts.envoy).expect("valid Envoy YAML");

        // The shared listener strips spoofed identity, runs ext_authz, then routes.
        let shared = shared_listener(&doc);
        let filters = http_filter_names(shared);
        assert_eq!(
            filters,
            vec![
                "envoy.filters.http.header_mutation".to_string(),
                "envoy.filters.http.ext_authz".to_string(),
                "envoy.filters.http.router".to_string(),
            ],
            "ext_authz precedes the router on the shared listener: {filters:?}"
        );

        // Every dedicated listener (the gatewayed object store) is left open — router only.
        for l in doc["static_resources"]["listeners"].as_sequence().unwrap() {
            if l["address"]["socket_address"]["port_value"].as_u64() != Some(10000) {
                let filters = http_filter_names(l);
                assert_eq!(
                    filters,
                    vec!["envoy.filters.http.router".to_string()],
                    "dedicated listener is not gated: {filters:?}"
                );
            }
        }

        // The ext_authz filter (after the anti-spoof strip) targets the authelia cluster at its
        // documented path.
        let ext_authz = &shared["filter_chains"][0]["filters"][0]["typed_config"]["http_filters"]
            [1]["typed_config"];
        let http_service = &ext_authz["http_service"];
        assert_eq!(
            http_service["server_uri"]["cluster"].as_str(),
            Some("authelia")
        );
        assert_eq!(
            http_service["server_uri"]["uri"].as_str(),
            Some("authelia:9091")
        );
        assert_eq!(
            http_service["path_prefix"].as_str(),
            Some("/authelia/api/authz/ext-authz/")
        );

        // The authelia cluster exists, targeting the service on 9091.
        let clusters = doc["static_resources"]["clusters"].as_sequence().unwrap();
        let authelia = clusters
            .iter()
            .find(|c| c["name"].as_str() == Some("authelia"))
            .expect("authelia cluster present");
        let sock = &authelia["load_assignment"]["endpoints"][0]["lb_endpoints"][0]["endpoint"]["address"]
            ["socket_address"];
        assert_eq!(sock["address"].as_str(), Some("authelia"));
        assert_eq!(sock["port_value"].as_u64(), Some(9091));

        // The login portal is routed through the gateway at /authelia with ext_authz DISABLED
        // on that route, so a logged-out browser's deny-redirect can reach the login page.
        let vh = &shared["filter_chains"][0]["filters"][0]["typed_config"]["route_config"]["virtual_hosts"]
            [0];
        let portal = vh["routes"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|r| r["match"]["prefix"].as_str() == Some("/authelia"))
            .expect("portal route present");
        assert_eq!(portal["route"]["cluster"].as_str(), Some("authelia"));
        assert_eq!(
            portal["typed_per_filter_config"]["envoy.filters.http.ext_authz"]["disabled"].as_bool(),
            Some(true),
            "ext_authz is disabled on the portal route"
        );
    }

    #[test]
    fn auth_on_strips_client_identity_headers_and_allows_them_from_authelia() {
        let p = crate::support::forward_auth_catalog()
            .plan(&auth_on_selection(), &PlanCtx::default())
            .unwrap();
        let arts = render_all(&p).unwrap();
        let doc: Value = serde_yaml::from_str(&arts.envoy).expect("valid Envoy YAML");
        let shared = shared_listener(&doc);

        // Ingress: the first filter strips client-supplied identity headers (anti-spoof) —
        // before ext_authz, so the provider's asserted identity is never stripped with them.
        let filters = &shared["filter_chains"][0]["filters"][0]["typed_config"]["http_filters"];
        let stripped: BTreeSet<String> =
            filters[0]["typed_config"]["mutations"]["request_mutations"]
                .as_sequence()
                .expect("identity headers are stripped on ingress")
                .iter()
                .map(|m| m["remove"].as_str().unwrap().to_string())
                .collect();
        for h in [
            "Remote-User",
            "Remote-Email",
            "Remote-Name",
            "Remote-Groups",
        ] {
            assert!(
                stripped.contains(h),
                "{h} is stripped on ingress: {stripped:?}"
            );
        }
        assert!(
            shared["filter_chains"][0]["filters"][0]["typed_config"]["route_config"]
                ["virtual_hosts"][0]["request_headers_to_remove"]
                .is_null(),
            "a route-level strip would run after ext_authz and drop the asserted identity"
        );

        // Response: the same headers are allowed upstream (now sourced from Authelia). The
        // request/response policy lives under `http_service` on the ext_authz typed config.
        let http_service = &filters[1]["typed_config"]["http_service"];
        let allowed: BTreeSet<String> =
            http_service["authorization_response"]["allowed_upstream_headers"]["patterns"]
                .as_sequence()
                .unwrap()
                .iter()
                .map(|p| {
                    // Envoy lowercases header names: an exact, case-sensitive match on
                    // `Remote-User` would never forward anything.
                    assert_eq!(p["ignore_case"].as_bool(), Some(true), "{p:?}");
                    p["exact"].as_str().unwrap().to_string()
                })
                .collect();
        for h in [
            "Remote-User",
            "Remote-Email",
            "Remote-Name",
            "Remote-Groups",
        ] {
            assert!(allowed.contains(h), "{h} is allowed upstream: {allowed:?}");
        }

        // Both session (cookie) and API (authorization) auth are forwarded to Authelia.
        let req_allowed: BTreeSet<String> =
            http_service["authorization_request"]["allowed_headers"]["patterns"]
                .as_sequence()
                .unwrap()
                .iter()
                .map(|p| p["exact"].as_str().unwrap().to_string())
                .collect();
        assert!(req_allowed.contains("cookie"), "session auth forwarded");
        assert!(
            req_allowed.contains("authorization"),
            "header (API) auth forwarded"
        );
    }

    #[test]
    fn auth_on_pulls_in_the_authelia_module() {
        let p = baseline_catalog()
            .plan(&auth_on_selection(), &PlanCtx::default())
            .unwrap();

        // The knob pulls authelia into the graph: it renders a fragment and its two config files.
        let (_, out) = olai_stack_topology::render_all(&p)
            .unwrap()
            .modules
            .into_iter()
            .find(|(id, _)| id == &ModuleId::from("authelia"))
            .expect("authelia is pulled into the render set by the knob");
        let _: Value =
            serde_yaml::from_str(&out.fragment).expect("authelia fragment is valid YAML");
        for alias in ["authelia_config", "authelia_users"] {
            assert!(
                out.files.iter().any(|f| f.alias.as_deref() == Some(alias)),
                "authelia mounts {alias}"
            );
        }
        let users = out
            .files
            .iter()
            .find(|f| f.alias.as_deref() == Some("authelia_users"))
            .expect("authelia_users");
        assert_eq!(users.path, "modules/authelia/users.yml");
        assert!(users.preserve, "users.yml is operator-owned");
        assert_eq!(users.moved_from.as_deref(), Some("users.yml"));
        // How to manage users is a deployment step, collected into the environment's README.
        assert!(
            !out.files.iter().any(|f| f.path.ends_with("README.md")),
            "authelia renders no README of its own"
        );
        let materialized = p.materialize().unwrap();
        let readme = materialized
            .files
            .iter()
            .find(|f| f.path == "README.md")
            .expect("the deployment README");
        assert!(
            readme
                .contents
                .contains("Review the sign-in accounts (`authelia`)")
                && readme.contents.contains("modules/authelia/users.yml"),
            "{}",
            readme.contents
        );

        // The top-level compose includes the authelia fragment.
        let arts = render_all(&p).unwrap();
        assert!(
            arts.compose.contains("./modules/authelia/compose.yaml"),
            "compose includes the authelia fragment:\n{}",
            arts.compose
        );
        assert!(
            arts.compose.contains("file: ./modules/authelia/users.yml"),
            "users.yml is mounted from the authelia directory:\n{}",
            arts.compose
        );

        // The gateway waits for authelia to be healthy before serving.
        let (_, envoy_frag) = olai_stack_topology::render_all(&p)
            .unwrap()
            .modules
            .into_iter()
            .find(|(id, _)| id == &ModuleId::from("envoy"))
            .unwrap();
        let envoy_doc: Value = serde_yaml::from_str(&envoy_frag.fragment).unwrap();
        assert_eq!(
            envoy_doc["services"]["envoy"]["depends_on"]["authelia"]["condition"].as_str(),
            Some("service_healthy"),
            "envoy gates on authelia health when auth is on:\n{}",
            envoy_frag.fragment
        );

        // Auth serves the shared listener over HTTPS, so the gateway mints a certificate for its
        // `*.localhost` name, mounts it, and answers in-network callers at its dotted alias.
        let envoy = &envoy_doc["services"]["envoy"];
        assert_eq!(
            envoy["depends_on"]["gateway-certs"]["condition"].as_str(),
            Some("service_completed_successfully"),
            "{}",
            envoy_frag.fragment
        );
        assert_eq!(
            envoy["volumes"][0].as_str(),
            Some("gateway-certs:/certs:ro"),
            "{}",
            envoy_frag.fragment
        );
        // In-network, the dotted alias names the shared listener, and RustFS (as itself) has
        // its one plain-HTTP endpoint name. Authelia's issuer is on the sign-in host, so that
        // resolves to the gateway too: services verify its tokens at the URL browsers use.
        let aliases_of = |envoy: &Value| -> Vec<String> {
            envoy["networks"]["default"]["aliases"]
                .as_sequence()
                .unwrap()
                .iter()
                .filter_map(|a| a.as_str().map(String::from))
                .collect()
        };
        let cert_hosts_of = |envoy_doc: &Value| -> Vec<String> {
            envoy_doc["services"]["gateway-certs"]["environment"]["CERT_HOSTS"]
                .as_str()
                .unwrap()
                .split(' ')
                .map(String::from)
                .collect()
        };
        assert_eq!(
            aliases_of(envoy),
            [
                "lakehouse.internal",
                "lakehouse.localhost",
                "s3.lakehouse.localhost"
            ]
        );
        // The certificate covers the host-side sign-in name only.
        assert_eq!(cert_hosts_of(&envoy_doc), ["lakehouse.localhost"]);

        // With RustFS emulating AWS, the same certificate and aliases also cover its S3
        // hostnames.
        let mut emulated = auth_on_selection();
        emulated.knob_overrides.insert(
            "rustfs".into(),
            [("emulate_aws".to_string(), "true".to_string())].into(),
        );
        let p = baseline_catalog()
            .plan(&emulated, &PlanCtx::default())
            .unwrap();
        let (_, gw) = olai_stack_topology::render_all(&p)
            .unwrap()
            .modules
            .into_iter()
            .find(|(id, _)| id == &ModuleId::from("envoy"))
            .unwrap();
        let doc: Value = serde_yaml::from_str(&gw.fragment).unwrap();
        let aliases = aliases_of(&doc["services"]["envoy"]);
        assert!(
            aliases.iter().any(|a| a == "lakehouse.internal"),
            "{aliases:?}"
        );
        assert!(
            aliases.iter().any(|a| a == "s3.amazonaws.com"),
            "{aliases:?}"
        );
        assert!(
            aliases.iter().any(|a| a == "lakehouse.localhost"),
            "{aliases:?}"
        );
        let cert_hosts = cert_hosts_of(&doc);
        assert!(
            cert_hosts.iter().any(|h| h == "lakehouse.localhost"),
            "{cert_hosts:?}"
        );
        assert!(
            cert_hosts.iter().any(|h| h == "s3.amazonaws.com"),
            "{cert_hosts:?}"
        );
        assert!(
            !cert_hosts.iter().any(|h| h == "lakehouse.internal"),
            "{cert_hosts:?}"
        );
        assert!(
            envoy_frag
                .files
                .iter()
                .any(|f| f.alias.as_deref() == Some("gateway_certs_script")
                    && !f.contents.is_empty()),
            "the gateway ships its certificate script"
        );
    }

    #[test]
    fn auth_off_serves_the_gateway_without_tls() {
        // No object store either, so nothing else asks for the gateway's certificate.
        let p = baseline_catalog()
            .plan(
                &Selection::modules(["envoy", "headwaters"]),
                &PlanCtx::default(),
            )
            .unwrap();
        assert!(p.gateway.secure.is_none());
        let (_, envoy_frag) = olai_stack_topology::render_all(&p)
            .unwrap()
            .modules
            .into_iter()
            .find(|(id, _)| id == &ModuleId::from("envoy"))
            .unwrap();
        let envoy_doc: Value = serde_yaml::from_str(&envoy_frag.fragment).unwrap();
        assert!(envoy_doc["services"].get("gateway-certs").is_none());
        assert!(envoy_doc["services"]["envoy"].get("volumes").is_none());
    }

    #[test]
    fn auth_off_by_default_emits_no_filter_no_cluster_no_module() {
        // Same selection, knob left at its default (off).
        let sel = Selection::modules(["envoy", "rustfs", "postgres", "mlflow", "headwaters"]);
        let p = baseline_catalog().plan(&sel, &PlanCtx::default()).unwrap();
        let arts = render_all(&p).unwrap();
        let doc: Value = serde_yaml::from_str(&arts.envoy).expect("valid Envoy YAML");

        // No listener is gated, and no identity headers are stripped anywhere.
        for l in doc["static_resources"]["listeners"].as_sequence().unwrap() {
            let filters = http_filter_names(l);
            assert_eq!(
                filters,
                vec!["envoy.filters.http.router".to_string()],
                "no ext_authz when auth is off: {filters:?}"
            );
            let vh = &l["filter_chains"][0]["filters"][0]["typed_config"]["route_config"]["virtual_hosts"]
                [0];
            assert!(
                vh["request_headers_to_remove"].is_null(),
                "no header strip when auth is off"
            );
        }

        // No authelia cluster, and the module is absent from the graph entirely.
        let clusters = doc["static_resources"]["clusters"].as_sequence().unwrap();
        assert!(
            !clusters
                .iter()
                .any(|c| c["name"].as_str() == Some("authelia")),
            "no authelia cluster when auth is off"
        );
        assert!(
            !olai_stack_topology::render_all(&p)
                .unwrap()
                .modules
                .iter()
                .any(|(id, _)| id == &ModuleId::from("authelia")),
            "authelia is not pulled in when auth is off"
        );
        assert!(
            !arts.compose.contains("authelia"),
            "compose has no authelia reference when auth is off:\n{}",
            arts.compose
        );
    }
}

#[test]
fn rustfs_answers_the_aws_hostnames_through_the_gateway_tls_listener() {
    use olai_stack_topology::ModuleId;

    let mut selection = default_selection();
    selection.knob_overrides.insert(
        "rustfs".into(),
        [("emulate_aws".to_string(), "true".to_string())].into(),
    );
    let p = baseline_catalog()
        .plan(&selection, &PlanCtx::default())
        .unwrap();
    let tls = p
        .gateway
        .tls
        .as_ref()
        .expect("RustFS emulates AWS hostnames");
    assert_eq!(tls.port, 443);
    // Fixed STS/S3 hosts plus one virtual-hosted name per provisioned bucket and region form.
    for host in [
        "sts.amazonaws.com",
        "sts.us-east-1.amazonaws.com",
        "s3.us-east-1.amazonaws.com",
        "unity.s3.amazonaws.com",
        "unity.s3.us-east-1.amazonaws.com",
        "mlflow.s3.us-east-1.amazonaws.com",
    ] {
        assert!(
            tls.hosts.iter().any(|h| h == host),
            "missing {host}: {tls:?}"
        );
    }

    // Envoy: a TLS listener routing STS to the shim and S3 to RustFS, both real clusters.
    let envoy: Value = serde_yaml::from_str(&render_all(&p).unwrap().envoy).expect("valid YAML");
    let listener = envoy["static_resources"]["listeners"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|l| l["name"] == "emulated_tls")
        .expect("TLS listener");
    let chain = &listener["filter_chains"][0];
    assert_eq!(
        chain["transport_socket"]["typed_config"]["common_tls_context"]["tls_certificates"][0]
            ["certificate_chain"]["filename"]
            .as_str(),
        Some("/certs/leaf.pem")
    );
    let vhosts = chain["filters"][0]["typed_config"]["route_config"]["virtual_hosts"]
        .as_sequence()
        .unwrap();
    let vhost = |cluster: &str| {
        vhosts
            .iter()
            .find(|v| v["routes"][0]["route"]["cluster"] == cluster)
            .unwrap_or_else(|| panic!("no vhost for {cluster}"))
    };
    let domains = |cluster: &str| -> Vec<String> {
        vhost(cluster)["domains"]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|d| d.as_str().unwrap().to_string())
            .collect()
    };
    assert!(domains("sts-shim").contains(&"sts.us-east-1.amazonaws.com:443".to_string()));
    assert!(domains("rustfs").contains(&"unity.s3.us-east-1.amazonaws.com".to_string()));
    let clusters = parse_envoy(&render_all(&p).unwrap().envoy).2;
    assert_eq!(
        clusters.get("sts-shim").map(String::as_str),
        Some("sts-shim:8080")
    );
    assert_eq!(
        clusters.get("rustfs").map(String::as_str),
        Some("rustfs:9000")
    );

    // The gateway fragment holds the hosts as aliases and mints the CA first.
    let render = |id: &str| {
        olai_stack_topology::render_all(&p)
            .unwrap()
            .modules
            .into_iter()
            .find(|(m, _)| m == &ModuleId::from(id))
            .map(|(_, out)| out.clone())
            .unwrap()
    };
    let gw = render("envoy");
    let gw_yaml: Value = serde_yaml::from_str(&gw.fragment).expect("valid YAML");
    let aliases = gw_yaml["services"]["envoy"]["networks"]["default"]["aliases"]
        .as_sequence()
        .unwrap();
    assert!(
        aliases
            .iter()
            .any(|a| a == "unity.s3.us-east-1.amazonaws.com")
    );
    assert_eq!(
        gw_yaml["services"]["envoy"]["depends_on"]["gateway-certs"]["condition"].as_str(),
        Some("service_completed_successfully")
    );
    assert!(!gw_yaml["services"]["gateway-certs"].is_null());
    // A bare `gateway-certs:` volume declaration parses as a null value, so check the key.
    assert!(gw_yaml["volumes"].get("gateway-certs").is_some());
    let certs = gw
        .files
        .iter()
        .find(|f| f.path.ends_with("/certs.sh"))
        .expect("certificate script");
    assert_eq!(certs.alias.as_deref(), Some("gateway_certs_script"));
    assert!(certs.contents.starts_with("#!/usr/bin/env bash"));
    for alias in ["gateway_certs_script", "rustfs_sts_shim"] {
        assert!(
            olai_stack_topology::render_all(&p)
                .unwrap()
                .head
                .configs
                .iter()
                .any(|c| c.alias == alias),
            "{alias} declared at the head"
        );
    }

    // Without an emulating store, the gateway stays as it was: no TLS, no aliases, no script.
    let az = baseline_catalog()
        .plan(
            &Selection::modules(["envoy", "mlflow"]),
            &PlanCtx {
                provider_preference: BTreeMap::from([(
                    "object_store".to_string(),
                    vec![ModuleId::from("azurite")],
                )]),
                ..Default::default()
            },
        )
        .unwrap();
    let (_, gw) = olai_stack_topology::render_all(&az)
        .unwrap()
        .modules
        .into_iter()
        .find(|(m, _)| m == &ModuleId::from("envoy"))
        .unwrap();
    assert!(az.gateway.tls.is_none());
    assert!(gw.files.is_empty(), "empty certificate script is dropped");
    assert!(!gw.fragment.contains("aliases:") && !gw.fragment.contains("gateway-certs"));
    assert!(!render_all(&az).unwrap().envoy.contains("emulated_tls"));
}

#[test]
fn omnigent_database_password_stays_out_of_the_uri() {
    use olai_stack_topology::ModuleId;
    // Its own model keys, so the plan needs no MLflow.
    let mut sel = Selection::modules(["omnigent"]);
    sel.knob_overrides.insert(
        ModuleId::from("omnigent"),
        [("upstream".to_string(), "keys".to_string())].into(),
    );
    let p = baseline_catalog()
        .plan(&sel, &PlanCtx::default())
        .expect("plan succeeds");
    let (_, out) = olai_stack_topology::render_all(&p)
        .unwrap()
        .modules
        .into_iter()
        .find(|(id, _)| id == &ModuleId::from("omnigent"))
        .expect("Omnigent is in the render set");
    let env = &out
        .files
        .iter()
        .find(|file| file.path.ends_with("/.env/omnigent.env"))
        .expect("Omnigent env file")
        .contents;
    assert!(
        env.contains("DATABASE_URL=postgresql://postgres@db:5432/omnigent\n"),
        "{env}"
    );
    assert!(env.contains("\nPGPASSWORD="), "{env}");
}
