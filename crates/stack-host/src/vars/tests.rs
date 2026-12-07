use std::collections::BTreeMap;
use std::sync::Arc;

use olai_stack_runtime::SecretProviders;

use super::*;
use crate::state::tests::temp_host;
use crate::testing::{MemoryProvider, MemorySecrets};

/// One variable at a time, as `trestle var set` / `unset` with one key.
trait OneVar {
    fn set_var(&self, target: VarTarget, key: &str, input: VarInput) -> Result<VarTarget>;
    fn unset_var(&self, target: &VarTarget, key: &str) -> Result<()>;
}

impl OneVar for Host {
    fn set_var(&self, target: VarTarget, key: &str, input: VarInput) -> Result<VarTarget> {
        self.set_vars(target, vec![(key.to_owned(), input)], SecretRoute::Auto)
    }

    fn unset_var(&self, target: &VarTarget, key: &str) -> Result<()> {
        self.unset_vars(target, &[key.to_owned()]).map(drop)
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    host: Host,
    ws: String,
    env: String,
    keychain: Arc<MemorySecrets>,
}

fn fixture() -> Fixture {
    let (dir, host) = temp_host();
    let keychain = Arc::new(MemorySecrets::default());
    let host = host.with_secrets(
        keychain.clone(),
        SecretProviders::new().with(MemoryProvider(keychain.clone())),
    );
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let env = host
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .remove(0)
        .id;
    Fixture {
        _dir: dir,
        host,
        ws: ws.id,
        env,
        keychain,
    }
}

fn keys(k: &MemorySecrets) -> BTreeMap<String, String> {
    k.values.lock().unwrap().clone()
}

fn secret(v: &str) -> VarInput {
    VarInput::Secret(v.into())
}

#[test]
fn layers_are_named_as_the_cli_names_them_in_resolution_order() {
    let layers = [
        Layer::CatalogDefaults,
        Layer::RevisionManifest,
        Layer::Placement,
        Layer::ClientEnv,
        Layer::WorkspaceVars,
        Layer::EnvironmentVars,
        Layer::RevisionVars,
        Layer::LocalVars,
        Layer::Source("neon".into()),
        Layer::InstanceOverrides,
    ];
    let mut sorted = layers.to_vec();
    sorted.sort();
    assert_eq!(sorted, layers, "the runtime's order");
    let names: Vec<String> = layers.iter().map(layer_name).collect();
    let mut expected: Vec<String> = LAYER_ORDER.iter().map(|n| (*n).to_owned()).collect();
    expected[8] = "source:neon".into();
    assert_eq!(names, expected);
}

#[test]
fn each_scope_gets_the_cli_s_keychain_key_and_holds_only_a_reference() {
    let f = fixture();
    let (ws, env) = (f.ws.clone(), f.env.clone());
    let id = EnvironmentId(env.clone());
    let cases = [
        (
            VarTarget::Workspace {
                workspace: ws.clone(),
            },
            format!("{ws}/A"),
        ),
        (
            VarTarget::Environment {
                environment: env.clone(),
            },
            format!("{env}/A"),
        ),
        (
            VarTarget::Draft {
                environment: env.clone(),
            },
            format!("{env}@r1/A"),
        ),
        (
            VarTarget::Local {
                environment: env.clone(),
            },
            format!("{env}@local/A"),
        ),
    ];
    for (target, key) in cases {
        let wrote = f
            .host
            .set_var(target.clone(), "A", secret("s3cret"))
            .unwrap();
        assert_eq!(wrote, target);
        assert_eq!(
            keys(&f.keychain).get(&key).map(String::as_str),
            Some("s3cret")
        );
    }
    let view = f.host.vars(&env, None).unwrap();
    for set in [&view.workspace, &view.environment, &view.draft, &view.local] {
        assert_eq!(set.len(), 1);
        assert!(set[0].secret);
        assert!(set[0].value.starts_with("keychain:"), "{set:?}");
    }
    // The store holds references only.
    assert!(matches!(
        f.host.store().local_vars(&id).unwrap().get("A"),
        Some(VarValue::Secret(SecretRef { provider, .. })) if provider == KEYCHAIN
    ));
    assert!(!format!("{view:?}").contains("s3cret"));
}

#[tokio::test]
async fn a_literal_replacing_a_secret_drops_its_key_unless_a_revision_holds_it() {
    let f = fixture();
    let env = f.env.clone();
    let draft = VarTarget::Draft {
        environment: env.clone(),
    };
    f.host
        .set_var(draft.clone(), "TOKEN", secret("one"))
        .unwrap();
    // Committed: revision 1 refers to it, so it stays.
    f.host.commit(&env, None).await.unwrap();
    f.host
        .set_var(draft.clone(), "TOKEN", VarInput::Literal("plain".into()))
        .unwrap();
    assert!(keys(&f.keychain).contains_key(&format!("{env}@r1/TOKEN")));
    // Not committed: dropped with its last reference.
    let local = VarTarget::Local {
        environment: env.clone(),
    };
    f.host
        .set_var(local.clone(), "TOKEN", secret("two"))
        .unwrap();
    f.host.unset_var(&local, "TOKEN").unwrap();
    assert!(!keys(&f.keychain).contains_key(&format!("{env}@local/TOKEN")));
    assert!(f.host.vars(&env, None).unwrap().local.is_empty());
}

#[tokio::test]
async fn a_secret_an_instance_s_overrides_hold_is_kept() {
    let f = fixture();
    f.host.commit(&f.env, None).await.unwrap();
    let instance = f
        .host
        .store()
        .create_instance(&EnvironmentId(f.env.clone()), 1)
        .unwrap();
    // The instance's overrides refer to the local secret's key.
    let local = VarTarget::Local {
        environment: f.env.clone(),
    };
    f.host.set_var(local.clone(), "TOKEN", secret("v")).unwrap();
    let key = format!("{}@local/TOKEN", f.env);
    let mut overrides = VarSet::default();
    overrides.set(
        "TOKEN",
        VarValue::Secret(SecretRef {
            provider: KEYCHAIN.into(),
            key: key.clone(),
        }),
    );
    f.host
        .store()
        .set_overrides(&instance.id, &overrides)
        .unwrap();
    f.host.unset_var(&local, "TOKEN").unwrap();
    assert!(
        keys(&f.keychain).contains_key(&key),
        "the overrides still use it"
    );
}

#[test]
fn a_key_another_variable_holds_is_refused() {
    let f = fixture();
    // A minted key: `<env>/<VAR>` in the local vars, the environment scope's key.
    let id = EnvironmentId(f.env.clone());
    f.host
        .store()
        .modify_vars(&VarScope::Local(id.clone()), |vars| {
            vars.set(
                "UC_SERVER_KEK",
                VarValue::Secret(SecretRef {
                    provider: KEYCHAIN.into(),
                    key: crate::run::secrets::secret_key(&id, "UC_SERVER_KEK"),
                }),
            );
            Ok::<_, Error>(())
        })
        .unwrap();
    let err = f
        .host
        .set_var(
            VarTarget::Environment {
                environment: f.env.clone(),
            },
            "UC_SERVER_KEK",
            secret("other"),
        )
        .unwrap_err();
    assert!(matches!(err, Error::Invalid { .. }), "{err:?}");
    assert!(keys(&f.keychain).is_empty());
}

#[test]
fn a_keyring_is_refused_for_everyone() {
    let f = fixture();
    let target = VarTarget::Environment {
        environment: f.env.clone(),
    };
    for input in [VarInput::Literal("x".into()), secret("x")] {
        let err = f
            .host
            .set_var(target.clone(), "TRESTLE_KEYRING_UC__KEK", input)
            .unwrap_err();
        assert!(err.to_string().contains("trestle key"), "{err}");
    }
    assert!(
        f.host
            .unset_var(&target, "TRESTLE_KEYRING_UC__KEK")
            .is_err()
    );
    assert!(keys(&f.keychain).is_empty());
}

#[test]
fn only_a_keyring_writer_stores_a_keyring_and_in_place() {
    let f = fixture();
    let id = EnvironmentId(f.env.clone());
    // A start minted it into this machine's vars, under the environment's key.
    let key = crate::run::secrets::secret_key(&id, "TRESTLE_KEYRING_UC__KEK");
    f.host
        .store()
        .modify_vars(&VarScope::Local(id.clone()), |vars| {
            vars.set(
                "TRESTLE_KEYRING_UC__KEK",
                VarValue::Secret(SecretRef {
                    provider: KEYCHAIN.into(),
                    key: key.clone(),
                }),
            );
            Ok::<_, Error>(())
        })
        .unwrap();
    let target = VarTarget::Environment {
        environment: f.env.clone(),
    };
    f.host
        .store_keyring(target.clone(), "TRESTLE_KEYRING_UC__KEK", "{\"v\":2}")
        .unwrap();
    assert_eq!(
        keys(&f.keychain).get(&key).map(String::as_str),
        Some("{\"v\":2}")
    );
    assert!(f.host.store_keyring(target, "PLAIN", "x").is_err());
}

#[test]
fn several_variables_are_set_in_one_write_or_none() {
    let f = fixture();
    let target = VarTarget::Environment {
        environment: f.env.clone(),
    };
    f.host
        .set_vars(
            target.clone(),
            vec![
                ("A".into(), VarInput::Literal("1".into())),
                ("B".into(), VarInput::Literal("2".into())),
            ],
            SecretRoute::Auto,
        )
        .unwrap();
    assert_eq!(f.host.vars(&f.env, None).unwrap().environment.len(), 2);
    // A bad name anywhere writes nothing.
    assert!(
        f.host
            .set_vars(
                target.clone(),
                vec![
                    ("C".into(), VarInput::Literal("3".into())),
                    ("1D".into(), VarInput::Literal("4".into())),
                ],
                SecretRoute::Auto,
            )
            .is_err()
    );
    assert_eq!(f.host.vars(&f.env, None).unwrap().environment.len(), 2);
    let missing = f
        .host
        .unset_vars(&target, &["A".into(), "Z".into()])
        .unwrap();
    assert_eq!(missing, ["Z"]);
}

#[test]
fn on_a_team_s_store_secrets_stay_on_this_machine() {
    let env = || "e".to_owned();
    assert_eq!(
        VarTarget::Environment { environment: env() }
            .for_secret(true)
            .unwrap(),
        VarTarget::Local { environment: env() }
    );
    assert!(
        VarTarget::Workspace {
            workspace: "w".into()
        }
        .for_secret(true)
        .is_err()
    );
    assert!(
        VarTarget::Draft { environment: env() }
            .for_secret(true)
            .is_err()
    );
    assert_eq!(
        VarTarget::Local { environment: env() }
            .for_secret(true)
            .unwrap(),
        VarTarget::Local { environment: env() }
    );
    assert_eq!(
        VarTarget::Environment { environment: env() }
            .for_secret(false)
            .unwrap(),
        VarTarget::Environment { environment: env() }
    );
}

#[test]
fn names_and_empty_secrets_are_checked() {
    let f = fixture();
    let target = VarTarget::Environment {
        environment: f.env.clone(),
    };
    for bad in ["", "1A", "A-B", "A B"] {
        assert!(
            f.host
                .set_var(target.clone(), bad, VarInput::Literal("x".into()))
                .is_err(),
            "{bad}"
        );
    }
    assert!(
        f.host
            .set_var(target.clone(), "A", VarInput::Secret(String::new()))
            .is_err()
    );
    // Without a secret sink, a secret has nowhere to go.
    let (_dir, bare) = temp_host();
    let ws = bare.create_workspace("w", false, "dev").unwrap();
    let env = bare
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .remove(0)
        .id;
    let err = bare
        .set_var(
            VarTarget::Environment { environment: env },
            "A",
            secret("x"),
        )
        .unwrap_err();
    assert!(matches!(err, Error::Secret { .. }), "{err:?}");
}

#[tokio::test]
async fn deleting_an_environment_forgets_its_secrets_but_keeps_keyrings() {
    let f = fixture();
    let staging = f
        .host
        .create_environment(&f.ws, "staging", None)
        .await
        .unwrap();
    let target = VarTarget::Environment {
        environment: staging.id.clone(),
    };
    f.host.set_var(target, "TOKEN", secret("v")).unwrap();
    // A keyring, as `trestle key` keeps one.
    let keyring_key = format!("{}/TRESTLE_KEYRING_UC__KEK", staging.id);
    f.keychain
        .values
        .lock()
        .unwrap()
        .insert(keyring_key.clone(), "{}".into());
    f.host
        .store()
        .modify_vars(
            &VarScope::Environment(EnvironmentId(staging.id.clone())),
            |vars| {
                vars.set(
                    "TRESTLE_KEYRING_UC__KEK",
                    VarValue::Secret(SecretRef {
                        provider: KEYCHAIN.into(),
                        key: keyring_key.clone(),
                    }),
                );
                Ok::<_, Error>(())
            },
        )
        .unwrap();
    let kept = f.host.delete_environment(&staging.id).unwrap();
    assert_eq!(kept.len(), 1);
    let left = keys(&f.keychain);
    assert!(
        !left.contains_key(&format!("{}/TOKEN", staging.id)),
        "{left:?}"
    );
    assert!(left.contains_key(&keyring_key));
}

#[tokio::test]
async fn an_instance_s_effective_view_names_its_layers_and_masks_secrets() {
    let f = fixture();
    let env_target = VarTarget::Environment {
        environment: f.env.clone(),
    };
    f.host
        .set_var(
            env_target.clone(),
            "PLAIN",
            VarInput::Literal("hello world".into()),
        )
        .unwrap();
    f.host
        .set_var(env_target, "TOKEN", secret("s3cret"))
        .unwrap();
    f.host.commit(&f.env, None).await.unwrap();
    let instance = f
        .host
        .store()
        .create_instance(&EnvironmentId(f.env.clone()), 1)
        .unwrap();
    let view = f.host.effective_view(&instance.id.0).await.unwrap();
    let plain = view.entries.iter().find(|e| e.key == "PLAIN").unwrap();
    assert_eq!(plain.layer.name, "environment vars");
    assert_eq!(plain.value, "hello world");
    let token = view.entries.iter().find(|e| e.key == "TOKEN").unwrap();
    assert!(token.secret);
    assert_eq!(token.value, olai_stack_runtime::MASK);
    assert_eq!(
        token.reference.as_deref(),
        Some(format!("keychain:{}/TOKEN", f.env).as_str())
    );
    assert!(
        view.dotenv.contains("PLAIN=\"hello world\""),
        "{}",
        view.dotenv
    );
    assert!(!format!("{view:?}").contains("s3cret"));
}

#[test]
fn dotenv_masks_and_quotes() {
    let layer = |label: &str| LayerRef {
        name: label.into(),
        label: label.into(),
    };
    let entry = |key: &str, value: &str, secret: bool| EffectiveEntry {
        key: key.into(),
        value: value.into(),
        secret,
        reference: None,
        layer: layer("local vars"),
        shadowed: vec![],
    };
    let text = dotenv(
        "ws/dev@1 (i)",
        &[
            entry("A", "plain", false),
            entry("B", "two words", false),
            entry("C", "say \"hi\" $HOME", false),
            entry("D", olai_stack_runtime::MASK, true),
            entry("E", "", false),
        ],
    );
    assert_eq!(
        text,
        "# ws/dev@1 (i)\n# local vars\nA=plain\n# local vars\nB=\"two words\"\n\
         # local vars\nC=\"say \\\"hi\\\" \\$HOME\"\n# local vars\nD=••••••\n# local vars\nE=\n"
    );
}

#[test]
fn debug_never_shows_a_secret_input() {
    assert_eq!(format!("{:?}", secret("s3cret")), "Secret(<redacted>)");
}
