use std::path::{Path, PathBuf};

use olai_stack_runtime::neon::{FakeNeon, NeonBinding};
use olai_stack_runtime::{FakeCall, FakeEngine, Keyring, parse_log_line};
use olai_stack_state::{
    DB_FILE, Draft, EnvironmentId, SecretRef, VarScope, VarValue, read_env_dir,
};
use olai_stack_topology::{ModuleId, PlanCtx, Selection, baseline_selection};

use super::secrets::{self, SealingKey};
use super::*;
use crate::neon::{BranchChoice, ProjectDefaults};
use crate::testing::{MemoryProvider, MemorySecrets};

/// The key Unity Catalog's server (`unity-catalog-rs`) sealed under before its keyring.
const UC_KEK_VAR: &str = "UC_SERVER_KEK";
const OLD_KEK: &str = "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=";

struct Fixture {
    _dir: tempfile::TempDir,
    store: Arc<Store>,
    engine: FakeEngine,
    host: Host,
    keychain: Arc<MemorySecrets>,
    workspace: String,
    dev: String,
}

/// Workspace `local` with environment `dev` on the baseline selection, on a fake engine,
/// minting into a keychain in memory.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join(DB_FILE)).unwrap());
    let ws = store.create_workspace("local", false).unwrap();
    let env = store
        .create_environment(&ws.id, "dev", draft_of(baseline_selection()))
        .unwrap();
    let engine = FakeEngine::new();
    let keychain = Arc::new(MemorySecrets::default());
    let host = host_on(&store, &engine).with_secrets(
        keychain.clone(),
        SecretProviders::new().with(MemoryProvider(keychain.clone())),
    );
    Fixture {
        _dir: dir,
        store,
        engine,
        host,
        keychain,
        workspace: ws.id.0,
        dev: env.id.0,
    }
}

/// Instances' ids.
pub(crate) fn ids_of(instances: Vec<Instance>) -> Vec<String> {
    instances.into_iter().map(|i| i.id.0).collect()
}

/// The branch environment `env`'s instances are bound to.
fn bound_branch(store: &Store, env: &str) -> Option<NeonBinding> {
    store
        .instances_of(&EnvironmentId(env.to_owned()))
        .unwrap()
        .iter()
        .find_map(neon::binding_of)
}

fn host_on(store: &Arc<Store>, engine: &FakeEngine) -> Host {
    Host::builder(Arc::clone(store), Arc::new(engine.clone()))
        .without_port_probe()
        .start_timeout(START_TIMEOUT)
        .build()
}

fn draft_of(selection: Selection) -> Draft {
    Draft::new(EnvManifest::new(selection, PlanCtx::default()))
}

impl Fixture {
    fn env(&self) -> EnvironmentId {
        EnvironmentId(self.dev.clone())
    }

    /// Change the draft's selection, then commit it.
    fn commit_with(&self, edit: impl FnOnce(&mut Selection)) {
        let mut draft = self.store.environment(&self.env()).unwrap().draft;
        edit(&mut draft.manifest.selection);
        self.store.update_draft(&self.env(), &draft).unwrap();
        self.store.commit_draft(&self.env()).unwrap();
    }

    fn commit(&self) {
        self.store.commit_draft(&self.env()).unwrap();
    }

    /// Another environment of the workspace, on the baseline, committed.
    fn other(&self, name: &str) -> String {
        let env = self
            .store
            .create_environment(
                &WorkspaceId(self.workspace.clone()),
                name,
                draft_of(baseline_selection()),
            )
            .unwrap();
        self.store.commit_draft(&env.id).unwrap();
        env.id.0
    }

    async fn start(&self) -> Result<Started> {
        self.host.start(&self.dev, StartOptions::default()).await
    }

    fn set_literal(&self, name: &str, value: &str) {
        self.store
            .modify_vars(&VarScope::Environment(self.env()), |vars| {
                vars.set(name, VarValue::Literal(value.into()));
                Ok::<_, Error>(())
            })
            .unwrap();
    }

    /// Set `var` on `scope` to a keychain reference holding `value`.
    fn set_keychain_var(&self, scope: VarScope, var: &str, value: &str) {
        let key = secrets::secret_key(&self.env(), var);
        self.keychain
            .values
            .lock()
            .unwrap()
            .insert(key.clone(), value.to_owned());
        self.store
            .modify_vars(&scope, |vars| {
                vars.set(
                    var,
                    VarValue::Secret(SecretRef {
                        provider: "keychain".into(),
                        key,
                    }),
                );
                Ok::<_, Error>(())
            })
            .unwrap();
    }

    /// The keyring variable of unity-catalog-rs's key in the head revision's plan.
    fn keyring_var(&self) -> String {
        let head = self.store.environment(&self.env()).unwrap().head.unwrap();
        let (plan, _) = self.host.revision_plan(&self.dev, head).unwrap();
        secrets::sealing_keys(&plan)
            .into_iter()
            .next()
            .expect("a key it seals under")
            .var
    }

    fn keychain_len(&self) -> usize {
        self.keychain.values.lock().unwrap().len()
    }
}

/// Run Unity Catalog as `implementation`, in a container.
fn run_unity_catalog(selection: &mut Selection, implementation: &str) {
    selection
        .modules
        .retain(|m| !m.as_str().starts_with("unity-catalog"));
    selection.modules.push(ModuleId(implementation.into()));
}

fn add_module(selection: &mut Selection, module: &str) {
    if !selection.modules.iter().any(|m| m.as_str() == module) {
        selection.modules.push(ModuleId(module.into()));
    }
}

/// The directory and environment of the last `up`.
fn last_up(engine: &FakeEngine) -> (PathBuf, BTreeMap<String, String>) {
    engine
        .calls()
        .into_iter()
        .rev()
        .find_map(|c| match c {
            FakeCall::Up { dir, env, .. } => Some((dir, env)),
            _ => None,
        })
        .expect("an up")
}

fn ups(engine: &FakeEngine) -> usize {
    engine
        .calls()
        .iter()
        .filter(|c| matches!(c, FakeCall::Up { .. }))
        .count()
}

/// Every file under `dir`.
fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for entry in std::fs::read_dir(d).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path)
            } else {
                files.push(path)
            }
        }
    }
    files
}

// ---- lifecycle -------------------------------------------------------------------------

#[tokio::test]
async fn start_needs_a_revision() {
    let f = fixture();
    assert_eq!(
        f.start().await,
        Err(Error::NoRevision { env: "dev".into() })
    );
    assert!(f.engine.calls().is_empty());
}

#[tokio::test]
async fn start_runs_the_head_revision_and_reports_its_containers() {
    let f = fixture();
    f.commit();
    f.engine.script(
        "local_dev_r1",
        [
            ("postgres", Health::Healthy),
            ("unitycatalog", Health::Starting),
        ],
    );
    let started = f.start().await.unwrap();
    assert!(started.notes.is_empty(), "{:?}", started.notes);
    let status = started.status;
    assert_eq!(status.revision, 1);
    assert_eq!(status.desired, "running");
    assert_eq!(status.slot, Some(0));
    assert_eq!(status.project, "local_dev_r1");
    assert_eq!(status.gateway_url.as_deref(), Some("http://localhost:9080"));
    let health: Vec<(&str, &str)> = status
        .services
        .iter()
        .map(|s| (s.service.as_str(), s.health.as_str()))
        .collect();
    assert_eq!(
        health,
        [("postgres", "healthy"), ("unitycatalog", "starting")]
    );

    // Starting again reuses the instance (and its slot).
    let again = f.start().await.unwrap().status;
    assert_eq!(again.id, status.id);

    let run = f.host.workspace_run(&f.workspace).await.unwrap();
    assert_eq!(run.engine_problem, None);
    assert_eq!(run.environments[0].head, Some(1));
    assert_eq!(run.environments[0].instances, vec![again]);
}

#[tokio::test]
async fn an_older_revision_starts_when_asked_for() {
    let f = fixture();
    f.commit();
    f.commit_with(|s| add_module(s, "jaeger"));
    let first = f
        .host
        .start(
            &f.dev,
            StartOptions {
                revision: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(first.status.revision, 1);
    assert_eq!(first.status.project, "local_dev_r1");
}

#[tokio::test]
async fn each_container_names_the_module_it_belongs_to() {
    let f = fixture();
    f.commit();
    // Compose names a service after its spec, not its module: Unity Catalog's is
    // `unitycatalog`.
    f.engine.script(
        "local_dev_r1",
        [
            ("unitycatalog", Health::Healthy),
            ("not-in-the-plan", Health::Healthy),
        ],
    );
    let modules = |status: &InstanceStatus| -> Vec<(String, Option<String>)> {
        status
            .services
            .iter()
            .map(|s| (s.service.clone(), s.module.clone()))
            .collect()
    };
    let started = f.start().await.unwrap().status;
    assert_eq!(
        modules(&started),
        [
            // By the API it serves, as a front end's service directory lists it.
            ("unitycatalog".into(), Some("unity-catalog".into())),
            ("not-in-the-plan".into(), None)
        ]
    );
}

#[tokio::test]
async fn stop_takes_it_down_and_keeps_the_slot() {
    let f = fixture();
    f.commit();
    let started = f.start().await.unwrap().status;
    f.host.stop_environment(&f.dev).await.unwrap();
    let run = f.host.workspace_run(&f.workspace).await.unwrap();
    let instance = &run.environments[0].instances[0];
    assert_eq!(instance.id, started.id);
    assert_eq!(instance.desired, "stopped");
    assert_eq!(instance.slot, Some(0));
    assert!(instance.services.is_empty(), "{:?}", instance.services);
}

#[tokio::test]
async fn a_failed_up_stays_wanted_running_until_stopped() {
    let f = fixture();
    f.commit();
    f.engine.fail_up("local_dev_r1");
    assert!(matches!(f.start().await, Err(Error::Compose { .. })));
    let run = f.host.workspace_run(&f.workspace).await.unwrap();
    assert_eq!(run.environments[0].instances[0].desired, "running");
    f.host.stop_environment(&f.dev).await.unwrap();
    let run = f.host.workspace_run(&f.workspace).await.unwrap();
    assert_eq!(run.environments[0].instances[0].desired, "stopped");
}

#[tokio::test]
async fn without_docker_the_status_says_so() {
    let f = fixture();
    f.commit();
    f.start().await.unwrap();
    f.engine.set_unavailable(true);
    let run = f.host.workspace_run(&f.workspace).await.unwrap();
    assert!(run.engine_problem.is_some());
    assert_eq!(run.environments[0].instances[0].desired, "running");
    assert!(matches!(f.start().await, Err(Error::Unavailable { .. })));
}

#[tokio::test]
async fn a_new_revision_starts_as_a_new_instance_on_its_own_slot() {
    let f = fixture();
    f.commit();
    f.start().await.unwrap();
    f.commit_with(|s| {
        s.modules.pop();
    });
    let second = f.start().await.unwrap().status;
    assert_eq!((second.revision, second.slot), (2, Some(1)));
    assert_eq!(
        second.gateway_url.as_deref(),
        Some("http://localhost:10080")
    );
}

#[tokio::test]
async fn one_at_a_time_stops_the_workspace_s_other_instances_first() {
    let f = fixture();
    f.commit();
    let prod = f.other("prod");
    let dev = f.start().await.unwrap().status;
    let side = f
        .host
        .start(&prod, StartOptions::default())
        .await
        .unwrap()
        .status;
    assert_eq!(f.engine.projects().len(), 2, "side by side by default");

    f.commit_with(|s| add_module(s, "jaeger"));
    let only = f
        .host
        .start(
            &f.dev,
            StartOptions {
                one_at_a_time: true,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .status;
    assert_eq!(only.revision, 2);
    assert_eq!(
        f.engine.projects().into_iter().collect::<Vec<_>>(),
        ["local_dev_r2"]
    );
    let run = f.host.workspace_run(&f.workspace).await.unwrap();
    let desired = |id: &str| {
        run.environments
            .iter()
            .flat_map(|e| &e.instances)
            .find(|i| i.id == id)
            .map(|i| i.desired.clone())
    };
    assert_eq!(desired(&dev.id).as_deref(), Some("stopped"));
    assert_eq!(desired(&side.id).as_deref(), Some("stopped"));
    assert_eq!(desired(&only.id).as_deref(), Some("running"));
}

#[tokio::test]
async fn a_start_check_refuses_before_anything_stops_or_starts() {
    let f = fixture();
    f.commit();
    let prod = f.other("prod");
    f.host.start(&prod, StartOptions::default()).await.unwrap();
    let host = host_on(&f.store, &f.engine).with_start_check(Arc::new(|revision| {
        if revision.number() == 1 {
            Err("not this one".into())
        } else {
            Ok(())
        }
    }));
    let before = f.engine.calls().len();
    let err = host
        .start(
            &f.dev,
            StartOptions {
                one_at_a_time: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(
        err,
        Error::Invalid {
            message: "not this one".into()
        }
    );
    assert_eq!(f.engine.calls().len(), before, "prod still runs");
    assert!(
        f.store.instances_of(&f.env()).unwrap().is_empty(),
        "no instance was made"
    );
}

#[tokio::test]
async fn stop_instance_stops_only_that_one() {
    let f = fixture();
    f.commit();
    let prod = f.other("prod");
    let dev = f.start().await.unwrap().status;
    f.host.start(&prod, StartOptions::default()).await.unwrap();
    f.host.stop_instance(&dev.id).await.unwrap();
    assert_eq!(
        f.engine.projects().into_iter().collect::<Vec<_>>(),
        ["local_prod_r1"]
    );
    assert!(!f.host.is_running(&dev.id).await.unwrap());
}

#[tokio::test]
async fn down_stops_or_removes_and_drops_an_idle_mesh() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join(DB_FILE)).unwrap());
    let ws = store.create_workspace("mesh", true).unwrap();
    let env = store
        .create_environment(&ws.id, "dev", draft_of(baseline_selection()))
        .unwrap();
    store.commit_draft(&env.id).unwrap();
    let engine = FakeEngine::new();
    engine.add_network("trestle-mesh-mesh");
    let host = host_on(&store, &engine);
    let started = host
        .start(&env.id.0, StartOptions::default())
        .await
        .unwrap()
        .status;

    let ids = vec![started.id.clone()];
    let report = host
        .down(
            &ids,
            DownOptions {
                volumes: false,
                remove: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(report.stopped, ["mesh_dev_r1"]);
    assert!(report.removed.is_empty());
    assert_eq!(report.networks, ["trestle-mesh-mesh"]);
    // Stopped already: nothing to stop again.
    assert_eq!(
        host.down(
            &ids,
            DownOptions {
                volumes: false,
                remove: false
            }
        )
        .await
        .unwrap(),
        DownReport::default()
    );

    let report = host
        .down(
            &ids,
            DownOptions {
                volumes: true,
                remove: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(report.removed, ["mesh_dev_r1"]);
    assert!(store.instances_of(&env.id).unwrap().is_empty());
}

#[tokio::test]
async fn summaries_ask_the_engine_once() {
    let f = fixture();
    f.commit();
    let prod = f.other("prod");
    f.engine
        .script("local_dev_r1", [("postgres", Health::Healthy)]);
    f.start().await.unwrap();
    f.host.start(&prod, StartOptions::default()).await.unwrap();
    f.host.stop_environment(&prod).await.unwrap();
    let rows = f
        .host
        .instance_summaries(&ids_of(f.store.instances().unwrap()))
        .await
        .unwrap();
    let shown: Vec<(&str, &str, BTreeMap<String, u32>)> = rows
        .iter()
        .map(|r| {
            (
                r.environment.as_str(),
                r.desired.as_str(),
                r.containers.clone(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            (
                "dev",
                "running",
                BTreeMap::from([("running".to_owned(), 1)])
            ),
            ("prod", "stopped", BTreeMap::new()),
        ]
    );
}

#[tokio::test]
async fn changes_follow_every_instance_s_containers() {
    let f = fixture();
    f.commit();
    f.engine
        .script("local_dev_r1", [("postgres", Health::Healthy)]);
    f.start().await.unwrap();

    let mut changes = Box::pin(f.host.changes().await.unwrap());
    // Not an instance project: ignored.
    f.engine.adopt("someone-else");
    f.engine
        .set_health("someone-else", "app", Health::Unhealthy);
    f.engine
        .set_health("local_dev_r1", "postgres", Health::Unhealthy);
    let change = tokio::time::timeout(Duration::from_secs(5), changes.next())
        .await
        .expect("a change within 5 s")
        .expect("the stream is open");
    assert_eq!(
        change,
        InstanceChange {
            project: "local_dev_r1".into(),
            workspace: "local".into(),
            service: "postgres".into(),
            action: "health:unhealthy".into(),
        }
    );
}

#[tokio::test]
async fn reconcile_adopts_what_runs_and_stops_what_is_gone() {
    let f = fixture();
    f.commit();
    let prod = f.other("prod");
    // dev runs (another front end started it); prod was wanted running, but its project is
    // gone (the daemon restarted).
    let dev = f.start().await.unwrap().status;
    let gone = f
        .host
        .start(&prod, StartOptions::default())
        .await
        .unwrap()
        .status;

    let after = FakeEngine::new();
    after.adopt("local_dev_r1");
    after.adopt("local_old_r9");
    let relaunched = host_on(&f.store, &after);
    let report = relaunched.reconcile().await.unwrap();
    assert_eq!(
        report.adopted,
        vec![InstanceLabel {
            id: dev.id.clone(),
            label: "local/dev #1".into()
        }]
    );
    assert_eq!(
        report.stale,
        vec![InstanceLabel {
            id: gone.id.clone(),
            label: "local/prod #1".into()
        }]
    );
    assert_eq!(report.orphans, ["local_old_r9"]);
    assert!(!report.is_quiet());
    assert!(relaunched.is_running(&dev.id).await.unwrap());
    let run = relaunched.workspace_run(&f.workspace).await.unwrap();
    let prod_run = run.environments.iter().find(|e| e.name == "prod").unwrap();
    assert_eq!(prod_run.instances[0].desired, "stopped");
}

#[test]
fn a_log_line_names_its_service() {
    let entry = LogEntry::from(parse_log_line(
        "unity-catalog-1  | 2026-11-02T19:55:16.807260250Z ready",
    ));
    assert_eq!(entry.service, "unity-catalog");
    assert_eq!(entry.container, "unity-catalog-1");
    assert_eq!(entry.text, "ready");
    assert!(entry.timestamp.is_some());
    // Not compose's `<service>-<n>`: the whole name.
    assert_eq!(
        LogEntry::from(parse_log_line("gateway | up")).service,
        "gateway"
    );
}

#[tokio::test]
async fn logs_come_from_the_instance_s_project_once_it_ran() {
    let f = fixture();
    f.commit();
    let instance = f.store.create_instance(&f.env(), 1).unwrap();
    let opts = LogOptions {
        follow: false,
        tail: Some(100),
        services: Vec::new(),
    };
    assert!(f.host.logs(&instance.id.0, opts.clone()).await.is_err());

    f.engine
        .script("local_dev_r1", [("postgres", Health::Healthy)]);
    let started = f.start().await.unwrap().status;
    assert_eq!(started.id, instance.id.0);
    let lines: Vec<LogEntry> = f
        .host
        .logs(&started.id, opts.clone())
        .await
        .unwrap()
        .map(|l| l.unwrap())
        .collect()
        .await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0].service, "postgres");
    let health = f.host.health(&started.id).await.unwrap();
    assert_eq!(health["postgres"], Health::Healthy);
}

#[test]
fn the_runner_s_futures_are_send() {
    fn send<T: Send>(_: T) {}
    let f = fixture();
    send(f.host.start(&f.dev, StartOptions::default()));
    send(f.host.stop_environment(&f.dev));
    send(f.host.down(
        &[],
        DownOptions {
            volumes: false,
            remove: false,
        },
    ));
    send(f.host.changes());
    send(f.host.reconcile());
    send(f.host.workspace_run(&f.workspace));
    send(f.host.function_roots("i"));
}

// ---- minted secrets and keyrings ------------------------------------------------------

#[tokio::test]
async fn mlflow_gets_a_minted_passphrase_kept_across_restarts() {
    let f = fixture();
    f.commit_with(|s| add_module(s, "mlflow"));
    let started = f.start().await.unwrap();
    assert!(
        started
            .notes
            .iter()
            .any(|n| n == "minted MLFLOW_CRYPTO_KEK_PASSPHRASE for local/dev"),
        "{:?}",
        started.notes
    );
    let (_, env) = last_up(&f.engine);
    let passphrase = env
        .get(secrets::MLFLOW_PASSPHRASE_VAR)
        .expect("the passphrase in the launch env")
        .clone();
    assert_eq!(passphrase.len(), 44, "32 bytes, base64");
    assert_ne!(passphrase, secrets::LEGACY_MLFLOW_PASSPHRASE);
    assert_eq!(
        f.keychain.values.lock().unwrap().get(&secrets::secret_key(
            &f.env(),
            secrets::MLFLOW_PASSPHRASE_VAR
        )),
        Some(&passphrase)
    );
    assert!(matches!(
        f.store.local_vars(&f.env()).unwrap().get(secrets::MLFLOW_PASSPHRASE_VAR),
        Some(VarValue::Secret(r)) if r.provider == "keychain"
    ));
    f.host.stop_environment(&f.dev).await.unwrap();
    let again = f.start().await.unwrap();
    assert!(again.notes.is_empty(), "{:?}", again.notes);
    assert_eq!(
        last_up(&f.engine).1.get(secrets::MLFLOW_PASSPHRASE_VAR),
        Some(&passphrase)
    );
}

/// An environment whose MLflow ran on an older trestle, under the passphrase its template
/// hard-coded (a tree with that env file, and no variable), keeps it. Once rotated, a start
/// mints a random one.
#[tokio::test]
async fn an_mlflow_that_ran_under_the_legacy_passphrase_keeps_it_until_rotated() {
    let f = fixture();
    f.commit_with(|s| add_module(s, "mlflow"));
    f.start().await.unwrap();
    f.host.stop_environment(&f.dev).await.unwrap();
    let unset = || {
        f.store
            .modify_vars(&VarScope::Local(f.env()), |vars| {
                vars.remove(secrets::MLFLOW_PASSPHRASE_VAR);
                Ok::<_, Error>(())
            })
            .unwrap();
        f.keychain.values.lock().unwrap().clear();
    };
    unset();
    let (dir, _) = last_up(&f.engine);
    let file = dir.join(secrets::LEGACY_MLFLOW_ENV_FILE);
    let rendered = std::fs::read_to_string(&file).expect("MLflow's env file");
    assert!(
        !rendered.contains(secrets::MLFLOW_PASSPHRASE_VAR),
        "{rendered}"
    );
    std::fs::write(
        &file,
        format!(
            "{rendered}MLFLOW_CRYPTO_KEK_PASSPHRASE=${{mlflow_mlflow_env_MLFLOW_CRYPTO_KEK_PASSPHRASE}}\n"
        ),
    )
    .unwrap();
    f.start().await.unwrap();
    let passphrase = |f: &Fixture| {
        last_up(&f.engine)
            .1
            .get(secrets::MLFLOW_PASSPHRASE_VAR)
            .cloned()
            .unwrap()
    };
    assert_eq!(passphrase(&f), secrets::LEGACY_MLFLOW_PASSPHRASE);
    // Rotated: the start rendered the tree again, without it.
    f.host.stop_environment(&f.dev).await.unwrap();
    unset();
    f.start().await.unwrap();
    assert_ne!(passphrase(&f), secrets::LEGACY_MLFLOW_PASSPHRASE);
}

#[tokio::test]
async fn without_a_keychain_a_minted_secret_does_not_start() {
    let f = fixture();
    f.commit_with(|s| add_module(s, "mlflow"));
    let host = host_on(&f.store, &f.engine);
    let err = host
        .start(&f.dev, StartOptions::default())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains(secrets::MLFLOW_PASSPHRASE_VAR),
        "{err}"
    );
    assert_eq!(ups(&f.engine), 0);
}

/// A new environment's local unity-catalog-rs seals through the secret server: a start makes
/// it a keyring in the keychain, which the container never sees, and keeps it.
#[tokio::test]
async fn a_local_unity_catalog_rs_gets_a_keyring_from_the_keychain() {
    let f = fixture();
    f.commit_with(|s| run_unity_catalog(s, "unity-catalog-rs"));
    let var = f.keyring_var();
    let started = f.start().await.unwrap();
    assert_eq!(
        started.notes,
        ["made a keyring for unity-catalog-rs/server-kek on local/dev"]
    );
    let (dir, env) = last_up(&f.engine);
    assert!(!env.contains_key(UC_KEK_VAR), "{:?}", env.keys());
    let ring = Keyring::from_json(&env[&var]).unwrap();
    assert_eq!(ring.summary().versions, [1]);
    assert_eq!(f.keychain_len(), 1);
    let json = f
        .keychain
        .values
        .lock()
        .unwrap()
        .values()
        .next()
        .unwrap()
        .clone();
    // The environment's vars hold the reference, where `trestle key` reads it; this
    // machine's local vars and the instance's files hold nothing of it.
    assert!(matches!(
        f.store.environment(&f.env()).unwrap().vars.get(&var),
        Some(VarValue::Secret(r)) if r.provider == "keychain"
    ));
    assert!(f.store.local_vars(&f.env()).unwrap().get(&var).is_none());
    let mut files = files_under(&dir);
    files.push(f.store.path().to_owned());
    for file in files {
        let bytes = std::fs::read(&file).unwrap();
        assert!(
            !bytes.windows(json.len()).any(|w| w == json.as_bytes()),
            "the keyring is in {}",
            file.display()
        );
    }
    // A restart keeps the keyring.
    f.host.stop_environment(&f.dev).await.unwrap();
    f.start().await.unwrap();
    assert_eq!(
        Keyring::from_json(&last_up(&f.engine).1[&var]).unwrap(),
        ring
    );
    assert_eq!(f.keychain_len(), 1);
}

/// An environment whose server sealed under `UC_SERVER_KEK` gets that key as its keyring's
/// version 1, aliased `kek-1`, so what it sealed still opens. The old key stays: it is
/// version 1's other copy.
#[tokio::test]
async fn the_key_an_environment_sealed_under_is_imported_once() {
    for scope in ["local", "environment"] {
        let f = fixture();
        f.commit_with(|s| run_unity_catalog(s, "unity-catalog-rs"));
        let var = f.keyring_var();
        let scope = match scope {
            "local" => VarScope::Local(f.env()),
            _ => VarScope::Environment(f.env()),
        };
        f.set_keychain_var(scope.clone(), UC_KEK_VAR, OLD_KEK);
        let started = f.start().await.unwrap();
        assert!(
            started.notes[0].starts_with("imported `UC_SERVER_KEK` as server-kek@v1 (alias kek-1)"),
            "{:?}",
            started.notes
        );
        let expected = Keyring::import(OLD_KEK, Some("kek-1")).unwrap();
        assert_eq!(
            Keyring::from_json(&last_up(&f.engine).1[&var]).unwrap(),
            expected
        );
        assert_eq!(f.keychain_len(), 2);
        // Once imported, the keyring is what a start uses, whatever the old key becomes.
        f.host.stop_environment(&f.dev).await.unwrap();
        f.store
            .modify_vars(&scope, |vars| {
                vars.remove(UC_KEK_VAR);
                Ok::<_, Error>(())
            })
            .unwrap();
        f.start().await.unwrap();
        assert_eq!(
            Keyring::from_json(&last_up(&f.engine).1[&var]).unwrap(),
            expected
        );
    }
}

/// With an earlier instance that sealed under the key, and neither a keyring nor the old
/// key, a new keyring would leave what it sealed unreadable: the start refuses.
#[tokio::test]
async fn a_lost_key_is_not_replaced_by_a_new_keyring() {
    let f = fixture();
    f.commit_with(|s| run_unity_catalog(s, "unity-catalog-rs"));
    let var = f.keyring_var();
    f.start().await.unwrap();
    f.host.stop_environment(&f.dev).await.unwrap();
    f.store
        .modify_vars(&VarScope::Environment(f.env()), |vars| {
            vars.remove(&var);
            Ok::<_, Error>(())
        })
        .unwrap();
    f.keychain.values.lock().unwrap().clear();
    let before = ups(&f.engine);
    let err = f.start().await.unwrap_err().to_string();
    assert!(err.contains("unity-catalog-rs/server-kek"), "{err}");
    assert!(err.contains("`UC_SERVER_KEK`"), "{err}");
    assert!(
        err.contains(
            "`trestle key import local/dev unity-catalog-rs/server-kek --from UC_SERVER_KEK \
             --alias kek-1`"
        ),
        "{err}"
    );
    assert!(
        err.contains("`trestle key rotate local/dev unity-catalog-rs/server-kek`"),
        "{err}"
    );
    assert_eq!(f.keychain_len(), 0);
    assert_eq!(ups(&f.engine), before);
}

/// Instances of revisions that seal under no key sealed nothing: switching an environment
/// that ran the OSS server to unity-catalog-rs makes it a keyring.
#[tokio::test]
async fn switching_to_unity_catalog_rs_makes_a_keyring() {
    let f = fixture();
    f.commit();
    f.start().await.unwrap();
    f.host.stop_environment(&f.dev).await.unwrap();
    f.commit_with(|s| run_unity_catalog(s, "unity-catalog-rs"));
    let var = f.keyring_var();
    f.start().await.unwrap();
    assert_eq!(
        Keyring::from_json(&last_up(&f.engine).1[&var])
            .unwrap()
            .summary()
            .versions,
        [1]
    );
}

/// On a team's store no keyring is written: the environment's vars reach every colleague,
/// whose keychain would hold a different one (trestle#471).
#[test]
fn a_team_s_store_gets_no_keyring() {
    let f = fixture();
    let key = SealingKey {
        name: "unity-catalog-rs/server-kek".into(),
        var: "TRESTLE_KEYRING_X".into(),
        import: None,
    };
    let providers = SecretProviders::new().with(MemoryProvider(f.keychain.clone()));
    let err = secrets::ensure_keyrings(
        &f.store,
        &f.env(),
        f.keychain.as_ref(),
        &providers,
        &[key],
        true,
        |_| false,
    )
    .unwrap_err();
    assert!(err.to_string().contains("trestle/issues/471"), "{err}");
    assert_eq!(f.keychain_len(), 0);
    let vars = f.store.environment(&f.env()).unwrap().vars;
    assert!(vars.get("TRESTLE_KEYRING_X").is_none());
}

#[tokio::test]
async fn without_a_keychain_a_local_unity_catalog_rs_does_not_start() {
    let f = fixture();
    f.commit_with(|s| run_unity_catalog(s, "unity-catalog-rs"));
    let var = f.keyring_var();
    let host = host_on(&f.store, &f.engine);
    let err = host
        .start(&f.dev, StartOptions::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains(&var), "{err}");
    assert_eq!(ups(&f.engine), 0);
}

#[tokio::test]
async fn the_oss_server_needs_no_key() {
    let f = fixture();
    f.commit();
    f.start().await.unwrap();
    assert!(!last_up(&f.engine).1.contains_key(UC_KEK_VAR));
    assert_eq!(f.keychain_len(), 0);
}

/// A required secret nothing sets fails the start before Compose runs, by name; the missing
/// secrets list it beforehand, and neither minted nor source-provided ones.
#[tokio::test]
async fn the_secrets_a_start_would_miss_are_listed_before_it() {
    let f = fixture();
    f.commit_with(|s| {
        add_module(s, "mlflow");
        s.knob_overrides
            .entry(ModuleId("mlflow".into()))
            .or_default()
            .insert("upstream".into(), "databricks".into());
    });
    let needs = f.host.missing_secrets(&f.dev).unwrap();
    let names = |v: &[SecretNeed]| v.iter().map(|n| n.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(&needs.required), ["DATABRICKS_HOST"]);
    assert!(needs.required[0].help.is_some());
    let all = [names(&needs.required), names(&needs.optional)].concat();
    assert!(
        !all.iter().any(|n| n == secrets::MLFLOW_PASSPHRASE_VAR),
        "{all:?}"
    );
    assert!(
        !all.iter()
            .any(|n| n == crate::databricks::METADATA_SERVICE_URL_VAR),
        "{all:?}"
    );
    let err = f.start().await.unwrap_err();
    assert!(
        matches!(&err, Error::MissingSecrets { names } if names.iter().any(|n| n == "DATABRICKS_HOST")),
        "{err:?}"
    );
    assert_eq!(ups(&f.engine), 0);

    f.set_literal(
        crate::databricks::HOST_VAR,
        "https://dbc-1.cloud.databricks.com",
    );
    assert!(f.host.missing_secrets(&f.dev).unwrap().required.is_empty());
    // A local var counts as set too.
    let optional = needs.optional[0].name.clone();
    f.store
        .modify_vars(&VarScope::Local(f.env()), |vars| {
            vars.set(&optional, VarValue::Literal("k".into()));
            Ok::<_, Error>(())
        })
        .unwrap();
    let needs = f.host.missing_secrets(&f.dev).unwrap();
    assert!(
        needs.optional.iter().all(|n| n.name != optional),
        "{needs:?}"
    );
}

// ---- Databricks token endpoints --------------------------------------------------------

#[cfg(feature = "token-endpoint")]
mod token_endpoints {
    use super::*;
    use crate::databricks::{HOST_VAR, METADATA_SERVICE_URL_VAR, PROFILE_VAR};
    use crate::testing::FakeCli;
    use crate::token_endpoint::{Reach, SOURCE, TokenEndpoints};

    fn with_endpoints(f: Fixture, cli: FakeCli) -> (Fixture, TokenEndpoints) {
        let endpoints = TokenEndpoints::with_reach(Arc::new(cli), Reach::loopback());
        let host = f.host.with_token_endpoints(endpoints.clone());
        (Fixture { host, ..f }, endpoints)
    }

    #[tokio::test]
    async fn a_databricks_profile_gets_a_token_endpoint_for_the_launch_only() {
        let cli = FakeCli::new();
        cli.token("work", "dapi-secret", "2026-11-18T18:00:26+01:00");
        let (f, endpoints) = with_endpoints(fixture(), cli);
        f.set_literal(PROFILE_VAR, "work");
        f.set_literal(HOST_VAR, "https://dbc-1.cloud.databricks.com");
        f.commit_with(|s| {
            add_module(s, "mlflow");
            s.knob_overrides
                .entry(ModuleId("mlflow".into()))
                .or_default()
                .insert("upstream".into(), "databricks".into());
        });
        let started = f.start().await.unwrap().status;
        assert_eq!(started.models_problem, None);
        let (_, env) = last_up(&f.engine);
        let url = env
            .get(METADATA_SERVICE_URL_VAR)
            .expect("the endpoint's URL in the launch env")
            .clone();
        assert!(url.starts_with("http://host.docker.internal:"), "{url}");
        assert!(endpoints.serves(&started.id));
        // The URL's secret path is nowhere on disk; the binding holds the profile only.
        let path = url.rsplit('/').next().unwrap();
        for file in files_under(f.store.path().parent().unwrap()) {
            let bytes = std::fs::read(&file).unwrap();
            assert!(
                !bytes.windows(path.len()).any(|w| w == path.as_bytes()),
                "the endpoint's path is in {}",
                file.display()
            );
        }
        let bound = |f: &Fixture| {
            f.store
                .instance(&InstanceId(started.id.clone()))
                .unwrap()
                .sources
                .iter()
                .any(|b| b.name == SOURCE)
        };
        assert!(bound(&f));
        // Stopped, the URL stops answering and the binding goes.
        f.host.stop_environment(&f.dev).await.unwrap();
        assert!(!endpoints.serves(&started.id));
        assert!(!bound(&f));
    }

    #[tokio::test]
    async fn without_a_profile_there_is_no_endpoint() {
        let (f, endpoints) = with_endpoints(fixture(), FakeCli::new());
        f.commit_with(|s| add_module(s, "mlflow"));
        f.start().await.unwrap();
        assert!(!last_up(&f.engine).1.contains_key(METADATA_SERVICE_URL_VAR));
        assert!(endpoints.instances().is_empty());
        f.host.prune_endpoints().await.unwrap();
    }
}

// ---- Neon ------------------------------------------------------------------------------

/// The fixture's `dev` on the neon-hybrid scenario (its functions on Neon, its Postgres and
/// storage the branch's, without its platform features), on a host binding through a fake Neon CLI whose project `p` runs
/// the release's functions on `main`.
fn neon_fixture() -> (Fixture, Arc<FakeNeon>) {
    let f = fixture();
    let fake = Arc::new(FakeNeon::new("p"));
    for slug in ["unitycatalog", "headwaters", "authz"] {
        fake.deploy_function("main", slug);
    }
    let scenario = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/scenarios/neon-hybrid");
    let mut draft = read_env_dir(&scenario).unwrap();
    // Without the branch's Neon Auth in front: a branch made from `main` has none.
    draft.manifest.selection.platform = Default::default();
    f.store.update_draft(&f.env(), &draft).unwrap();
    f.store.commit_draft(&f.env()).unwrap();
    let host = f.host.with_neon(
        fake.clone(),
        f.keychain.clone(),
        ProjectDefaults {
            env_var: None,
            fallback: Some("p".into()),
        },
    );
    (Fixture { host, ..f }, fake)
}

fn main_branch() -> NeonTarget {
    NeonTarget {
        project: None,
        branch: BranchChoice::Existing {
            branch: "main".into(),
        },
    }
}

#[tokio::test]
async fn a_revision_on_neon_refuses_to_start_unbound() {
    let (f, _) = neon_fixture();
    let needs = f.host.neon_needs(&f.dev).unwrap();
    assert!(needs.needed);
    // By their modules' service keys: the PDP's module, the API Unity Catalog serves.
    assert_eq!(needs.functions, ["headwaters", "olai-pdp", "unity-catalog"]);
    assert!(matches!(
        f.start().await,
        Err(Error::NeedsBranch { env, needs }) if env == "dev" && needs.contains("unity-catalog")
    ));
    assert_eq!(ups(&f.engine), 0);
}

#[tokio::test]
async fn a_local_revision_needs_no_branch() {
    let f = fixture();
    f.commit();
    assert!(!f.host.neon_needs(&f.dev).unwrap().needed);
    let started = f.start().await.unwrap().status;
    assert_eq!(started.branch, None);
}

#[tokio::test]
async fn start_on_a_branch_binds_it_and_its_functions() {
    let (f, _) = neon_fixture();
    let target = main_branch();
    let started = f
        .host
        .start(
            &f.dev,
            StartOptions {
                bind: Some(target.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        started
            .notes
            .iter()
            .any(|n| n.starts_with("bound to Neon branch `main`")),
        "{:?}",
        started.notes
    );
    let status = started.status;
    let branch = status.branch.clone().unwrap();
    assert_eq!(branch.name, "main");
    // Its functions by their service keys (in slug order).
    assert_eq!(
        branch.functions,
        ["olai-pdp", "headwaters", "unity-catalog"]
    );
    // Nothing of the functions runs locally.
    let (dir, env) = last_up(&f.engine);
    let compose = std::fs::read_to_string(dir.join("compose.yaml")).unwrap();
    assert!(!compose.contains("unitycatalog:"), "{compose}");
    assert!(env.contains_key("PGHOST"), "the branch's Postgres");
    let roots = f.host.function_roots(&status.id).await.unwrap();
    let keys: Vec<&str> = roots.iter().map(|r| r.key.as_str()).collect();
    assert_eq!(keys, ["headwaters", "olai-pdp", "unity-catalog"]);
    assert_eq!(bound_branch(&f.store, &f.dev).unwrap().branch_name, "main");

    // It stays bound: the next start needs no branch.
    f.host.stop_environment(&f.dev).await.unwrap();
    let again = f.start().await.unwrap().status;
    assert_eq!(again.id, status.id);
    assert_eq!(again.branch.map(|b| b.name).as_deref(), Some("main"));
    // Unbinding a stopped instance drops it.
    f.host.stop_environment(&f.dev).await.unwrap();
    f.host.unbind(&status.id).await.unwrap();
    assert!(matches!(f.start().await, Err(Error::NeedsBranch { .. })));
}

#[tokio::test]
async fn start_on_a_new_branch_makes_one_trestle_owns_for_as_long_as_asked() {
    let (f, fake) = neon_fixture();
    let started = f
        .host
        .start(
            &f.dev,
            StartOptions {
                bind: Some(NeonTarget {
                    project: None,
                    branch: BranchChoice::New { ttl_hours: Some(2) },
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .status;
    assert_eq!(started.branch.unwrap().name, "local-dev-r1");
    let branches = olai_stack_runtime::neon::NeonControl::branches(fake.as_ref(), "p")
        .await
        .unwrap();
    let made = branches
        .iter()
        .find(|b| b.name == "local-dev-r1")
        .expect("a branch for the instance");
    assert!(made.is_owned());
    assert!(made.expires_at.is_some());
}

#[tokio::test]
async fn a_branch_is_released_only_once_nothing_runs_on_it() {
    let (f, _) = neon_fixture();
    let target = main_branch();
    let started = f
        .host
        .start(
            &f.dev,
            StartOptions {
                bind: Some(target.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .status;
    let branch = started.branch.unwrap().id;
    let err = f
        .host
        .release_neon_branch(&f.workspace, &branch)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("stop it first"), "{err}");
    f.host.stop_environment(&f.dev).await.unwrap();
    f.host
        .release_neon_branch(&f.workspace, &branch)
        .await
        .unwrap();
    assert!(bound_branch(&f.store, &f.dev).is_none());
}

#[tokio::test]
async fn removing_an_instance_revokes_its_branch_credentials() {
    let (f, fake) = neon_fixture();
    let target = main_branch();
    let started = f
        .host
        .start(
            &f.dev,
            StartOptions {
                bind: Some(target.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .status;
    let neon_secrets = |f: &Fixture| {
        f.keychain
            .values
            .lock()
            .unwrap()
            .keys()
            .filter(|k| k.starts_with("neon/"))
            .count()
    };
    assert_eq!(neon_secrets(&f), 1, "the storage credential's secret");
    let report = f
        .host
        .down(
            &[started.id],
            DownOptions {
                volumes: false,
                remove: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(report.removed, ["local_dev_r1"]);
    assert_eq!(neon_secrets(&f), 0);
    assert!(
        fake.calls()
            .iter()
            .any(|c| format!("{c:?}").contains("Revoke")),
        "{:?}",
        fake.calls()
    );
}

/// An instance that never ran sealed nothing: a front end may make one before the start
/// (to bind it to a branch, say), and the key still gets a keyring.
#[tokio::test]
async fn an_instance_that_never_ran_sealed_nothing() {
    let f = fixture();
    f.commit_with(|s| run_unity_catalog(s, "unity-catalog-rs"));
    f.store.create_instance(&f.env(), 1).unwrap();
    let started = f.start().await.unwrap();
    assert_eq!(
        started.notes,
        ["made a keyring for unity-catalog-rs/server-kek on local/dev"]
    );
}
