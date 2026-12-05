//! Neon branches as a source: the CLI's output parsed (a stub `neon` replays the spike's
//! fixtures), binding against `FakeNeon`, the overlay, ownership, and an instance of the
//! `neon-hybrid` scenario run on a bound branch.
//!
//! The stub's branch hosts a second database and a second role, as a branch that already runs
//! other services does; the CLI then picks no default and needs both named.
#![cfg(all(feature = "neon", feature = "testing"))]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use olai_stack_runtime::neon::{
    AI_GATEWAY_BASE_URL_VAR, AI_GATEWAY_TOKEN_VAR, CredentialRef, DatabaseProbe, DatabaseWait,
    DeployOptions, FakeNeon, NEON_AUTH_BASE_URL_VAR, NEON_AUTH_JWKS_URL_VAR, NEON_SOURCE,
    NeonBinding, NeonBranchSource, NeonCall, NeonCli, NeonControl, NeonError, NewOAuthClient,
    OAuthClientUpdate, OAuthServerUpdate, StorageCredentialRef, bind, bind_ai_gateway,
    create_owned_branch, delete_owned_branch, expires_in, reset_owned_branch, unbind,
};
use olai_stack_runtime::{
    FakeCall, FakeEngine, Instances, Layer, SecretError, SecretProvider, SecretProviders,
    SecretValue, Source, SourceCtx,
};
use olai_stack_state::{
    Draft, InstanceId, SecretRef, SourceBinding, Store, VarSet, VarValue, read_env_dir,
};
use olai_stack_topology::{FunctionRequirement, ModuleId, NeonRequirements};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/neon/9.11.2")
}

/// A `neon` that answers from the fixtures and logs its arguments to `log`.
fn stub_neon(dir: &Path, fail_auth: bool) -> (NeonCli, PathBuf) {
    let fx = fixtures();
    let log = dir.join("calls.log");
    let script = dir.join("neon");
    let body = if fail_auth {
        "echo 'ERROR: Unauthorized. Run neon auth' >&2; exit 1".to_owned()
    } else {
        format!(
            r#"case "$*" in
  "me "*) cat "{fx}/me.json" ;;
  api\ */storage*) cat "{fx}/api-storage.json" ;;
  api\ */ai_gateway*) cat "{fx}/api-ai-gateway.json" ;;
  "api "*) cat "{fx}/api-branches.json" ;;
  "branches create"*) cat "{fx}/branches-create.json" ;;
  "branches delete"*) cat "{fx}/branches-delete.json" ;;
  "branches reset"*) cat "{fx}/branches-reset.json" ;;
  connection-string*--database-name*) cat "{fx}/cs-extended.json" ;;
  connection-string*) echo 'ERROR: Multiple databases found for the branch, please provide one with the --database-name option: neondb, unitycatalog' >&2; exit 1 ;;
  "functions list"*) cat "{fx}/functions-list.json" ;;
  "buckets list"*) cat "{fx}/buckets-list.json" ;;
  "buckets create"*) cat "{fx}/buckets-create.json" ;;
  "credentials create"*ai_gateway:invoke*) cat "{fx}/credentials-create-ai-gateway.json" ;;
  "credentials create"*) cat "{fx}/credentials-create.json" ;;
  "credentials revoke"*) ;;
  "databases list"*) cat "{fx}/databases-list.json" ;;
  "databases create"*--owner-name*) echo '{{}}' ;;
  "databases create"*) cat "{fx}/databases-create-no-owner.err" >&2; exit 1 ;;
  "deploy "*) if [ -f broken ]; then cat "{fx}/deploy-broken.err" >&2; exit 1; fi; printf 'NEON_DEPLOY_VAR=%s\n' "$NEON_DEPLOY_VAR" >> "{log}"; cat "{fx}/deploy.out"; cat "{fx}/deploy.err" >&2 ;;
  "functions get spikefn"*) cat "{fx}/functions-get-env-2.json" ;;
  "functions get"*) cat "{fx}/functions-get-missing.err" >&2; exit 1 ;;
  "neon-auth status"*--branch\ off*) cat "{fx}/neon-auth-status-off.out" ;;
  "neon-auth status"*) cat "{fx}/neon-auth-status.json" ;;
  "neon-auth enable"*) cat "{fx}/neon-auth-enable.out" ;;
  "neon-auth config oauth-server get"*) cat "{fx}/oauth-server-get.json" ;;
  "neon-auth config oauth-server update"*--enabled*) cat "{fx}/oauth-server-enable.out" ;;
  "neon-auth config oauth-server update"*) cat "{fx}/oauth-server-update.out" ;;
  "neon-auth domain list"*) cat "{fx}/domain-list.json" ;;
  "neon-auth domain add"*) cat "{fx}/domain-add.out" ;;
  "neon-auth oauth-client list"*) cat "{fx}/oauth-client-list.json" ;;
  "neon-auth oauth-client create"*) cat "{fx}/oauth-client-create.out" ;;
  "neon-auth oauth-client update"*) cat "{fx}/oauth-client-update.out" ;;
  "neon-auth oauth-provider list"*) cat "{fx}/oauth-provider-list.json" ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac"#,
            fx = fx.display(),
            log = log.display(),
        )
    };
    std::fs::write(
        &script,
        format!("#!/bin/sh\necho \"$*\" >> \"{}\"\n{body}\n", log.display()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let neon = NeonCli::with_program(script).with_database_probe(
        Arc::new(StubProbe::default()),
        DatabaseWait {
            attempts: 3,
            delay: Duration::ZERO,
        },
    );
    (neon, log)
}

/// A [`DatabaseProbe`] that refuses the first `refusals` connections, and records each URL.
#[derive(Default)]
struct StubProbe {
    refusals: u32,
    tried: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl DatabaseProbe for StubProbe {
    async fn connect(&self, url: &SecretValue) -> Result<(), String> {
        let mut tried = self.tried.lock().unwrap();
        tried.push(url.expose().to_owned());
        if tried.len() as u32 > self.refusals {
            Ok(())
        } else {
            Err(format!("database does not exist (try {})", tried.len()))
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn the_cli_output_parses_for_every_verb() {
    let dir = tempfile::tempdir().unwrap();
    let (neon, log) = stub_neon(dir.path(), false);
    let p = "cold-pine-31940897";

    assert_eq!(neon.auth_status().await.unwrap(), "<personal-4>");
    // Only the API lists annotations, so branches come from it.
    let branches = neon.branches(p).await.unwrap();
    let spike = branches.iter().find(|b| b.name == "spike-a").unwrap();
    assert!(spike.is_owned());
    assert_eq!(spike.annotations["trestle.instance"], "spike");

    let created = create_owned_branch(
        &neon,
        p,
        "spike-a",
        Some("main"),
        Some("2026-11-03T01:36:57Z".into()),
        Some("inst-1"),
    )
    .await
    .unwrap();
    assert_eq!(created.id, "br-dawn-queen-bg7rxmov");
    assert!(created.is_owned());

    // `--extended` is JSON; the password stays out of Debug.
    let conn = neon.connection(p, "spike-a", None, false).await.unwrap();
    assert_eq!(
        conn.host,
        "ep-shiny-moon-bgo1ho8o.c-9.eu-central-1.aws.neon.tech"
    );
    assert_eq!(conn.role, "neondb_owner");
    assert!(!format!("{conn:?}").contains("<password-1>"));

    let functions = neon.functions(p, "main").await.unwrap();
    assert_eq!(functions[0].slug, "spikefn");
    let storage = neon.storage(p, "main").await.unwrap();
    assert!(storage.enabled && storage.force_path_style);
    assert_eq!(neon.buckets(p, "main").await.unwrap(), ["mlflow-artifacts"]);
    // A sentence, not JSON: fine.
    neon.create_bucket(p, "main", "x").await.unwrap();
    // JSON followed by a WARNING line.
    let credential = neon.create_credential(p, "main", "c").await.unwrap();
    assert_eq!(
        credential.token_id,
        "nak_live_00000000000000000000000000000002"
    );
    assert!(!format!("{credential:?}").contains("<s3-secret"));
    neon.revoke_credential(p, "main", &credential.token_id)
        .await
        .unwrap();
    // The branch's AI Gateway, and a credential that may call it (its bearer is `api_token`).
    let gateway = neon.ai_gateway(p, "main").await.unwrap();
    assert!(gateway.enabled);
    assert_eq!(
        gateway.base_url,
        "https://br-plain-mode-bg33vpwk-api.ai.c-9.eu-central-1.aws.neon.tech"
    );
    let ai = neon
        .create_ai_gateway_credential(p, "main", "c-ai-gateway")
        .await
        .unwrap();
    assert_eq!(ai.token_id, "nak_live_00000000000000000000000000000001");
    assert_eq!(ai.token.expose(), "<api-token-1>");
    assert!(!format!("{ai:?}").contains("<api-token"));
    assert_eq!(
        neon.databases(p, "main").await.unwrap(),
        ["neondb", "unitycatalog"]
    );
    // Owned by the main database's owner, which has to be named next to a second role.
    neon.create_database(p, "main", "mlflow").await.unwrap();
    neon.reset_branch(p, &created.id).await.unwrap();
    neon.delete_branch(p, &created.id).await.unwrap();

    let calls = std::fs::read_to_string(&log).unwrap();
    let create = calls
        .lines()
        .find(|l| l.starts_with("branches create"))
        .unwrap();
    let named = |verb: &str, arg: &str| {
        let line = calls.lines().find(|l| l.starts_with(verb)).unwrap();
        assert!(line.contains(arg), "{arg} in {line}");
    };
    named("connection-string", "--database-name neondb");
    let scopes = |line: &str| line.matches("--scope").count();
    let creates: Vec<&str> = calls
        .lines()
        .filter(|l| l.starts_with("credentials create"))
        .collect();
    assert!(creates[0].contains("--scope storage:read --scope storage:write"));
    assert!(creates[1].contains("--scope ai_gateway:invoke") && scopes(creates[1]) == 1);
    named("databases create", "--owner-name neondb_owner");
    for arg in [
        "--no-secrets",
        "--parent main",
        "--expires-at 2026-11-03T01:36:57Z",
        "\"trestle.owner\":\"trestle\"",
        "--output json",
    ] {
        assert!(create.contains(arg), "{arg} in {create}");
    }
    assert!(
        calls.lines().all(|l| l.ends_with("--output json")),
        "{calls}"
    );
}

/// `set_function_env` (#498): no value reaches the CLI's arguments. A throwaway `neon.ts`
/// declares the function and reads each value from the CLI's environment, under trestle's own
/// names; the stub replays CLI 9.11.2's `neon deploy` of such a file.
#[cfg(unix)]
#[tokio::test]
async fn function_env_values_never_reach_the_clis_arguments() {
    let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/neon/9.11.2");
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls.log");
    let script = dir.path().join("neon");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
echo "argv: $*" >> "{log}"
env | grep '^TRESTLE_FUNCTION_ENV_' | sort | sed 's/^/env: /' >> "{log}"
case "$*" in
  "functions get spikefn"*) cat "{fx}/functions-get-before-env-deploy.json" ;;
  "functions get"*) echo 'ERROR: function not found' >&2; exit 1 ;;
  "deploy "*) cp neon.ts "{dir}/neon.ts"; cat "{fx}/deploy-function-env.out"; cat "{fx}/deploy-function-env.err" >&2 ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#,
            log = log.display(),
            fx = fx.display(),
            dir = dir.path().display(),
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let neon = NeonCli::with_program(&script);
    // `NEON_API_KEY` is also a variable the CLI itself reads.
    let values = [
        ("UC_SERVER_KEK", "kek-secret-value"),
        ("NEON_API_KEY", "napi_secret_value"),
        ("NOTE", r#"it's "quoted" $HOME"#),
    ];
    let env: Vec<(String, SecretValue)> = values
        .iter()
        .map(|(k, v)| ((*k).to_owned(), SecretValue::new(*v)))
        .collect();
    let built = dir.path().join("built");
    neon.set_function_env("proj", "main", "spikefn", &built, &env)
        .await
        .unwrap();

    let calls = std::fs::read_to_string(&log).unwrap();
    let argv: Vec<&str> = calls
        .lines()
        .filter_map(|l| l.strip_prefix("argv: "))
        .collect();
    assert_eq!(
        argv,
        [
            "functions get spikefn --project-id proj --branch main --output json",
            "deploy --project-id proj --branch main --no-env-pull --update-existing \
             --allow-protected --output json",
        ]
    );
    for (_, value) in values {
        assert!(
            argv.iter().all(|a| !a.contains(value)),
            "{value} in {argv:?}"
        );
    }
    // The values reached the CLI through its environment, under trestle's names only.
    assert!(
        calls.contains("env: TRESTLE_FUNCTION_ENV_0=kek-secret-value\n")
            && calls.contains("env: TRESTLE_FUNCTION_ENV_1=napi_secret_value\n")
            && calls.contains(r#"env: TRESTLE_FUNCTION_ENV_2=it's "quoted" $HOME"#),
        "{calls}"
    );
    // neon.ts names them and holds no value; it keeps the function's name and its built source.
    let ts = std::fs::read_to_string(dir.path().join("neon.ts")).unwrap();
    for (_, value) in values {
        assert!(!ts.contains(value), "{ts}");
    }
    for line in [
        r#""spikefn": {"#,
        r#"name: "spikefn","#,
        r#"bundler: "none","#,
        r#""UC_SERVER_KEK": process.env["TRESTLE_FUNCTION_ENV_0"]!,"#,
        r#""NEON_API_KEY": process.env["TRESTLE_FUNCTION_ENV_1"]!,"#,
    ] {
        assert!(ts.contains(line), "{line} in {ts}");
    }
    assert!(
        ts.contains(&format!(
            "source: {},",
            serde_json::Value::from(built.to_str().unwrap())
        )),
        "{ts}"
    );

    // A function the branch doesn't have: an error, and nothing deployed.
    let err = neon
        .set_function_env("proj", "main", "nosuchfn", &built, &env)
        .await
        .unwrap_err();
    assert!(matches!(err, NeonError::Failed { .. }), "{err}");
    let calls = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        calls
            .lines()
            .filter(|l| l.starts_with("argv: deploy"))
            .count(),
        1
    );
    for (_, value) in values {
        assert!(!err.to_string().contains(value));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn deploy_function_env_and_neon_auth_parse() {
    let dir = tempfile::tempdir().unwrap();
    let (neon, log) = stub_neon(dir.path(), false);
    let p = "cold-pine-31940897";

    // `neon deploy` runs in the repository, with the env neon.ts reads, and prints a report.
    let repo = tempfile::tempdir().unwrap();
    let options = DeployOptions {
        dir: repo.path().to_owned(),
        update_existing: true,
        allow_protected: true,
        env: BTreeMap::from([("NEON_DEPLOY_VAR".into(), "preview/x".into())]),
    };
    let report = neon.deploy(p, "main", &options).await.unwrap();
    assert!(report.contains("function:deployfn"), "{report}");
    // A neon.ts that doesn't evaluate: the CLI's explanation comes back.
    std::fs::write(repo.path().join("broken"), "").unwrap();
    let err = neon.deploy(p, "main", &options).await.unwrap_err();
    assert!(
        matches!(&err, NeonError::Failed { stderr, .. } if stderr.contains("Failed to evaluate")),
        "{err}"
    );
    // A deploy into a missing directory is an I/O error, not a missing CLI.
    let gone = DeployOptions {
        dir: repo.path().join("gone"),
        ..options.clone()
    };
    assert!(matches!(
        neon.deploy(p, "main", &gone).await,
        Err(NeonError::Io { .. })
    ));

    // Env names: the active deployment's; `None` for a function the branch doesn't have.
    assert_eq!(
        neon.function_env(p, "main", "spikefn").await.unwrap(),
        Some(vec!["SPIKE_A".to_owned(), "SPIKE_B".to_owned()])
    );
    assert_eq!(
        neon.function_env(p, "main", "nosuchfn").await.unwrap(),
        None
    );
    neon.set_function_env(
        p,
        "main",
        "spikefn",
        Path::new("/srv/spikefn"),
        &[("SPIKE_A".into(), SecretValue::new("one"))],
    )
    .await
    .unwrap();

    // Neon Auth: off is a sentence on stdout (exit 0), on is JSON.
    assert_eq!(neon.neon_auth(p, "off").await.unwrap(), None);
    let auth = neon.neon_auth(p, "main").await.unwrap().unwrap();
    assert_eq!(
        auth.base_url,
        "https://ep-square-cloud-bgwjco55.neonauth.c-9.eu-central-1.aws.neon.tech/neondb/auth"
    );
    assert_eq!(
        auth.jwks_url,
        format!("{}/.well-known/jwks.json", auth.base_url)
    );
    neon.enable_neon_auth(p, "main", "neondb").await.unwrap();
    let server = neon.oauth_server(p, "main").await.unwrap();
    assert!(server.enabled);
    assert_eq!(
        server.login_page.as_deref(),
        Some("https://web.example.com/login")
    );
    assert_eq!(server.resources[0].identifier, "https://spike.example.com");
    neon.update_oauth_server(
        p,
        "main",
        &OAuthServerUpdate::Resources(vec!["https://spike.example.com".into()]),
    )
    .await
    .unwrap();
    neon.update_oauth_server(
        p,
        "main",
        &OAuthServerUpdate::Enable {
            login_page: "https://web.example.com/login".into(),
            consent_page: "https://web.example.com/consent".into(),
            mcp_resource: None,
        },
    )
    .await
    .unwrap();
    // A stack gateway's `*.localhost` origin is a trusted domain like any other.
    assert_eq!(
        neon.auth_domains(p, "main").await.unwrap(),
        ["https://web.example.com", "https://spike.localhost:8443"]
    );
    neon.add_auth_domain(p, "main", "https://web.example.com")
        .await
        .unwrap();
    let clients = neon.oauth_clients(p, "main").await.unwrap();
    assert_eq!(
        (clients[0].name.as_str(), clients[0].kind.as_str()),
        ("spike", "public")
    );
    // The CLI requires both lists: an empty one is refused before it runs.
    let empty = NewOAuthClient {
        name: "cli".into(),
        redirect_uris: vec!["http://127.0.0.1:8765/callback".into()],
        resources: vec![],
    };
    assert!(matches!(
        neon.create_oauth_client(p, "main", &empty).await,
        Err(NeonError::InvalidRequest(_))
    ));
    neon.create_oauth_client(
        p,
        "main",
        &NewOAuthClient {
            resources: vec!["https://spike.example.com".into()],
            ..empty
        },
    )
    .await
    .unwrap();
    for update in [
        OAuthClientUpdate::default(),
        OAuthClientUpdate {
            redirect_uris: Some(vec![]),
            resources: None,
        },
    ] {
        assert!(matches!(
            neon.update_oauth_client(p, "main", "id", &update).await,
            Err(NeonError::InvalidRequest(_))
        ));
    }
    assert!(matches!(
        neon.update_oauth_server(p, "main", &OAuthServerUpdate::Resources(vec![]))
            .await,
        Err(NeonError::InvalidRequest(_))
    ));
    neon.update_oauth_client(
        p,
        "main",
        &clients[0].client_id,
        &OAuthClientUpdate {
            redirect_uris: Some(vec!["http://127.0.0.1:8766/callback".into()]),
            resources: None,
        },
    )
    .await
    .unwrap();
    let providers = neon.oauth_providers(p, "main").await.unwrap();
    assert_eq!(
        (providers[0].id.as_str(), providers[0].kind.as_str()),
        ("google", "shared")
    );

    let calls = std::fs::read_to_string(&log).unwrap();
    let line = |prefix: &str| {
        calls
            .lines()
            .find(|l| l.starts_with(prefix))
            .unwrap_or_else(|| panic!("no `{prefix}` in {calls}"))
            .to_owned()
    };
    let deploy = line("deploy ");
    for arg in [
        "--branch main",
        "--no-env-pull",
        "--update-existing",
        "--allow-protected",
    ] {
        assert!(deploy.contains(arg), "{arg} in {deploy}");
    }
    assert!(calls.contains("NEON_DEPLOY_VAR=preview/x"), "{calls}");
    // The function's env goes through `neon deploy`, never `functions deploy --env`, and its
    // value is on no command line.
    assert!(!calls.contains("functions deploy"), "{calls}");
    assert!(!calls.contains("SPIKE_A=one"), "{calls}");
    assert!(line("neon-auth enable").contains("--database-name neondb"));
    // The pages' origin was trusted first (the CLI refuses it otherwise).
    assert!(line("neon-auth config oauth-server update --enabled").contains(
        "--login-page https://web.example.com/login --consent-page https://web.example.com/consent"
    ));
    // Only the valid create ran, with both lists.
    let creates: Vec<&str> = calls
        .lines()
        .filter(|l| l.starts_with("neon-auth oauth-client create"))
        .collect();
    assert_eq!(creates.len(), 1, "{calls}");
    assert!(creates[0].contains(
        "--type public --redirect-uris http://127.0.0.1:8765/callback --resources https://spike.example.com"
    ));
    // A list left `None` is left out; the refused updates never ran.
    let updates: Vec<&str> = calls
        .lines()
        .filter(|l| l.starts_with("neon-auth oauth-client update"))
        .collect();
    assert_eq!(updates.len(), 1, "{calls}");
    assert!(updates[0].contains("--redirect-uris http://127.0.0.1:8766/callback"));
    assert!(!updates[0].contains("--resources"), "{}", updates[0]);
    assert_eq!(
        calls
            .lines()
            .filter(|l| l.starts_with("neon-auth config oauth-server update"))
            .count(),
        2,
        "{calls}"
    );
    // Every Neon Auth verb names the branch.
    assert!(
        calls
            .lines()
            .filter(|l| l.starts_with("neon-auth"))
            .all(|l| l.contains("--project-id cold-pine-31940897 --branch")),
        "{calls}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn create_database_waits_for_the_new_database() {
    let dir = tempfile::tempdir().unwrap();
    let (stub, _) = stub_neon(dir.path(), false);
    let p = "cold-pine-31940897";
    let wait = DatabaseWait {
        attempts: 3,
        delay: Duration::ZERO,
    };

    // Refused twice, then served: created.
    let probe = Arc::new(StubProbe {
        refusals: 2,
        ..StubProbe::default()
    });
    let neon = stub.clone().with_database_probe(probe.clone(), wait);
    neon.create_database(p, "main", "mlflow").await.unwrap();
    let tried = probe.tried.lock().unwrap().clone();
    assert_eq!(tried.len(), 3);
    // Over the branch's direct (not pooled) connection.
    assert!(tried.iter().all(|u| !u.contains("-pooler")), "{tried:?}");

    // Never served: the last refusal is the error.
    let probe = Arc::new(StubProbe {
        refusals: 10,
        ..StubProbe::default()
    });
    let neon = stub.with_database_probe(probe, wait);
    let err = neon.create_database(p, "main", "mlflow").await.unwrap_err();
    match err {
        NeonError::DatabaseUnreachable {
            branch,
            database,
            reason,
        } => {
            assert_eq!((branch.as_str(), database.as_str()), ("main", "mlflow"));
            assert!(reason.contains("try 3"), "{reason}");
        }
        other => panic!("{other}"),
    }
}

#[tokio::test]
async fn the_fake_s_default_branch_can_be_named() {
    for name in ["main", "production"] {
        let neon = FakeNeon::with_default_branch("p", name);
        let branches = neon.branches("p").await.unwrap();
        assert_eq!(branches.len(), 1);
        assert!(branches[0].default && branches[0].name == name && branches[0].is(name));
        assert_eq!(branches[0].id, format!("br-{name}"));
        // A branch created without a parent comes from it.
        let child = create_owned_branch(&neon, "p", "dev", None, None, None)
            .await
            .unwrap();
        assert_eq!(child.parent_id.as_deref(), Some(&*format!("br-{name}")));
        assert!(!child.default);
    }
    assert_eq!(
        FakeNeon::new("p").branches("p").await.unwrap()[0].name,
        "main"
    );
}

#[tokio::test]
async fn the_fake_deploys_and_keeps_neon_auth_per_branch() {
    let neon = FakeNeon::new("p");
    let dir = PathBuf::from("/repo");
    let options = DeployOptions {
        dir: dir.clone(),
        ..DeployOptions::default()
    };
    neon.on_deploy(&[("unitycatalog", &["UC_SERVER_CONFIG_YAML"])]);
    neon.deploy("p", "main", &options).await.unwrap();
    assert_eq!(
        neon.function_env("p", "main", "unitycatalog")
            .await
            .unwrap(),
        Some(vec!["UC_SERVER_CONFIG_YAML".to_owned()])
    );
    assert_eq!(neon.function_env("p", "main", "authz").await.unwrap(), None);
    // A second --env adds to the env, as the CLI's does.
    neon.set_function_env(
        "p",
        "main",
        "unitycatalog",
        Path::new("/dist"),
        &[("UC_SERVER_KEK".into(), SecretValue::new("k"))],
    )
    .await
    .unwrap();
    assert_eq!(
        neon.function_env_names("main", "unitycatalog"),
        ["UC_SERVER_CONFIG_YAML", "UC_SERVER_KEK"]
    );
    let missing = neon
        .set_function_env("p", "main", "authz", Path::new("/dist"), &[])
        .await;
    assert!(matches!(missing, Err(NeonError::Failed { .. })));

    // Neon Auth: off until enabled; its verbs fail while it is off.
    assert_eq!(neon.neon_auth("p", "main").await.unwrap(), None);
    assert!(neon.oauth_server("p", "main").await.is_err());
    neon.enable_neon_auth("p", "main", "neondb").await.unwrap();
    assert!(neon.neon_auth("p", "main").await.unwrap().is_some());
    neon.add_auth_domain("p", "main", "https://web.example.com")
        .await
        .unwrap();
    neon.add_auth_domain("p", "main", "https://web.example.com")
        .await
        .unwrap();
    assert_eq!(
        neon.auth_domains("p", "main").await.unwrap(),
        ["https://web.example.com"]
    );
    neon.create_oauth_client(
        "p",
        "main",
        &NewOAuthClient {
            name: "cli".into(),
            redirect_uris: vec!["http://127.0.0.1:8765/callback".into()],
            resources: vec!["https://example.com".into()],
        },
    )
    .await
    .unwrap();
    let client = neon.oauth_clients("p", "main").await.unwrap().remove(0);
    neon.update_oauth_client(
        "p",
        "main",
        &client.client_id,
        &OAuthClientUpdate {
            resources: Some(vec!["https://uc.example.com".into()]),
            ..OAuthClientUpdate::default()
        },
    )
    .await
    .unwrap();
    let client = neon.oauth_clients("p", "main").await.unwrap().remove(0);
    assert_eq!(client.redirect_uris, ["http://127.0.0.1:8765/callback"]);
    assert_eq!(client.resources, ["https://uc.example.com"]);
    // Refused like the CLI's: nothing to change, then an unknown client.
    assert!(matches!(
        neon.update_oauth_client(
            "p",
            "main",
            &client.client_id,
            &OAuthClientUpdate::default()
        )
        .await,
        Err(NeonError::InvalidRequest(_))
    ));
    let change = OAuthClientUpdate {
        resources: Some(vec!["https://uc.example.com".into()]),
        ..OAuthClientUpdate::default()
    };
    assert!(matches!(
        neon.update_oauth_client("p", "main", "nope", &change).await,
        Err(NeonError::Failed { .. })
    ));

    // A child gets its parent's Neon Auth (on its own URL) and function env, as Neon's do.
    let child = create_owned_branch(&neon, "p", "child", Some("main"), None, None)
        .await
        .unwrap();
    let parent_url = neon.neon_auth("p", "main").await.unwrap().unwrap().base_url;
    let child_url = neon
        .neon_auth("p", "child")
        .await
        .unwrap()
        .unwrap()
        .base_url;
    assert_ne!(parent_url, child_url);
    assert_eq!(neon.auth_domains("p", "child").await.unwrap().len(), 1);
    assert_eq!(neon.function_env_names("child", "unitycatalog").len(), 2);

    let main = "br-main".to_owned();
    let calls = neon.calls();
    for call in [
        NeonCall::Deploy(main.clone(), dir),
        NeonCall::SetFunctionEnv(
            main.clone(),
            "unitycatalog".into(),
            vec!["UC_SERVER_KEK".into()],
        ),
        NeonCall::EnableNeonAuth(main.clone(), "neondb".into()),
        NeonCall::AddAuthDomain(main.clone(), "https://web.example.com".into()),
        NeonCall::CreateOAuthClient(main.clone(), "cli".into()),
        NeonCall::UpdateOAuthClient(main, client.client_id),
    ] {
        assert!(calls.contains(&call), "{call:?} in {calls:?}");
    }
    assert!(calls.contains(&NeonCall::CreateBranch(child.name)));
}

#[cfg(unix)]
#[tokio::test]
async fn signed_out_and_missing_cli_are_told_apart() {
    let dir = tempfile::tempdir().unwrap();
    let (neon, _) = stub_neon(dir.path(), true);
    assert!(matches!(
        neon.auth_status().await,
        Err(NeonError::NotAuthenticated(_))
    ));
    let missing = NeonCli::with_program(dir.path().join("no-such-neon"));
    assert!(matches!(
        missing.auth_status().await,
        Err(NeonError::NotInstalled)
    ));
}

/// Secrets from a map, as the keychain provider.
#[derive(Clone, Default)]
struct Keychain(Arc<std::sync::Mutex<BTreeMap<String, String>>>);

impl SecretProvider for Keychain {
    fn name(&self) -> &str {
        "keychain"
    }

    fn get(&self, key: &str) -> Result<SecretValue, SecretError> {
        self.0
            .lock()
            .unwrap()
            .get(key)
            .map(|v| SecretValue::new(v.clone()))
            .ok_or_else(|| SecretError::Missing {
                provider: "keychain".into(),
                key: key.into(),
            })
    }
}

/// What the `neon-hybrid` scenario needs of a branch.
fn requirements() -> NeonRequirements {
    let function = |module: &str, slug: &str| FunctionRequirement {
        module: ModuleId::from(module),
        slug: slug.into(),
        url_var: Some(format!("{}_FUNCTION_URL", slug.to_uppercase())),
        env: Default::default(),
        secrets: vec![],
    };
    NeonRequirements {
        databases: vec!["mlflow".into(), "omnigent".into()],
        buckets: vec!["mlflow".into()],
        functions: vec![
            function("headwaters", "headwaters"),
            function("olai-pdp", "authz"),
            function("unity-catalog-rs", "unitycatalog"),
        ],
        vars: vec!["NEON_S3_ENDPOINT".into(), "PGHOST".into()],
        ai_gateway: false,
    }
}

/// Bind to `branch`, keeping the credential's secret in `keychain` as the CLI would.
async fn bind_to(neon: &FakeNeon, branch: &str, keychain: &Keychain) -> NeonBinding {
    let (mut binding, credential) = bind(neon, "proj", branch, &requirements(), "trestle-inst")
        .await
        .unwrap();
    let credential = credential.expect("the plan uses storage");
    let key = format!("neon/{}", credential.token_id);
    keychain
        .0
        .lock()
        .unwrap()
        .insert(key.clone(), credential.secret_access_key.expose().into());
    binding.storage_credential = Some(StorageCredentialRef {
        token_id: credential.token_id,
        secret: SecretRef {
            provider: "keychain".into(),
            key,
        },
    });
    binding
}

#[tokio::test]
async fn binding_checks_functions_and_mints_a_credential_on_the_child() {
    let neon = FakeNeon::new("proj");
    // Nothing deployed yet: binding fails up front, naming every function.
    let err = bind(&neon, "proj", "main", &requirements(), "c")
        .await
        .unwrap_err();
    let NeonError::MissingFunctions { slugs, .. } = &err else {
        panic!("{err:?}");
    };
    assert_eq!(slugs, &["headwaters", "authz", "unitycatalog"]);
    assert!(err.to_string().contains("deploy it on the branch"), "{err}");

    neon.deploy_function("main", "unitycatalog");
    neon.deploy_function("main", "headwaters");
    neon.deploy_function("main", "authz");
    let parent_credential = neon
        .create_credential("proj", "main", "parent")
        .await
        .unwrap();
    let child = create_owned_branch(
        &neon,
        "proj",
        "dev",
        Some("main"),
        Some(expires_in(std::time::Duration::from_secs(3600))),
        Some("inst"),
    )
    .await
    .unwrap();
    assert!(child.is_owned() && child.expires_at.is_some());
    // The child inherits the parent's credentials; binding still mints one of its own.
    assert!(
        neon.credentials("dev")
            .contains(&parent_credential.token_id)
    );

    let keychain = Keychain::default();
    let binding = bind_to(&neon, "dev", &keychain).await;
    let minted = binding
        .storage_credential
        .as_ref()
        .unwrap()
        .token_id
        .clone();
    assert_ne!(minted, parent_credential.token_id);
    let calls = neon.calls();
    for call in [
        NeonCall::CreateDatabase(child.id.clone(), "mlflow".into()),
        NeonCall::CreateDatabase(child.id.clone(), "omnigent".into()),
        NeonCall::CreateBucket(child.id.clone(), "mlflow".into()),
        NeonCall::CreateCredential(child.id.clone(), minted.clone()),
    ] {
        assert!(calls.contains(&call), "{call:?} in {calls:?}");
    }
    // Binding again creates nothing twice.
    bind(&neon, "proj", "dev", &requirements(), "again")
        .await
        .unwrap();
    let databases = neon
        .calls()
        .iter()
        .filter(|c| matches!(c, NeonCall::CreateDatabase(..)))
        .count();
    assert_eq!(databases, 2);

    unbind(&neon, &binding).await.unwrap();
    assert!(!neon.credentials("dev").contains(&minted));
}

fn ctx(binding: &NeonBinding) -> SourceCtx {
    SourceCtx {
        instance: InstanceId("inst".into()),
        workspace: "demo".into(),
        environment: "dev".into(),
        revision: 1,
        config: serde_json::to_value(binding).unwrap(),
    }
}

#[tokio::test]
async fn the_overlay_has_postgres_storage_and_function_urls() {
    let neon = FakeNeon::new("proj");
    neon.deploy_function("main", "unitycatalog");
    neon.deploy_function("main", "headwaters");
    neon.deploy_function("main", "authz");
    let keychain = Keychain::default();
    let binding = bind_to(&neon, "main", &keychain).await;
    let source = NeonBranchSource::new(
        Arc::new(neon.clone()),
        SecretProviders::new().with(keychain.clone()),
    );
    assert_eq!(source.name(), NEON_SOURCE);
    let overlay = source.overlay(&ctx(&binding)).await.unwrap();

    assert_eq!(
        overlay.vars["PGHOST"],
        "ep-main.c-8.eu-central-1.aws.neon.tech"
    );
    assert_eq!(overlay.vars["PGUSER"], "neondb_owner");
    assert_eq!(overlay.vars["NEON_S3_REGION"], "eu-central-1");
    assert!(
        overlay.credentials["DATABASE_URL"]
            .expose()
            .contains("ep-main-pooler.")
    );
    assert!(
        !overlay.credentials["DATABASE_URL_UNPOOLED"]
            .expose()
            .contains("-pooler")
    );
    assert_eq!(
        overlay.endpoints["UNITYCATALOG_FUNCTION_URL"],
        "https://br-main-unitycatalog.compute.fake.neon.tech"
    );
    assert_eq!(
        overlay.endpoints["NEON_S3_ENDPOINT"],
        "https://br-main.storage.c-8.eu-central-1.aws.neon.tech"
    );
    let secret = keychain.0.lock().unwrap().values().next().unwrap().clone();
    assert_eq!(
        overlay.credentials["NEON_S3_SECRET_ACCESS_KEY"].expose(),
        secret
    );
    // Credentials never show in Debug.
    let debug = format!("{overlay:?}");
    assert!(
        !debug.contains(&secret) && !debug.contains("fake-password"),
        "{debug}"
    );

    // A function gone since binding is an error that names it.
    let mut stale = binding.clone();
    stale
        .functions
        .insert("rivers".into(), "RIVERS_FUNCTION_URL".into());
    let err = source.overlay(&ctx(&stale)).await.unwrap_err();
    assert!(err.reason.contains("`rivers`"), "{err}");
    // An instance bound to nothing is told so.
    let err = source
        .overlay(&SourceCtx {
            config: serde_json::Value::Null,
            ..ctx(&binding)
        })
        .await
        .unwrap_err();
    assert!(err.reason.contains("binding"), "{err}");
}

/// A plan that signs users in with the branch's Neon Auth (#509) reads its URLs.
fn neon_auth_requirements() -> NeonRequirements {
    let mut req = requirements();
    req.vars.extend([
        "NEON_AUTH_BASE_URL".to_owned(),
        "NEON_AUTH_JWKS_URL".to_owned(),
    ]);
    req
}

#[tokio::test]
async fn binding_a_neon_auth_plan_needs_neon_auth_on_the_branch() {
    let neon = FakeNeon::new("proj");
    for slug in ["unitycatalog", "headwaters", "authz"] {
        neon.deploy_function("main", slug);
    }
    // Binding never enables it: that is the release deploy's job.
    let err = bind(&neon, "proj", "main", &neon_auth_requirements(), "c")
        .await
        .unwrap_err();
    assert!(
        matches!(&err, NeonError::NoNeonAuth(b) if b == "main"),
        "{err:?}"
    );
    assert!(err.to_string().contains("trestle deploy"), "{err}");
    assert!(
        !neon
            .calls()
            .iter()
            .any(|c| matches!(c, NeonCall::EnableNeonAuth(..))),
        "binding enabled Neon Auth"
    );

    // Without the variables, a plan doesn't ask for it.
    let (binding, _) = bind(&neon, "proj", "main", &requirements(), "c")
        .await
        .unwrap();
    assert!(!binding.neon_auth);
    assert!(
        !serde_json::to_string(&binding)
            .unwrap()
            .contains("neon_auth"),
        "an unset flag stays out of the stored binding"
    );

    neon.enable_neon_auth("proj", "main", "neondb")
        .await
        .unwrap();
    let (binding, _) = bind(&neon, "proj", "main", &neon_auth_requirements(), "c")
        .await
        .unwrap();
    assert!(binding.neon_auth);
}

#[tokio::test]
async fn the_overlay_has_its_branch_neon_auth_urls() {
    let neon = FakeNeon::new("proj");
    for slug in ["unitycatalog", "headwaters", "authz"] {
        neon.deploy_function("main", slug);
    }
    neon.enable_neon_auth("proj", "main", "neondb")
        .await
        .unwrap();
    let auth = neon.neon_auth("proj", "main").await.unwrap().unwrap();
    let (mut binding, _) = bind(&neon, "proj", "main", &neon_auth_requirements(), "c")
        .await
        .unwrap();
    binding.storage_credential = None;
    let source = NeonBranchSource::new(Arc::new(neon.clone()), SecretProviders::new());
    let overlay = source.overlay(&ctx(&binding)).await.unwrap();
    assert_eq!(overlay.endpoints[NEON_AUTH_BASE_URL_VAR], auth.base_url);
    assert_eq!(
        overlay.endpoints[NEON_AUTH_JWKS_URL_VAR],
        format!("{}/.well-known/jwks.json", auth.base_url)
    );

    // Each branch has its own Neon Auth: a child's URLs are the child's.
    let child = create_owned_branch(&neon, "proj", "rev-2", Some("main"), None, None)
        .await
        .unwrap();
    neon.enable_neon_auth("proj", &child.id, "neondb")
        .await
        .unwrap();
    let child_binding = NeonBinding {
        branch: child.id.clone(),
        branch_name: child.name.clone(),
        functions: BTreeMap::new(),
        ..binding.clone()
    };
    let child_overlay = source.overlay(&ctx(&child_binding)).await.unwrap();
    assert_ne!(
        child_overlay.endpoints[NEON_AUTH_BASE_URL_VAR],
        overlay.endpoints[NEON_AUTH_BASE_URL_VAR]
    );

    // Disabled since binding: an error that says so.
    neon.disable_neon_auth("main");
    let err = source.overlay(&ctx(&binding)).await.unwrap_err();
    assert!(err.reason.contains("no Neon Auth"), "{err}");
}

#[tokio::test]
async fn only_owned_branches_are_reset_or_deleted() {
    let neon = FakeNeon::from_fixtures("proj", &fixtures()).unwrap();
    // The spike's default branch (`production`) wasn't made by trestle; its `spike-a` was.
    let err = delete_owned_branch(&neon, "proj", "production")
        .await
        .unwrap_err();
    assert!(matches!(err, NeonError::NotOwned(_)), "{err:?}");
    assert!(matches!(
        reset_owned_branch(&neon, "proj", "production").await,
        Err(NeonError::NotOwned(_))
    ));
    let functions = neon.functions("proj", "production").await.unwrap();
    assert_eq!(functions[0].slug, "spikefn");

    let child = create_owned_branch(&neon, "proj", "mine", Some("production"), None, None)
        .await
        .unwrap();
    reset_owned_branch(&neon, "proj", "mine").await.unwrap();
    delete_owned_branch(&neon, "proj", &child.id).await.unwrap();
    assert!(
        neon.branches("proj")
            .await
            .unwrap()
            .iter()
            .all(|b| b.name != "mine")
    );
    assert!(matches!(
        delete_owned_branch(&neon, "proj", "mine").await,
        Err(NeonError::NoSuchBranch(_))
    ));
}

#[tokio::test]
async fn a_hybrid_instance_runs_on_its_branch() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("state.db")).unwrap());
    let ws = store.create_workspace("demo", false).unwrap();
    let scenario = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/scenarios/neon-hybrid");
    let mut draft: Draft = read_env_dir(&scenario).unwrap();
    // The release pin stays: the revision carries the release manifest beside it.
    assert!(draft.release_manifest.is_some());
    let release = draft.manifest.context.neon_release.take();
    draft.manifest.context = Default::default();
    draft.manifest.context.neon_release = release;
    // MLflow's AI Gateway calls the branch's.
    draft
        .manifest
        .selection
        .knob_overrides
        .entry(ModuleId::from("mlflow"))
        .or_default()
        .insert("upstream".into(), "neon".into());
    let environment = store.create_environment(&ws.id, "dev", draft).unwrap();
    store.commit_draft(&environment.id).unwrap();
    let instance = store.create_instance(&environment.id, 1).unwrap().id;

    let neon = FakeNeon::new("proj");
    neon.deploy_function("main", "unitycatalog");
    neon.deploy_function("main", "headwaters");
    neon.deploy_function("main", "authz");
    neon.set_ai_gateway("main", true);
    // The gateway signs users in with the branch's Neon Auth (#509).
    neon.enable_neon_auth("proj", "main", "neondb")
        .await
        .unwrap();
    let keychain = Keychain::default();
    let mut binding = bind_to(&neon, "main", &keychain).await;
    binding.neon_auth = true;
    let ai = bind_ai_gateway(&neon, &binding, "trestle-inst-ai-gateway")
        .await
        .unwrap();
    keychain
        .0
        .lock()
        .unwrap()
        .insert("neon/ai".into(), ai.token.expose().into());
    binding.ai_gateway_credential = Some(CredentialRef {
        token_id: ai.token_id,
        secret: SecretRef {
            provider: "keychain".into(),
            key: "neon/ai".into(),
        },
    });
    // The passphrase MLflow requires, as one of the instance's variables.
    keychain
        .0
        .lock()
        .unwrap()
        .insert("kek".into(), "kek-from-keychain".into());
    let mut overrides = VarSet::new();
    overrides.set(
        "MLFLOW_CRYPTO_KEK_PASSPHRASE",
        VarValue::Secret(SecretRef {
            provider: "keychain".into(),
            key: "kek".into(),
        }),
    );
    // The gateway's Neon Auth client (its deploy step registers it) and its cookie key.
    overrides.set(
        "NEON_AUTH_CLIENT_ID",
        VarValue::Literal("gateway-client".into()),
    );
    for (var, key, value) in [
        (
            "NEON_AUTH_CLIENT_SECRET",
            "oidc-secret",
            "client-secret-from-keychain",
        ),
        (
            "NEON_AUTH_COOKIE_KEY",
            "oidc-cookie",
            "cookie-key-from-keychain",
        ),
    ] {
        keychain.0.lock().unwrap().insert(key.into(), value.into());
        overrides.set(
            var,
            VarValue::Secret(SecretRef {
                provider: "keychain".into(),
                key: key.into(),
            }),
        );
    }
    store.set_overrides(&instance, &overrides).unwrap();
    store
        .set_sources(
            &instance,
            &[
                SourceBinding::new(NEON_SOURCE)
                    .with_config(serde_json::to_value(&binding).unwrap()),
            ],
        )
        .unwrap();

    let engine = FakeEngine::new();
    let providers = SecretProviders::new().with(keychain.clone());
    let instances = Instances::new(Arc::clone(&store), engine.clone(), dir.path())
        .with_providers(providers.clone())
        .with_source(NeonBranchSource::new(Arc::new(neon.clone()), providers))
        .without_port_probe();

    let effective = instances.effective_env(&instance).await.unwrap();
    let vars = effective.vars();
    assert_eq!(vars["PGHOST"].provenance, Layer::Source(NEON_SOURCE.into()));
    assert_eq!(
        vars["UNITY_CATALOG_URL"].value.expose(),
        "https://br-main-unitycatalog.compute.fake.neon.tech/api/2.1/unity-catalog"
    );
    assert!(vars["NEON_S3_SECRET_ACCESS_KEY"].value.is_secret());
    assert!(vars[AI_GATEWAY_TOKEN_VAR].value.is_secret());
    assert_eq!(
        vars[AI_GATEWAY_BASE_URL_VAR].value.expose(),
        "https://br-main-api.ai.c-8.eu-central-1.aws.neon.tech"
    );
    let issuer = neon
        .neon_auth("proj", "main")
        .await
        .unwrap()
        .unwrap()
        .base_url;
    assert_eq!(vars[NEON_AUTH_BASE_URL_VAR].value.expose(), issuer);
    assert_eq!(
        vars[NEON_AUTH_BASE_URL_VAR].provenance,
        Layer::Source(NEON_SOURCE.into())
    );

    let started = instances.start(&instance).await.unwrap();
    // The gateway verifies the branch's tokens, with the client registered for it.
    let envoy = std::fs::read_to_string(started.dir.join("modules/envoy/envoy.yaml")).unwrap();
    assert!(envoy.contains(&format!("issuer: \"{issuer}\"")), "{envoy}");
    assert!(envoy.contains("client_id: \"gateway-client\""), "{envoy}");
    // Nothing of the functions runs locally, and no credential lands in the tree.
    let compose = std::fs::read_to_string(started.dir.join("compose.yaml")).unwrap();
    assert!(!compose.contains("unity-catalog-rs") && !compose.contains("headwaters"));
    // Planned with the revision's release manifest, as `env render` plans it: the deploy
    // repository pins the release and runs its functions.
    let config = std::fs::read_to_string(started.dir.join("neon/deploy.toml")).unwrap();
    assert!(
        config.contains(r#"functions = ["headwaters", "authz", "unitycatalog"]"#)
            && config.contains("version = \"0.0.8\""),
        "{config}"
    );
    let stored = keychain.0.lock().unwrap().clone();
    let secret = stored
        .iter()
        .find(|(k, _)| k.starts_with("neon/nak"))
        .map(|(_, v)| v.clone())
        .unwrap();
    let token = stored["neon/ai"].clone();
    for entry in walkdir(&started.dir) {
        let text = std::fs::read_to_string(&entry).unwrap_or_default();
        for value in [
            &secret,
            &token,
            &stored["kek"],
            &stored["oidc-secret"],
            &stored["oidc-cookie"],
        ] {
            assert!(!text.contains(value.as_str()), "{}", entry.display());
        }
        assert!(!text.contains("fake-password"), "{}", entry.display());
    }
    let Some(FakeCall::Up { env, .. }) = engine.calls().into_iter().next() else {
        panic!("no up");
    };
    assert_eq!(env["NEON_S3_SECRET_ACCESS_KEY"], secret);
    assert_eq!(env[AI_GATEWAY_TOKEN_VAR], token);
    assert_eq!(env["MLFLOW_CRYPTO_KEK_PASSPHRASE"], "kek-from-keychain");
    // The gateway reads its client secret and cookie key from Compose's environment.
    assert_eq!(
        env["NEON_AUTH_CLIENT_SECRET"],
        "client-secret-from-keychain"
    );
    assert_eq!(env["NEON_AUTH_COOKIE_KEY"], "cookie-key-from-keychain");

    // Neon down (signed out): the instance still stops.
    neon.set_signed_in(false);
    instances.stop(&instance, false).await.unwrap();
    assert!(engine.projects().is_empty());
    neon.set_signed_in(true);

    // A revision whose release manifest doesn't fit its pin doesn't plan, as `env render`
    // refuses it.
    let mut other = store.environment(&environment.id).unwrap().draft;
    other
        .manifest
        .context
        .neon_release
        .as_mut()
        .unwrap()
        .version = "0.0.9".into();
    store.update_draft(&environment.id, &other).unwrap();
    store.commit_draft(&environment.id).unwrap();
    let mismatched = store.create_instance(&environment.id, 2).unwrap().id;
    store.set_overrides(&mismatched, &overrides).unwrap();
    store
        .set_sources(
            &mismatched,
            &[
                SourceBinding::new(NEON_SOURCE)
                    .with_config(serde_json::to_value(&binding).unwrap()),
            ],
        )
        .unwrap();
    let err = instances.effective_env(&mismatched).await.unwrap_err();
    assert!(err.to_string().contains("pins v0.0.9"), "{err}");
}

fn walkdir(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(walkdir(&path));
        } else {
            out.push(path);
        }
    }
    out
}

#[tokio::test]
async fn the_ai_gateway_binds_only_where_enabled_and_is_revoked_with_the_rest() {
    let neon = FakeNeon::new("proj");
    neon.deploy_function("main", "unitycatalog");
    neon.deploy_function("main", "headwaters");
    neon.deploy_function("main", "authz");
    let keychain = Keychain::default();
    let mut binding = bind_to(&neon, "main", &keychain).await;
    // Trestle never enables it (it needs a paid plan): a disabled gateway is an error.
    let err = bind_ai_gateway(&neon, &binding, "c-ai").await.unwrap_err();
    assert!(
        matches!(err, NeonError::NoAiGateway(ref b) if b == "main"),
        "{err:?}"
    );
    assert!(err.to_string().contains("paid Neon plan"));

    neon.set_ai_gateway("main", true);
    let ai = bind_ai_gateway(&neon, &binding, "c-ai").await.unwrap();
    assert!(ai.token.expose().starts_with("nt_fake_"));
    assert!(!format!("{ai:?}").contains(ai.token.expose()));
    keychain
        .0
        .lock()
        .unwrap()
        .insert("neon/ai".into(), ai.token.expose().into());
    binding.ai_gateway_credential = Some(CredentialRef {
        token_id: ai.token_id.clone(),
        secret: SecretRef {
            provider: "keychain".into(),
            key: "neon/ai".into(),
        },
    });
    // The binding round-trips through its stored JSON.
    let json = serde_json::to_value(&binding).unwrap();
    assert_eq!(
        serde_json::from_value::<NeonBinding>(json).unwrap(),
        binding
    );

    let source = NeonBranchSource::new(
        Arc::new(neon.clone()),
        SecretProviders::new().with(keychain.clone()),
    );
    let overlay = source.overlay(&ctx(&binding)).await.unwrap();
    assert_eq!(
        overlay.endpoints[AI_GATEWAY_BASE_URL_VAR],
        "https://br-main-api.ai.c-8.eu-central-1.aws.neon.tech"
    );
    assert_eq!(
        overlay.credentials[AI_GATEWAY_TOKEN_VAR].expose(),
        ai.token.expose()
    );
    assert!(!format!("{overlay:?}").contains(ai.token.expose()));

    // Disabled since binding: the overlay says so.
    neon.set_ai_gateway("main", false);
    let err = source.overlay(&ctx(&binding)).await.unwrap_err();
    assert!(err.reason.contains("AI Gateway"), "{err}");

    // Unbinding revokes both credentials.
    assert_eq!(neon.credentials("main").len(), 2);
    unbind(&neon, &binding).await.unwrap();
    assert!(neon.credentials("main").is_empty());
}

#[tokio::test]
async fn the_team_state_database_is_created_once_on_the_default_branch() {
    use olai_stack_runtime::neon::{
        STATE_DATABASE, prepare_state_database, state_location, state_url,
    };
    use olai_stack_state::RemoteLocation;

    let neon = FakeNeon::new("p-1");
    let (location, url) = prepare_state_database(&neon, "p-1", None).await.unwrap();
    assert_eq!(location, state_location("p-1", None));
    assert_eq!(
        location,
        RemoteLocation::Neon {
            org: None,
            project: "p-1".into(),
            branch: None,
            database: STATE_DATABASE.into(),
        }
    );
    assert!(
        url.expose().contains("/trestle_state?") && url.expose().contains("ep-main"),
        "a direct connection to the default branch's state database"
    );
    assert!(!url.expose().contains("-pooler"));
    assert_eq!(
        neon.calls(),
        [NeonCall::CreateDatabase(
            "br-main".into(),
            STATE_DATABASE.into()
        )]
    );

    // Again: nothing to create; the location resolves to the same database.
    prepare_state_database(&neon, "p-1", Some("main"))
        .await
        .unwrap();
    assert_eq!(neon.calls().len(), 1);
    assert_eq!(
        state_url(&neon, &state_location("p-1", Some("br-main")))
            .await
            .unwrap(),
        url
    );

    // An unknown branch, and no login.
    assert!(matches!(
        prepare_state_database(&neon, "p-1", Some("nope")).await,
        Err(olai_stack_runtime::neon::StateError::Neon(
            NeonError::NoSuchBranch(_)
        ))
    ));
    neon.set_signed_in(false);
    assert!(matches!(
        state_url(&neon, &location).await,
        Err(olai_stack_runtime::neon::StateError::Neon(
            NeonError::NotAuthenticated(_)
        ))
    ));
}
