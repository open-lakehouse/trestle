use std::sync::Arc;

use olai_stack_runtime::FakeEngine;
use olai_stack_runtime::neon::{FakeNeon, NeonCall};
use olai_stack_state::{DB_FILE, Draft, SecretRef, VarScope};
use olai_stack_topology::{PlanCtx, Selection, baseline_selection};

use super::*;
use crate::neon::ProjectDefaults;
use crate::neon::gateway::GatewayProblem;
use crate::neon::gateway::ModelsApi;
use crate::run::StartOptions;
use crate::testing::{self, FakeCli, MemoryProvider, MemorySecrets};

struct Fixture {
    _dir: tempfile::TempDir,
    store: Arc<Store>,
    host: Host,
    keychain: Arc<MemorySecrets>,
    dev: String,
}

/// Workspace `local` with `dev` on the baseline plus `modules`, committed as revision 1, on a
/// fake engine and a machine with only the Databricks CLI `cli`.
fn fixture_with(modules: &[&str], cli: FakeCli) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join(DB_FILE)).unwrap());
    let ws = store.create_workspace("local", false).unwrap();
    let mut selection = baseline_selection();
    for m in modules {
        selection.modules.push(ModuleId((*m).to_owned()));
    }
    let env = store
        .create_environment(
            &ws.id,
            "dev",
            Draft::new(EnvManifest::new(selection, PlanCtx::default())),
        )
        .unwrap();
    store.commit_draft(&env.id).unwrap();
    let keychain = Arc::new(MemorySecrets::default());
    let host = Host::builder(Arc::clone(&store), Arc::new(FakeEngine::new()))
        .system(Arc::new(cli))
        .without_port_probe()
        .secrets(
            keychain.clone(),
            olai_stack_runtime::SecretProviders::new().with(MemoryProvider(keychain.clone())),
        )
        .build();
    Fixture {
        _dir: dir,
        store,
        host,
        keychain,
        dev: env.id.0,
    }
}

fn fixture(modules: &[&str]) -> Fixture {
    fixture_with(modules, FakeCli::new())
}

impl Fixture {
    fn env(&self) -> EnvironmentId {
        EnvironmentId(self.dev.clone())
    }

    fn environment(&self) -> olai_stack_state::Environment {
        self.store.environment(&self.env()).unwrap()
    }

    /// Edit the draft's selection.
    fn edit(&self, edit: impl FnOnce(&mut Selection)) {
        let mut draft = self.environment().draft;
        edit(&mut draft.manifest.selection);
        self.store.update_draft(&self.env(), &draft).unwrap();
    }

    /// Edit the draft's selection, then commit it.
    fn commit_with(&self, edit: impl FnOnce(&mut Selection)) {
        self.edit(edit);
        self.store.commit_draft(&self.env()).unwrap();
    }

    fn head_knob(&self, module: &str) -> Option<String> {
        let env = self.environment();
        let head = self.store.revision(&env.id, env.head.unwrap()).unwrap();
        knob(head.manifest(), module)
    }

    fn head_number(&self) -> u32 {
        self.environment().head.unwrap()
    }

    /// The head revision's literal `name`.
    fn head_var(&self, name: &str) -> Option<String> {
        let env = self.environment();
        literal(
            self.store
                .revision(&env.id, env.head.unwrap())
                .unwrap()
                .vars(),
            name,
        )
    }

    /// The draft's literal `name`.
    fn draft_var(&self, name: &str) -> Option<String> {
        literal(&self.environment().draft.vars, name)
    }

    /// Set `name` to the literal `value` in the environment's own vars, as an older trestle
    /// wrote the choice.
    fn set_env_literal(&self, name: &str, value: &str) {
        self.store
            .modify_vars(&VarScope::Environment(self.env()), |vars| {
                vars.set(name, VarValue::Literal(value.into()));
                Ok::<_, Error>(())
            })
            .unwrap();
    }

    fn set(&self, choice: &ModelsChoice, on_branch: bool) -> Result<ModelsApplied> {
        set(&self.store, &self.dev, choice, on_branch)
    }

    fn info(&self) -> ModelsInfo {
        self.host.models(&self.dev).unwrap()
    }
}

fn set_knob_in(selection: &mut Selection, module: &str, key: &str, value: &str) {
    selection
        .knob_overrides
        .entry(ModuleId(module.to_owned()))
        .or_default()
        .insert(key.to_owned(), value.to_owned());
}

/// Swap MLflow for Omnigent, as a user would.
fn omnigent_without_mlflow(selection: &mut Selection) {
    selection.modules.retain(|m| m.0 != MLFLOW);
    selection.modules.push(ModuleId(OMNIGENT.to_owned()));
    set_knob_in(selection, OMNIGENT, UPSTREAM_KNOB, "keys");
}

fn profile() -> ModelsChoice {
    ModelsChoice::DatabricksProfile {
        profile: "work".into(),
        host: "https://dbc-1.cloud.databricks.com/".into(),
    }
}

// ---- The choice ------------------------------------------------------------------------

#[test]
fn a_profile_writes_two_literals_and_commits_mlflow_s_upstream() {
    let f = fixture(&["mlflow"]);
    let before = f.info();
    assert_eq!(before.choice, ModelsChoice::Keys);
    assert!(!before.chosen);
    assert!(before.wants_models);

    let applied = f.set(&profile(), false).unwrap();
    assert_eq!(applied.committed.as_ref().map(|r| r.number), Some(2));
    assert!(!applied.needs_commit);
    assert_eq!(f.head_knob(MLFLOW).as_deref(), Some("databricks"));
    let head = f.store.revision(&f.env(), 2).unwrap();
    assert_eq!(head.message(), Some("Models: Databricks profile work"));

    // The literals are the revision's, beside the knob; the environment's own vars stay empty.
    assert_eq!(f.head_var(PROFILE_VAR).as_deref(), Some("work"));
    assert_eq!(
        f.head_var(HOST_VAR).as_deref(),
        Some("https://dbc-1.cloud.databricks.com")
    );
    assert!(f.environment().vars.is_empty());
    let after = f.info();
    assert!(after.chosen);
    assert_eq!(
        after.choice,
        ModelsChoice::DatabricksProfile {
            profile: "work".into(),
            host: "https://dbc-1.cloud.databricks.com".into()
        }
    );
    assert_eq!(
        after.applied,
        Some(UpstreamKnob {
            module: MLFLOW.into(),
            value: "databricks".into()
        })
    );
    // Choosing it again changes nothing.
    assert_eq!(f.set(&profile(), false).unwrap().committed, None);
}

#[test]
fn without_mlflow_omnigent_takes_the_upstream() {
    let f = fixture(&["mlflow"]);
    f.commit_with(omnigent_without_mlflow);
    let applied = f.set(&profile(), false).unwrap();
    assert!(applied.committed.is_some());
    assert_eq!(f.head_knob(OMNIGENT).as_deref(), Some("databricks"));
}

#[test]
fn a_draft_with_other_changes_is_left_to_commit() {
    let f = fixture(&["mlflow"]);
    f.edit(|s| s.modules.push(ModuleId("jaeger".into())));
    let applied = f.set(&profile(), false).unwrap();
    assert_eq!(applied.committed, None);
    assert!(applied.needs_commit);
    // The draft has the knob; the head doesn't yet.
    assert_eq!(
        knob(&f.environment().draft.manifest, MLFLOW).as_deref(),
        Some("databricks")
    );
    assert_eq!(f.head_knob(MLFLOW), None);
}

#[test]
fn keys_drop_the_profile_and_set_the_knob_explicitly() {
    let f = fixture(&["mlflow"]);
    f.set(&profile(), false).unwrap();
    let applied = f.set(&ModelsChoice::Keys, false).unwrap();
    assert!(applied.committed.is_some());
    assert_eq!(f.head_knob(MLFLOW).as_deref(), Some("keys"));
    assert_eq!(f.head_var(PROFILE_VAR), None);
    assert_eq!(f.head_var(HOST_VAR), None);
    let info = f.info();
    assert_eq!(info.choice, ModelsChoice::Keys);
    assert!(info.chosen, "keys, chosen");
}

#[test]
fn keys_keep_a_profile_secret_set_by_hand() {
    let f = fixture(&["mlflow"]);
    let secret = VarValue::Secret(SecretRef {
        provider: "keychain".into(),
        key: "work-host".into(),
    });
    f.store
        .modify_vars(&VarScope::Environment(f.env()), |vars| {
            vars.set(HOST_VAR, secret.clone());
            Ok::<_, Error>(())
        })
        .unwrap();
    f.set(&ModelsChoice::Keys, false).unwrap();
    assert_eq!(f.environment().vars.get(HOST_VAR), Some(&secret));
}

#[test]
fn the_neon_ai_gateway_is_the_knob_alone_and_commits() {
    let f = fixture(&["mlflow"]);
    f.set(&profile(), false).unwrap();
    let applied = f.set(&ModelsChoice::NeonAiGateway, true).unwrap();
    assert_eq!(applied.committed.as_ref().map(|r| r.number), Some(3));
    assert_eq!(f.head_knob(MLFLOW).as_deref(), Some("neon"));
    let info = f.info();
    assert_eq!(info.choice, ModelsChoice::NeonAiGateway);
    assert!(info.chosen);
    // The profile's literals are gone, and no gateway variable is written: the binding
    // supplies both at start.
    assert_eq!(f.head_var(PROFILE_VAR), None);
    let env = f.environment();
    let ws = f.store.workspace_by_id(&env.workspace).unwrap();
    for vars in [&env.vars, &ws.vars] {
        assert!(
            vars.0
                .iter()
                .all(|(name, _)| !name.starts_with("NEON_AI_GATEWAY")),
            "{vars:?}"
        );
    }
    assert_eq!(
        f.host.neon_seeded_models(&f.dev).unwrap(),
        NEON_SEEDED_MODELS
    );
}

#[test]
fn without_mlflow_omnigent_takes_the_neon_upstream() {
    let f = fixture(&["mlflow"]);
    f.commit_with(|s| {
        omnigent_without_mlflow(s);
        set_knob_in(s, OMNIGENT, "model", "claude-sonnet-5-5");
    });
    let applied = f.set(&ModelsChoice::NeonAiGateway, true).unwrap();
    assert!(applied.committed.is_some());
    assert_eq!(f.head_knob(OMNIGENT).as_deref(), Some("neon"));
    assert_eq!(f.head_knob(MLFLOW), None);
    assert_eq!(
        f.host.neon_seeded_models(&f.dev).unwrap(),
        ["claude-sonnet-5-5"]
    );
}

#[test]
fn mlflow_s_models_are_the_ones_asked_of_the_neon_gateway() {
    let f = fixture(&["mlflow"]);
    f.edit(|s| {
        set_knob_in(
            s,
            MLFLOW,
            MLFLOW_MODELS_KNOB,
            "anthropic:claude-opus-5-5,openai:gpt-5-5",
        )
    });
    assert_eq!(
        f.host.neon_seeded_models(&f.dev).unwrap(),
        ["claude-opus-5-5", "gpt-5-5"]
    );
}

#[test]
fn the_neon_ai_gateway_is_refused_without_a_branch_or_models() {
    let f = fixture(&["mlflow"]);
    let refused = f.set(&ModelsChoice::NeonAiGateway, false);
    assert!(
        matches!(&refused, Err(Error::Invalid { message }) if message.contains("Neon branch")),
        "{refused:?}"
    );
    assert_eq!(f.head_knob(MLFLOW), None, "nothing written");
    let f = fixture(&[]);
    assert!(matches!(
        f.set(&ModelsChoice::NeonAiGateway, true),
        Err(Error::Invalid { message }) if message.contains("takes models")
    ));
}

#[test]
fn the_host_counts_a_target_as_a_branch() {
    let f = fixture(&["mlflow"]);
    assert!(
        f.host
            .set_models(&f.dev, &ModelsChoice::NeonAiGateway, None)
            .is_err()
    );
    let applied = f
        .host
        .set_models(&f.dev, &ModelsChoice::NeonAiGateway, Some(&main_branch()))
        .unwrap();
    assert!(applied.committed.is_some());
}

#[test]
fn model_ids_drop_the_provider() {
    assert_eq!(
        model_ids("anthropic:claude-opus-5-5, openai:gpt-5-5,,claude-x"),
        ["claude-opus-5-5", "gpt-5-5", "claude-x"]
    );
}

#[test]
fn an_environment_without_models_only_keeps_the_variables() {
    let f = fixture(&[]);
    assert!(!f.info().wants_models);
    let applied = f.set(&profile(), false).unwrap();
    // No knob: the variables alone, committed as any choice is.
    assert_eq!(applied.committed.as_ref().map(|r| r.number), Some(2));
    assert!(!applied.needs_commit);
    assert_eq!(f.head_var(PROFILE_VAR).as_deref(), Some("work"));
    assert!(knob(&f.environment().draft.manifest, MLFLOW).is_none());
}

// ---- Variables and knob move together (#569) ------------------------------------------

/// `dev` with MLflow, its head r2 on the profile `work`.
fn on_a_profile() -> Fixture {
    let f = fixture(&["mlflow"]);
    assert_eq!(
        f.set(&profile(), false).unwrap().committed.unwrap().number,
        2
    );
    f
}

/// The head's profile is still all there: knob, variables, and what a start binds.
fn assert_head_runs_the_profile(f: &Fixture, head: u32) {
    assert_eq!(f.head_number(), head);
    assert_eq!(f.head_knob(MLFLOW).as_deref(), Some("databricks"));
    assert_eq!(f.head_var(PROFILE_VAR).as_deref(), Some("work"));
    assert_eq!(
        f.head_var(HOST_VAR).as_deref(),
        Some("https://dbc-1.cloud.databricks.com")
    );
    assert!(f.host.is_set(&f.dev, HOST_VAR).unwrap(), "a start finds it");
    assert_eq!(
        f.info().applied,
        Some(UpstreamKnob {
            module: MLFLOW.into(),
            value: "databricks".into()
        })
    );
}

#[test]
fn a_switch_in_a_draft_with_other_changes_leaves_the_head_startable() {
    let f = on_a_profile();
    f.edit(|s| s.modules.push(ModuleId("jaeger".into())));
    let applied = f.set(&ModelsChoice::Keys, false).unwrap();
    assert_eq!(applied.committed, None);
    assert!(applied.needs_commit);
    // The head is as it ran; the draft has the switch, knob and variables both.
    assert_head_runs_the_profile(&f, 2);
    assert_eq!(
        knob(&f.environment().draft.manifest, MLFLOW).as_deref(),
        Some("keys")
    );
    assert_eq!(f.draft_var(PROFILE_VAR), None);
    assert_eq!(f.draft_var(HOST_VAR), None);
    assert_eq!(f.info().choice, ModelsChoice::Keys);

    // Committing the draft moves both at once.
    let r3 = f.store.commit_draft(&f.env()).unwrap();
    assert_eq!(knob(r3.manifest(), MLFLOW).as_deref(), Some("keys"));
    assert_eq!(literal(r3.vars(), PROFILE_VAR), None);
    assert_eq!(literal(r3.vars(), HOST_VAR), None);
}

#[test]
fn a_switch_in_a_clean_draft_commits_knob_and_variables_together() {
    let f = on_a_profile();
    let applied = f.set(&ModelsChoice::Keys, false).unwrap();
    let r3 = applied.committed.expect("committed");
    assert_eq!(r3.number, 3);
    assert!(!applied.needs_commit);
    assert_eq!(f.head_knob(MLFLOW).as_deref(), Some("keys"));
    assert_eq!(f.head_var(PROFILE_VAR), None);
    // Another profile is a change of variables alone, and commits too.
    let other = ModelsChoice::DatabricksProfile {
        profile: "other".into(),
        host: "https://dbc-2.cloud.databricks.com".into(),
    };
    f.set(&profile(), false).unwrap();
    let applied = f.set(&other, false).unwrap();
    assert_eq!(applied.committed.map(|r| r.number), Some(5));
    assert_eq!(f.head_knob(MLFLOW).as_deref(), Some("databricks"));
    assert_eq!(f.head_var(PROFILE_VAR).as_deref(), Some("other"));
}

#[test]
fn switching_back_in_a_dirty_draft_restores_the_head_s_choice() {
    let f = on_a_profile();
    f.edit(|s| s.modules.push(ModuleId("jaeger".into())));
    assert!(f.set(&ModelsChoice::Keys, false).unwrap().needs_commit);
    // Back to the head's choice: the head has it already, nothing to commit for it.
    let applied = f.set(&profile(), false).unwrap();
    assert_eq!(applied.committed, None);
    assert!(!applied.needs_commit);
    assert_head_runs_the_profile(&f, 2);
    let env = f.environment();
    let head = f.store.revision(&env.id, 2).unwrap();
    assert_eq!(
        &env.draft.vars,
        head.vars(),
        "the draft's variables are the head's again"
    );
    assert_eq!(
        knob(&env.draft.manifest, MLFLOW).as_deref(),
        Some("databricks")
    );
    assert_eq!(f.info().choice, profile_normalized());
}

#[test]
fn switching_back_and_forth_in_a_clean_draft_commits_each_time() {
    let f = on_a_profile();
    assert_eq!(
        f.set(&ModelsChoice::Keys, false)
            .unwrap()
            .committed
            .unwrap()
            .number,
        3
    );
    assert_eq!(
        f.set(&profile(), false).unwrap().committed.unwrap().number,
        4
    );
    assert_head_runs_the_profile(&f, 4);
    let r3 = f.store.revision(&f.env(), 3).unwrap();
    assert_eq!(knob(r3.manifest(), MLFLOW).as_deref(), Some("keys"));
    assert_eq!(literal(r3.vars(), PROFILE_VAR), None);
}

#[test]
fn an_older_trestle_s_environment_literals_stay_until_the_switch_commits() {
    // r2 runs the profile from the environment's own vars, as an older trestle wrote it.
    let f = fixture(&["mlflow"]);
    f.set_env_literal(PROFILE_VAR, "work");
    f.set_env_literal(HOST_VAR, "https://dbc-1.cloud.databricks.com");
    f.commit_with(|s| set_knob_in(s, MLFLOW, UPSTREAM_KNOB, "databricks"));
    f.edit(|s| s.modules.push(ModuleId("jaeger".into())));

    // A dirty draft: the head may still need them.
    assert!(f.set(&ModelsChoice::Keys, false).unwrap().needs_commit);
    assert_eq!(
        literal(&f.environment().vars, PROFILE_VAR).as_deref(),
        Some("work")
    );
    assert!(f.host.is_set(&f.dev, HOST_VAR).unwrap());
    assert_eq!(f.head_knob(MLFLOW).as_deref(), Some("databricks"));
    // The draft's knob decides, over the stale literals.
    assert_eq!(f.info().choice, ModelsChoice::Keys);

    // Once clean, the commit takes them: the new head carries what it needs.
    f.edit(|s| s.modules.retain(|m| m.0 != "jaeger"));
    let applied = f.set(&profile(), false).unwrap();
    assert_eq!(applied.committed.map(|r| r.number), Some(3));
    let env = f.environment();
    assert_eq!(literal(&env.vars, PROFILE_VAR), None);
    assert_eq!(literal(&env.vars, HOST_VAR), None);
    assert_head_runs_the_profile(&f, 3);
}

fn profile_normalized() -> ModelsChoice {
    ModelsChoice::DatabricksProfile {
        profile: "work".into(),
        host: "https://dbc-1.cloud.databricks.com".into(),
    }
}

#[test]
fn dotenv_values_read_as_trestle_renders_them() {
    let text =
        "# Client environment\nMLFLOW_AI_GATEWAY_URL=http://localhost:9080/ai-gateway\nX=\"y\"\n";
    assert_eq!(
        dotenv_value(text, "MLFLOW_AI_GATEWAY_URL").as_deref(),
        Some("http://localhost:9080/ai-gateway")
    );
    assert_eq!(dotenv_value(text, "X").as_deref(), Some("y"));
    assert_eq!(dotenv_value(text, "MLFLOW"), None);
}

// ---- Availability ----------------------------------------------------------------------

/// A gateway that answers every listing with `status` and `body`.
struct CannedModels(u16, &'static [u8]);

#[async_trait::async_trait]
impl ModelsApi for CannedModels {
    async fn get_models(
        &self,
        _base_url: &str,
        token: &str,
    ) -> std::result::Result<(u16, Vec<u8>), String> {
        assert!(token.starts_with("nt_fake_trestle-models-"), "{token}");
        Ok((self.0, self.1.to_vec()))
    }
}

const ENABLED: &[u8] = include_bytes!("../../tests/fixtures/neon/v1-models-enabled.json");
const CREDITS: &[u8] = include_bytes!("../../tests/fixtures/neon/v1-models-credits-required.json");

fn main_branch() -> NeonTarget {
    NeonTarget {
        project: None,
        branch: BranchChoice::Existing {
            branch: "main".into(),
        },
    }
}

/// `f`'s host binding through a fake Neon CLI whose project `p` has `main`, with its AI
/// Gateway on.
fn with_neon(f: Fixture) -> (Fixture, Arc<FakeNeon>) {
    let fake = Arc::new(FakeNeon::new("p"));
    fake.set_ai_gateway("main", true);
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

#[tokio::test]
async fn the_neon_gateway_is_the_target_s_branch_and_its_listing_is_revoked() {
    let (f, fake) = with_neon(fixture(&["mlflow"]));
    let gateway = f
        .host
        .clone()
        .with_models_api(Arc::new(CannedModels(200, ENABLED)))
        .models_neon_gateway(&f.dev, Some(&main_branch()))
        .await
        .unwrap();
    assert_eq!(gateway.problem, None);
    assert_eq!(gateway.branch_name, "main");
    assert_eq!(gateway.project_id, "p");
    assert!(gateway.models.iter().any(|m| m.id == "claude-opus-5-5"));
    assert!(fake.credentials("main").is_empty(), "revoked");
    assert!(
        fake.calls()
            .iter()
            .any(|c| matches!(c, NeonCall::CreateCredential(..)))
    );
}

#[tokio::test]
async fn a_branch_still_to_make_reads_as_the_project_s_default() {
    let (f, _fake) = with_neon(fixture(&["mlflow"]));
    let target = NeonTarget {
        project: None,
        branch: BranchChoice::New { ttl_hours: None },
    };
    let gateway = f
        .host
        .clone()
        .with_models_api(Arc::new(CannedModels(200, CREDITS)))
        .models_neon_gateway(&f.dev, Some(&target))
        .await
        .unwrap();
    assert_eq!(gateway.branch_name, "main");
    assert!(matches!(
        gateway.problem,
        Some(GatewayProblem::Credits { .. })
    ));
}

#[tokio::test]
async fn the_neon_gateway_needs_a_branch_and_the_neon_cli() {
    let f = fixture(&["mlflow"]);
    let err = f
        .host
        .clone()
        .with_models_api(Arc::new(CannedModels(200, ENABLED)))
        .models_neon_gateway(&f.dev, Some(&main_branch()))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Neon CLI"), "{err}");
    let (f, _fake) = with_neon(f);
    let err = f
        .host
        .clone()
        .with_models_api(Arc::new(CannedModels(200, ENABLED)))
        .models_neon_gateway(&f.dev, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no Neon branch"), "{err}");
}

#[tokio::test]
async fn an_instance_s_branch_comes_before_the_target() {
    let (f, _fake) = with_neon(fixture(&["mlflow"]));
    f.host
        .set_models(&f.dev, &ModelsChoice::NeonAiGateway, Some(&main_branch()))
        .unwrap();
    let target = main_branch();
    f.host
        .start(
            &f.dev,
            StartOptions {
                bind: Some(target.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // An instance bound to `main` counts as a branch, without a target.
    assert!(
        f.host
            .set_models(&f.dev, &ModelsChoice::NeonAiGateway, None)
            .is_ok()
    );
    let other = NeonTarget {
        project: None,
        branch: BranchChoice::Existing {
            branch: "other".into(),
        },
    };
    let gateway = f
        .host
        .clone()
        .with_models_api(Arc::new(CannedModels(200, ENABLED)))
        .models_neon_gateway(&f.dev, Some(&other))
        .await
        .unwrap();
    assert_eq!(gateway.branch_name, "main");
}

#[tokio::test]
async fn keys_are_available_when_something_sets_one() {
    let f = fixture(&["mlflow"]);
    let check = f
        .host
        .clone()
        .with_models_api(Arc::new(CannedModels(200, ENABLED)))
        .check_models(&f.dev, &ModelsChoice::Keys, None)
        .await
        .unwrap();
    // The process environment counts: only judge the keys it doesn't set.
    let unset: Vec<&str> = PROVIDER_KEYS
        .into_iter()
        .filter(|k| std::env::var_os(k).is_none())
        .collect();
    if unset.len() == PROVIDER_KEYS.len() {
        assert!(check.problem().unwrap().contains("no provider key"));
    }
    let Some(key) = unset.first() else { return };
    f.store
        .modify_vars(&VarScope::Environment(f.env()), |vars| {
            vars.set(*key, VarValue::Literal("sk-test".into()));
            Ok::<_, Error>(())
        })
        .unwrap();
    let check = f
        .host
        .clone()
        .with_models_api(Arc::new(CannedModels(200, ENABLED)))
        .check_models(&f.dev, &ModelsChoice::Keys, None)
        .await
        .unwrap();
    let UpstreamCheck::Keys { set, missing } = &check else {
        panic!("{check:?}")
    };
    assert!(set.iter().any(|k| k == key));
    assert!(!missing.iter().any(|k| k == key));
    assert_eq!(check.problem(), None);
}

fn profiles_cli() -> FakeCli {
    let cli = FakeCli::new();
    cli.answer(
        "auth profiles --skip-validate -o json",
        testing::ok(
            r#"{"profiles":[{"name":"work","host":"dbc-1.cloud.databricks.com","auth_type":"databricks-cli"},{"name":"stale","host":"dbc-2.cloud.databricks.com"}]}"#,
        ),
    );
    cli.token("work", "dapi-secret", "2026-11-18T18:00:26+01:00");
    cli
}

#[tokio::test]
async fn a_profile_is_available_when_the_cli_mints_its_token() {
    let f = fixture_with(&["mlflow"], profiles_cli());
    let check = |profile: &str| ModelsChoice::DatabricksProfile {
        profile: profile.into(),
        host: "https://dbc-1.cloud.databricks.com".into(),
    };
    let ok = f
        .host
        .clone()
        .with_models_api(Arc::new(CannedModels(200, ENABLED)))
        .check_models(&f.dev, &check("work"), None)
        .await
        .unwrap();
    assert_eq!(ok.problem(), None, "{ok:?}");
    let stale = f
        .host
        .clone()
        .with_models_api(Arc::new(CannedModels(200, ENABLED)))
        .check_models(&f.dev, &check("stale"), None)
        .await
        .unwrap();
    assert!(
        stale
            .problem()
            .unwrap()
            .contains("databricks auth login -p stale")
    );
    let gone = f
        .host
        .clone()
        .with_models_api(Arc::new(CannedModels(200, ENABLED)))
        .check_models(&f.dev, &check("gone"), None)
        .await
        .unwrap();
    assert!(gone.problem().unwrap().contains("no profile `gone`"));
}

#[tokio::test]
async fn the_neon_check_is_the_branch_s_gateway() {
    let (f, _fake) = with_neon(fixture(&["mlflow"]));
    let check = f
        .host
        .clone()
        .with_models_api(Arc::new(CannedModels(200, CREDITS)))
        .check_models(&f.dev, &ModelsChoice::NeonAiGateway, Some(&main_branch()))
        .await
        .unwrap();
    assert!(matches!(&check, UpstreamCheck::Neon(g) if g.branch_name == "main"));
    assert!(check.problem().unwrap().to_lowercase().contains("credit"));
}

// ---- Connecting an agent ---------------------------------------------------------------

#[tokio::test]
async fn an_agent_connects_to_the_instance_s_mlflow_gateway() {
    let (f, _fake) = with_neon(fixture(&["mlflow"]));
    f.host
        .set_models(&f.dev, &ModelsChoice::NeonAiGateway, Some(&main_branch()))
        .unwrap();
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
    let connect = f
        .host
        .connect_agent(&started.status.id)
        .unwrap()
        .expect("MLflow runs");
    assert!(
        connect.gateway_url.starts_with("http://localhost:")
            && connect.gateway_url.ends_with("/ai-gateway"),
        "{}",
        connect.gateway_url
    );
    assert_eq!(connect.upstream, "neon");
    assert_eq!(connect.branch.as_deref(), Some("main"));
    assert_eq!(connect.profile, None);
    assert_eq!(connect.models, NEON_SEEDED_MODELS);

    // A Databricks profile's endpoints drop the serving endpoints' prefix.
    let f = fixture(&["mlflow"]);
    f.host.set_models(&f.dev, &profile(), None).unwrap();
    let started = f.host.start(&f.dev, StartOptions::default()).await.unwrap();
    let connect = f.host.connect_agent(&started.status.id).unwrap().unwrap();
    assert_eq!(connect.upstream, "databricks");
    assert_eq!(connect.profile.as_deref(), Some("work"));
    assert_eq!(connect.branch, None);
    assert_eq!(
        connect.models,
        ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"]
    );

    // Without MLflow there is no gateway to connect to.
    let f = fixture(&[]);
    let started = f.host.start(&f.dev, StartOptions::default()).await.unwrap();
    assert_eq!(f.host.connect_agent(&started.status.id).unwrap(), None);
}
