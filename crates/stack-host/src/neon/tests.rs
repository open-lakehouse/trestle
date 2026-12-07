use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use olai_stack_runtime::neon::{FakeNeon, NeonCall};
use olai_stack_state::{Draft, Store};
use olai_stack_topology::{EnvManifest, PlanCtx, Selection};

use super::*;
use crate::testing::MemorySecrets;
use crate::toolchain::CommandOutput;

fn store_with_workspace() -> (tempfile::TempDir, Arc<Store>, String) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join(olai_stack_state::DB_FILE)).unwrap());
    let ws = store.create_workspace("local", false).unwrap();
    (dir, store, ws.id.0)
}

fn defaults(env_var: Option<&str>, fallback: Option<&str>) -> ProjectDefaults {
    ProjectDefaults {
        env_var: env_var.map(Into::into),
        fallback: fallback.map(Into::into),
    }
}

fn environments(
    store: Arc<Store>,
    fake: Arc<FakeNeon>,
    fallback: Option<&str>,
) -> NeonEnvironments {
    NeonEnvironments::new(
        store,
        fake,
        Arc::new(MemorySecrets::default()),
        defaults(None, fallback),
    )
}

fn set_neon(store: &Store, ws: &str, config: serde_json::Value) {
    store
        .set_workspace_source(&WorkspaceId(ws.to_owned()), NEON_SOURCE, Some(config))
        .unwrap();
}

#[tokio::test]
async fn the_project_is_the_workspaces_then_the_env_var_then_the_fallback() {
    let (_dir, store, ws) = store_with_workspace();
    let fake = Arc::new(FakeNeon::new("p-env"));

    // Neither: the workspace has no project.
    let neon = environments(store.clone(), fake.clone(), None);
    assert!(matches!(
        neon.project(&ws),
        Err(Error::NoProject { workspace }) if workspace == "local"
    ));

    let neon = environments(store.clone(), fake.clone(), Some("p-fallback"));
    assert_eq!(
        neon.project(&ws).unwrap(),
        ("p-fallback".to_owned(), ProjectSource::Default)
    );

    // A variable no test sets is as good as none; one that is set wins over the fallback.
    let unset = NeonEnvironments::new(
        store.clone(),
        fake.clone(),
        Arc::new(MemorySecrets::default()),
        defaults(
            Some("OLAI_STACK_HOST_TEST_UNSET_PROJECT"),
            Some("p-fallback"),
        ),
    );
    assert_eq!(unset.project(&ws).unwrap().1, ProjectSource::Default);
    let set = NeonEnvironments::new(
        store.clone(),
        fake.clone(),
        Arc::new(MemorySecrets::default()),
        // Set in every test process (Cargo sets it for the test binary).
        defaults(Some("CARGO_PKG_NAME"), Some("p-fallback")),
    );
    assert_eq!(
        set.project(&ws).unwrap(),
        ("olai-stack-host".to_owned(), ProjectSource::Env)
    );

    set_neon(
        &store,
        &ws,
        serde_json::json!({ "project_id": "p-ws", "parent": "staging" }),
    );
    assert_eq!(
        set.project(&ws).unwrap(),
        ("p-ws".to_owned(), ProjectSource::Workspace)
    );
}

#[tokio::test]
async fn branches_list_the_default_first_and_which_trestle_owns() {
    let (_dir, store, ws) = store_with_workspace();
    let fake = Arc::new(FakeNeon::new("p"));
    let neon = environments(store, fake.clone(), Some("p"));
    create_owned_branch(fake.as_ref(), "p", "scratch", None, None, None)
        .await
        .unwrap();
    let listed = neon.branches(&ws, None).await.unwrap();
    assert_eq!(listed.project_id, "p");
    assert_eq!(listed.source, ProjectSource::Default);
    let rows: Vec<(&str, bool, bool)> = listed
        .branches
        .iter()
        .map(|b| (b.name.as_str(), b.default, b.owned))
        .collect();
    assert_eq!(rows, [("main", true, false), ("scratch", false, true)]);
    let listed = neon.branches(&ws, Some("p")).await.unwrap();
    assert_eq!(listed.source, ProjectSource::Environment);
}

#[tokio::test]
async fn only_owned_branches_are_reset_or_deleted() {
    let (_dir, store, ws) = store_with_workspace();
    let fake = Arc::new(FakeNeon::new("p"));
    let neon = environments(store, fake.clone(), Some("p"));
    create_owned_branch(fake.as_ref(), "p", "scratch", None, None, None)
        .await
        .unwrap();
    assert!(matches!(
        neon.delete_branch(&ws, "main").await,
        Err(Error::Neon { message }) if message.contains("main")
    ));
    neon.reset_branch(&ws, "scratch").await.unwrap();
    let deleted = neon.delete_branch(&ws, "scratch").await.unwrap();
    assert_eq!(deleted.name, "scratch");
    let names: Vec<String> = neon
        .branches(&ws, None)
        .await
        .unwrap()
        .branches
        .into_iter()
        .map(|b| b.name)
        .collect();
    assert_eq!(names, ["main"]);
}

#[tokio::test]
async fn a_branch_is_made_now_from_the_parent_owned_and_expiring() {
    let (_dir, store, ws) = store_with_workspace();
    let fake = Arc::new(FakeNeon::new("p"));
    let neon = environments(store.clone(), fake.clone(), None);
    create_owned_branch(fake.as_ref(), "p", "staging", None, None, None)
        .await
        .unwrap();
    set_neon(
        &store,
        &ws,
        serde_json::json!({ "project_id": "p", "parent": "staging" }),
    );
    let made = neon
        .create_branch(&ws, None, " demo ", Some(12))
        .await
        .unwrap();
    assert_eq!(made.name, "demo");
    assert!(made.owned && !made.default);
    assert!(made.expires_at.is_some());
    let staging = neon.find(&ws, "staging").await.unwrap();
    let parent = fake
        .branches("p")
        .await
        .unwrap()
        .into_iter()
        .find(|b| b.name == "demo")
        .and_then(|b| b.parent_id);
    assert_eq!(parent.as_deref(), Some(staging.id.as_str()));

    // A name the project has, or none, is refused.
    for name in ["demo", "  "] {
        assert!(matches!(
            neon.create_branch(&ws, None, name, None).await,
            Err(Error::Invalid { .. })
        ));
    }
}

/// A machine whose Neon CLI answers from `answers`, keyed by the joined arguments.
struct Canned(&'static [(&'static str, &'static str)]);

impl System for Canned {
    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }
    fn locate_neon(&self) -> Option<PathBuf> {
        Some("/opt/homebrew/bin/neon".into())
    }
    fn run(&self, _: &Path, args: &[&str]) -> std::io::Result<CommandOutput> {
        let key = args.join(" ");
        let stdout = self
            .0
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| *v)
            .unwrap_or_else(|| panic!("unexpected: {key}"));
        Ok(CommandOutput {
            success: true,
            stdout: stdout.into(),
            stderr: String::new(),
        })
    }
}

#[test]
fn projects_come_from_every_organization() {
    let system = Canned(&[
        (
            "orgs list --output json",
            r#"[{"id":"org-a","name":"acme","plan":"scale"},{"id":"org-b","name":"Me"}]"#,
        ),
        (
            "projects list --org-id org-a --output json",
            r#"[{"id":"p-eu","name":"acme-eu","region_id":"aws-eu-central-1"}]"#,
        ),
        (
            "projects list --org-id org-b --output json",
            r#"[{"id":"p-2","name":"scratch"},{"id":"p-1","name":"playground"}]"#,
        ),
    ]);
    let projects = list_projects(&system).unwrap();
    let rows: Vec<(&str, &str)> = projects
        .iter()
        .map(|p| (p.org.as_str(), p.name.as_str()))
        .collect();
    assert_eq!(
        rows,
        [("Me", "playground"), ("Me", "scratch"), ("acme", "acme-eu")]
    );
}

#[test]
fn without_the_neon_cli_projects_are_an_error() {
    let system = crate::testing::FakeCli::new();
    assert!(
        matches!(list_projects(&system), Err(Error::Unavailable { message, .. }) if message.contains("isn't installed"))
    );
}

#[test]
fn project_info_reads_the_region_and_the_org_s_plan() {
    // The shapes `neon` 9.3 prints (2026-11-20), trimmed.
    let system = Canned(&[
        (
            "projects get p-1 --output json",
            r#"{"id":"p-1","name":"acme-eu","region_id":"aws-eu-central-1","org_id":"org-a"}"#,
        ),
        (
            "orgs list --output json",
            r#"[{"id":"org-a","name":"acme","plan":"scale"},{"id":"org-b","name":"Me","plan":"free"}]"#,
        ),
    ]);
    assert_eq!(project_info(&system, "p-1").unwrap(), scale());
}

/// A gateway that answers every listing with `status` and `body`, or fails.
struct CannedModels(std::result::Result<(u16, &'static [u8]), &'static str>);

#[async_trait::async_trait]
impl ModelsApi for CannedModels {
    async fn get_models(
        &self,
        base_url: &str,
        token: &str,
    ) -> std::result::Result<(u16, Vec<u8>), String> {
        assert!(base_url.ends_with(".aws.neon.tech"), "{base_url}");
        assert!(token.starts_with("nt_fake_trestle-models-dev"), "{token}");
        self.0
            .map(|(status, body)| (status, body.to_vec()))
            .map_err(str::to_owned)
    }
}

const ENABLED: &[u8] = include_bytes!("../../tests/fixtures/neon/v1-models-enabled.json");
const CREDITS: &[u8] = include_bytes!("../../tests/fixtures/neon/v1-models-credits-required.json");

fn scale() -> ProjectInfo {
    ProjectInfo {
        region: Some("aws-eu-central-1".into()),
        plan: Some("scale".into()),
    }
}

async fn status_of(
    fake: &Arc<FakeNeon>,
    info: &ProjectInfo,
    models: CannedModels,
    seeded: &[&str],
) -> NeonGateway {
    let (_dir, store, ws) = store_with_workspace();
    let neon = environments(store, fake.clone(), Some("p"));
    let seeded: Vec<String> = seeded.iter().map(|s| (*s).to_owned()).collect();
    neon.gateway(
        &ws,
        None,
        "main",
        info,
        &models,
        "trestle-models-dev",
        &seeded,
    )
    .await
    .unwrap()
}

fn minted_and_revoked(fake: &FakeNeon) -> (usize, usize) {
    let calls = fake.calls();
    (
        calls
            .iter()
            .filter(|c| matches!(c, NeonCall::CreateCredential(..)))
            .count(),
        calls
            .iter()
            .filter(|c| matches!(c, NeonCall::RevokeCredential(..)))
            .count(),
    )
}

#[tokio::test]
async fn the_gateway_lists_its_enabled_models_and_revokes_the_listing_credential() {
    let fake = Arc::new(FakeNeon::new("p"));
    fake.set_ai_gateway("main", true);
    let status = status_of(
        &fake,
        &scale(),
        CannedModels(Ok((200, ENABLED))),
        &["claude-opus-5-5", "claude-opus-9"],
    )
    .await;
    assert_eq!(status.problem, None);
    assert!(status.models.iter().any(|m| m.id == "claude-sonnet-5-5"));
    assert_eq!(status.missing_seeded, ["claude-opus-9"]);
    assert_eq!(status.branch_name, "main");
    assert!(status.base_url.unwrap().ends_with(".aws.neon.tech"));
    assert_eq!(
        status.console_url,
        format!(
            "https://console.neon.tech/app/projects/p/branches/{}/ai-gateway",
            status.branch
        )
    );
    assert_eq!(minted_and_revoked(&fake), (1, 1));
    assert!(fake.credentials("main").is_empty());
}

#[tokio::test]
async fn no_credits_and_a_failed_listing_are_problems_and_still_revoke() {
    let fake = Arc::new(FakeNeon::new("p"));
    fake.set_ai_gateway("main", true);
    let status = status_of(&fake, &scale(), CannedModels(Ok((200, CREDITS))), &[]).await;
    assert!(
        matches!(&status.problem, Some(GatewayProblem::Credits { recovery_url: Some(u) }) if u.contains("billing")),
        "{:?}",
        status.problem
    );
    assert!(status.models.is_empty());
    let status = status_of(
        &fake,
        &scale(),
        CannedModels(Err("connection refused")),
        &[],
    )
    .await;
    assert_eq!(
        status.problem,
        Some(GatewayProblem::Unreachable {
            message: "connection refused".into()
        })
    );
    assert_eq!(minted_and_revoked(&fake), (2, 2));
    assert!(fake.credentials("main").is_empty());
}

#[tokio::test]
async fn a_free_plan_or_a_region_without_the_gateway_mints_nothing() {
    let fake = Arc::new(FakeNeon::new("p"));
    fake.set_ai_gateway("main", true);
    let free = ProjectInfo {
        plan: Some("free".into()),
        ..scale()
    };
    let status = status_of(&fake, &free, CannedModels(Ok((200, ENABLED))), &[]).await;
    assert_eq!(status.problem, Some(GatewayProblem::PaidPlan));
    let azure = ProjectInfo {
        region: Some("azure-eastus2".into()),
        ..scale()
    };
    let status = status_of(&fake, &azure, CannedModels(Ok((200, ENABLED))), &[]).await;
    assert!(matches!(
        status.problem,
        Some(GatewayProblem::Region { .. })
    ));
    // The fake's disabled gateway (the real API's 404 is `says_unavailable`).
    fake.set_ai_gateway("main", false);
    let status = status_of(&fake, &scale(), CannedModels(Ok((200, ENABLED))), &[]).await;
    assert_eq!(
        status.problem,
        Some(GatewayProblem::Region {
            region: Some("aws-eu-central-1".into())
        })
    );
    assert_eq!(minted_and_revoked(&fake), (0, 0));
}

#[tokio::test]
async fn the_http_listing_sends_the_bearer_to_v1_models() {
    use axum::http::{HeaderMap, StatusCode};

    async fn models(headers: HeaderMap) -> (StatusCode, &'static [u8]) {
        match headers.get("authorization").and_then(|v| v.to_str().ok()) {
            Some("Bearer nt_test") => (StatusCode::OK, ENABLED),
            _ => (
                StatusCode::UNAUTHORIZED,
                include_bytes!("../../tests/fixtures/neon/v1-models-unauthorized.json"),
            ),
        }
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let app = axum::Router::new().route("/v1/models", axum::routing::get(models));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = gateway::HttpModels::default();
    let (status, body) = http.get_models(&base, "nt_test").await.unwrap();
    assert_eq!(status, 200);
    assert!(
        !gateway::interpret(status, &body)
            .unwrap()
            .enabled
            .is_empty()
    );
    let (status, body) = http.get_models(&base, "nt_wrong").await.unwrap();
    assert_eq!(status, 401);
    assert!(matches!(
        gateway::interpret(status, &body),
        Err(GatewayProblem::Unreachable { .. })
    ));
}

fn catalog_fn() -> olai_stack_topology::FunctionRequirement {
    olai_stack_topology::FunctionRequirement {
        module: olai_stack_topology::ModuleId::new("unity-catalog-rs"),
        slug: "catalog-fn".into(),
        url_var: Some("CATALOG_URL".into()),
        env: Default::default(),
        secrets: Vec::new(),
    }
}

#[test]
fn needs_read_as_the_dialog_shows_them() {
    let none = NeonNeeds::of(&NeonRequirements::default(), &SlugKeys);
    assert!(!none.needed);
    assert_eq!(none.describe(), "the branch's variables");

    let req = NeonRequirements {
        functions: vec![catalog_fn()],
        databases: vec!["catalog".into()],
        buckets: vec!["data".into()],
        ..Default::default()
    };
    let keys = |slug: &str| format!("key-of-{slug}");
    let needs = NeonNeeds::of(&req, &keys);
    assert!(needs.needed && needs.storage);
    assert_eq!(needs.functions, ["key-of-catalog-fn"]);
    assert_eq!(
        needs.describe(),
        "functions key-of-catalog-fn; databases catalog; object storage"
    );
}

/// A workspace `local` on project `p`, an environment `dev` with a revision, an instance
/// of it, and the binding over them, its secrets in memory.
struct Bound {
    _dir: tempfile::TempDir,
    store: Arc<Store>,
    fake: Arc<FakeNeon>,
    secrets: Arc<MemorySecrets>,
    neon: NeonEnvironments,
    ws: Workspace,
    env: Environment,
    instance: Instance,
}

fn bound(config: serde_json::Value) -> Bound {
    let (dir, store, ws_id) = store_with_workspace();
    set_neon(&store, &ws_id, config);
    let ws = store.workspace_by_id(&WorkspaceId(ws_id)).unwrap();
    let manifest = EnvManifest::new(
        Selection::modules(["unity-catalog-oss"]),
        PlanCtx::default(),
    );
    let env = store
        .create_environment(&ws.id, "dev", Draft::new(manifest))
        .unwrap();
    let rev = store.commit_draft(&env.id).unwrap();
    let instance = store.create_instance(&env.id, rev.number()).unwrap();
    let fake = Arc::new(FakeNeon::new("p"));
    let secrets = Arc::new(MemorySecrets::default());
    let neon = NeonEnvironments::new(
        store.clone(),
        fake.clone(),
        secrets.clone(),
        ProjectDefaults::default(),
    );
    Bound {
        _dir: dir,
        store,
        fake,
        secrets,
        neon,
        ws,
        env,
        instance,
    }
}

fn storage() -> NeonRequirements {
    NeonRequirements {
        buckets: vec!["data".into()],
        ..Default::default()
    }
}

#[tokio::test]
async fn binding_records_the_source_and_keeps_the_credential_s_secret() {
    let b = bound(serde_json::json!({ "project_id": "p" }));
    let binding = b
        .neon
        .bind_branch(
            &b.ws,
            &b.env,
            &b.instance,
            1,
            None,
            Branch::Existing("main"),
            &storage(),
        )
        .await
        .unwrap();
    assert_eq!(binding.branch_name, "main");
    let credential = binding.storage_credential.clone().unwrap();
    assert_eq!(credential.secret.provider, "keychain");
    assert_eq!(
        credential.secret.key,
        format!("neon/local/dev/r1/{}", credential.token_id)
    );
    assert!(
        b.secrets
            .values
            .lock()
            .unwrap()
            .contains_key(&credential.secret.key)
    );
    let instance = b.store.instance(&b.instance.id).unwrap();
    assert_eq!(binding_of(&instance), Some(binding.clone()));
    assert_eq!(
        bound_branch(&instance, &SlugKeys).map(|b| b.name),
        Some("main".to_owned())
    );

    // Bound already: the same binding, nothing minted.
    let calls = b.fake.calls().len();
    let again = b
        .neon
        .bind_branch(
            &b.ws,
            &b.env,
            &instance,
            1,
            None,
            Branch::Existing("br-main"),
            &storage(),
        )
        .await
        .unwrap();
    assert_eq!(again, binding);
    assert_eq!(b.fake.calls().len(), calls);

    // Unbound: the credential revoked, its secret and the source gone.
    b.neon.unbind_instance(&instance).await.unwrap();
    assert!(b.fake.credentials("main").is_empty());
    assert!(b.secrets.values.lock().unwrap().is_empty());
    assert_eq!(binding_of(&b.store.instance(&b.instance.id).unwrap()), None);
}

#[tokio::test]
async fn binding_another_branch_undoes_the_first() {
    let b = bound(serde_json::json!({ "project_id": "p" }));
    create_owned_branch(b.fake.as_ref(), "p", "scratch", None, None, None)
        .await
        .unwrap();
    let first = b
        .neon
        .bind_branch(
            &b.ws,
            &b.env,
            &b.instance,
            1,
            None,
            Branch::Existing("main"),
            &storage(),
        )
        .await
        .unwrap();
    let instance = b.store.instance(&b.instance.id).unwrap();
    let second = b
        .neon
        .bind_branch(
            &b.ws,
            &b.env,
            &instance,
            1,
            None,
            Branch::Existing("scratch"),
            &storage(),
        )
        .await
        .unwrap();
    assert_eq!(second.branch_name, "scratch");
    assert!(b.fake.credentials("main").is_empty());
    assert_eq!(b.fake.credentials("scratch").len(), 1);
    let first_key = first.storage_credential.unwrap().secret.key;
    assert!(!b.secrets.values.lock().unwrap().contains_key(&first_key));
}

#[tokio::test]
async fn a_new_branch_is_named_for_the_revision_made_from_the_parent_and_expiring() {
    let b = bound(serde_json::json!({ "project_id": "p", "parent": "staging" }));
    create_owned_branch(b.fake.as_ref(), "p", "staging", None, None, None)
        .await
        .unwrap();
    let target = NeonTarget {
        project: None,
        branch: BranchChoice::New { ttl_hours: Some(2) },
    };
    let binding = b
        .neon
        .bind_instance(
            &b.ws,
            &b.env,
            &b.instance,
            1,
            &target,
            &NeonRequirements::default(),
        )
        .await
        .unwrap();
    assert_eq!(binding.branch_name, "local-dev-r1");
    let made = b
        .fake
        .branches("p")
        .await
        .unwrap()
        .into_iter()
        .find(|br| br.name == "local-dev-r1")
        .unwrap();
    assert!(made.is_owned());
    assert!(made.expires_at.is_some());
    let staging = b.neon.find(&b.ws.id.0, "staging").await.unwrap();
    assert_eq!(made.parent_id.as_deref(), Some(staging.id.as_str()));
}

#[tokio::test]
async fn a_secret_that_can_t_be_stored_leaves_no_credential_behind() {
    let b = bound(serde_json::json!({ "project_id": "p" }));
    b.secrets.refuse.store(true, Ordering::Relaxed);
    let err = b
        .neon
        .bind_branch(
            &b.ws,
            &b.env,
            &b.instance,
            1,
            None,
            Branch::Existing("main"),
            &storage(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Secret { .. }), "{err}");
    assert!(b.fake.credentials("main").is_empty());
    assert_eq!(binding_of(&b.store.instance(&b.instance.id).unwrap()), None);
}

#[tokio::test]
async fn a_bound_instance_gains_a_gateway_credential_when_the_plan_needs_one() {
    let b = bound(serde_json::json!({ "project_id": "p" }));
    b.fake.set_ai_gateway("main", true);
    let binding = b
        .neon
        .bind_branch(
            &b.ws,
            &b.env,
            &b.instance,
            1,
            None,
            Branch::Existing("main"),
            &NeonRequirements::default(),
        )
        .await
        .unwrap();
    assert!(binding.ai_gateway_credential.is_none());
    let instance = b.store.instance(&b.instance.id).unwrap();
    let gateway = NeonRequirements {
        ai_gateway: true,
        ..Default::default()
    };
    let binding = b
        .neon
        .bind_branch(
            &b.ws,
            &b.env,
            &instance,
            1,
            None,
            Branch::Existing("main"),
            &gateway,
        )
        .await
        .unwrap();
    let credential = binding.ai_gateway_credential.clone().unwrap();
    assert!(
        b.secrets
            .values
            .lock()
            .unwrap()
            .contains_key(&credential.secret.key)
    );
    assert_eq!(
        binding_of(&b.store.instance(&b.instance.id).unwrap()),
        Some(binding)
    );
}

#[tokio::test]
async fn a_workspace_without_a_project_can_t_bind() {
    let b = bound(serde_json::json!({}));
    let err = b
        .neon
        .bind_branch(
            &b.ws,
            &b.env,
            &b.instance,
            1,
            None,
            Branch::Existing("main"),
            &NeonRequirements::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::NoProject { .. }), "{err}");
}

#[tokio::test]
async fn function_roots_are_the_bound_functions_by_key() {
    let b = bound(serde_json::json!({ "project_id": "p" }));
    b.fake.deploy_function("main", "catalog-fn");
    b.fake.deploy_function("main", "other-fn");
    let req = NeonRequirements {
        functions: vec![catalog_fn()],
        ..Default::default()
    };
    let binding = b
        .neon
        .bind_branch(
            &b.ws,
            &b.env,
            &b.instance,
            1,
            None,
            Branch::Existing("main"),
            &req,
        )
        .await
        .unwrap();
    let keys = |slug: &str| format!("key-of-{slug}");
    let roots = b.neon.function_roots(&binding, &keys).await.unwrap();
    let keys: Vec<&str> = roots.iter().map(|r| r.key.as_str()).collect();
    assert_eq!(keys, ["key-of-catalog-fn"]);
    assert!(!roots[0].url.is_empty());
}

/// Every operation a front end awaits on a multi-threaded runtime is `Send`.
#[allow(dead_code)]
fn the_binding_s_futures_are_send(
    neon: &NeonEnvironments,
    binding: &NeonBinding,
    ws: &Workspace,
    env: &Environment,
    instance: &Instance,
    target: &NeonTarget,
    req: &NeonRequirements,
) {
    fn send<T: Send>(_: T) {}
    send(neon.function_roots(binding, &SlugKeys));
    send(neon.bind_instance(ws, env, instance, 1, target, req));
    send(neon.unbind_instance(instance));
    send(neon.branches("ws", None));
    send(neon.create_branch("ws", None, "b", None));
}
