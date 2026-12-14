//! The store-backed commands (`ws`, `env create …`, `var`, `up`/`down`/`ps`/`health`) through
//! the real binary, each test in a `TRESTLE_HOME` of its own, on the fake engine and keychain
//! (feature `test-engine`).

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use serde_json::Value;

/// A trestle home with a fake Docker and keychain.
struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        let home = Home {
            dir: tempfile::tempdir().unwrap(),
        };
        home.write_neon_stub();
        home
    }

    /// A `neon` that answers for project `proj` (branches `main`, the project's default, and
    /// `demo-dev-r1`, made by trestle) and logs every call to `neon.log`. Every test runs with
    /// it, so the real Neon CLI is never called.
    fn write_neon_stub(&self) {
        let fx = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../stack-runtime/tests/fixtures/neon/9.11.2");
        let branch = |id: &str, name: &str, default: bool| {
            format!(
                r#"{{"id":"{id}","name":"{name}","parent_id":null,"default":{default},"expires_at":null}}"#
            )
        };
        let branches = format!(
            r#"{{"branches":[{},{}],"annotations":{{"br-new-1":{{"value":{{"trestle.owner":"trestle"}}}}}}}}"#,
            branch("br-main", "main", true),
            branch("br-new-1", "demo-dev-r1", false)
        );
        let functions = r#"[{"slug":"unitycatalog","invocation_url":"https://br-main-unitycatalog.compute.example.neon.tech/"},{"slug":"headwaters","invocation_url":"https://br-main-headwaters.compute.example.neon.tech/"},{"slug":"authz","invocation_url":"https://br-main-authz.compute.example.neon.tech/"}]"#;
        let script = format!(
            r#"#!/bin/sh
echo "$*" >> "{log}"
case "$*" in
  "me "*) cat "{fx}/me.json" ;;
  api\ */storage*) cat "{fx}/api-storage.json" ;;
  "api "*) echo '{branches}' ;;
  "branches create"*) echo '{{"branch":{created}}}' ;;
  "branches delete"*|"branches reset"*) echo '{{}}' ;;
  connection-string*) cat "{fx}/cs-extended.json" ;;
  "functions list"*) echo '{functions}' ;;
  "buckets list"*) echo '[]' ;;
  "buckets create"*) echo 'Bucket created' ;;
  "databases list"*) cat "{fx}/databases-list.json" ;;
  "databases create"*) echo '{{}}' ;;
  "credentials create"*) cat "{fx}/credentials-create.json" ;;
  "credentials revoke"*) echo '{{}}' ;;
  "neon-auth status"*) cat "{fx}/neon-auth-status.json" ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#,
            log = self.path("neon.log").display(),
            fx = fx.display(),
            created = branch("br-new-1", "demo-dev-r1", false),
        );
        let path = self.path("neon");
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// Every call the stub `neon` got.
    fn neon_calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.path("neon.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::cargo_bin("trestle").unwrap();
        cmd.args(args)
            .current_dir(self.dir.path())
            .env("TRESTLE_HOME", self.path("home"))
            .env("TRESTLE_FAKE_ENGINE", self.path("engine.json"))
            .env("TRESTLE_FAKE_KEYCHAIN", self.path("keychain.json"))
            .env("NEON_CLI", self.path("neon"))
            // Nothing serves the stub's databases: don't wait for them.
            .env("NEON_DATABASE_WAIT", "0")
            // MLflow's key passphrase, which its module requires.
            .env("MLFLOW_CRYPTO_KEK_PASSPHRASE", "state-cli-passphrase")
            // The Neon Auth client the hybrid environment's gateway signs users in with, and
            // its cookie key, which `neon-auth` requires.
            .env("NEON_AUTH_CLIENT_ID", "state-cli-client")
            .env("NEON_AUTH_CLIENT_SECRET", "state-cli-client-secret")
            .env("NEON_AUTH_COOKIE_KEY", "state-cli-cookie-key")
            .env_remove("TRESTLE_LOG")
            .env_remove("TRESTLE_RELEASE_WEB_ORIGIN");
        cmd
    }

    /// Run, expect success, return stdout.
    fn ok(&self, args: &[&str]) -> String {
        let out = self.cmd(args).output().unwrap();
        assert!(
            out.status.success(),
            "trestle {args:?} failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    /// Run with `stdin`, expect success.
    fn ok_with_stdin(&self, args: &[&str], stdin: &str) -> String {
        let out = self.cmd(args).write_stdin(stdin).output().unwrap();
        assert!(
            out.status.success(),
            "trestle {args:?} failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    /// Run, expect a JSON document of `kind`, return its data.
    fn json(&self, args: &[&str], kind: &str) -> Value {
        let doc: Value = serde_json::from_str(&self.ok(args)).unwrap();
        assert_eq!(doc["version"], 1, "{doc}");
        assert_eq!(doc["kind"], kind, "{doc}");
        doc["data"].clone()
    }

    /// Run, expect failure, return stderr.
    fn fails(&self, args: &[&str]) -> String {
        let out = self.cmd(args).output().unwrap();
        assert!(
            !out.status.success(),
            "trestle {args:?} succeeded:\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
        String::from_utf8(out.stderr).unwrap()
    }

    /// The projects the fake engine runs.
    fn projects(&self) -> Vec<String> {
        match std::fs::read_to_string(self.path("engine.json")) {
            Ok(text) => serde_json::from_str(&text).unwrap(),
            Err(_) => Vec::new(),
        }
    }

    /// The fake keychain.
    fn keychain(&self) -> serde_json::Map<String, Value> {
        match std::fs::read_to_string(self.path("keychain.json")) {
            Ok(text) => serde_json::from_str(&text).unwrap(),
            Err(_) => Default::default(),
        }
    }

    /// The one keychain key that matches `pattern`.
    fn keychain_key(&self, pattern: &str) -> String {
        let re = regex::Regex::new(pattern).unwrap();
        let keys: Vec<String> = self
            .keychain()
            .keys()
            .filter(|k| re.is_match(k))
            .cloned()
            .collect();
        assert_eq!(keys.len(), 1, "{pattern}: {keys:?}");
        keys[0].clone()
    }
}

/// A store id (a UUID), as a regex.
const ID: &str = "[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}";

/// `demo` (meshed) with `dev` committed once: Unity Catalog and what it needs.
fn demo(home: &Home) {
    home.ok(&["ws", "create", "demo", "--mesh"]);
    home.ok(&["env", "create", "demo/dev", "--select", "unity-catalog-oss"]);
    home.ok(&["env", "commit", "demo/dev"]);
}

#[test]
fn workspaces_are_created_listed_shown_and_removed() {
    let home = Home::new();
    assert_eq!(
        home.json(&["ws", "list", "--json"], "workspaces"),
        serde_json::json!([])
    );
    demo(&home);
    home.ok(&["ws", "create", "other"]);
    let err = home.fails(&["ws", "create", "demo"]);
    assert!(err.contains("demo"), "{err}");
    let err = home.fails(&["ws", "create", "Bad_Name"]);
    assert!(err.contains("Bad_Name"), "{err}");

    insta::assert_json_snapshot!(
        "ws_list",
        home.json(&["ws", "list", "--json"], "workspaces")
    );
    insta::assert_json_snapshot!(
        "ws_show",
        home.json(&["ws", "show", "demo", "--json"], "workspace")
    );

    let err = home.fails(&["ws", "show", "nope"]);
    assert!(
        err.contains("no workspace `nope`") && err.contains("demo, other"),
        "{err}"
    );

    home.ok(&["ws", "rm", "other"]);
    let names: Vec<Value> = home
        .json(&["ws", "list", "--json"], "workspaces")
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].clone())
        .collect();
    assert_eq!(names, ["demo"]);
}

#[test]
fn the_draft_is_edited_committed_and_diffed() {
    let home = Home::new();
    demo(&home);

    home.ok(&["env", "add-module", "demo/dev", "mlflow"]);
    home.ok(&["env", "set-knob", "demo/dev", "mlflow.log_level=debug"]);
    let err = home.fails(&["env", "add-module", "demo/dev", "no-such-module"]);
    assert!(err.contains("no-such-module"), "{err}");
    let err = home.fails(&["env", "remove-module", "demo/dev", "jaeger"]);
    assert!(err.contains("not selected"), "{err}");
    let err = home.fails(&["env", "add-module", "demo/dev@1", "jaeger"]);
    assert!(err.contains("immutable"), "{err}");

    // The failed edits left the draft as it was.
    let draft = home.json(&["env", "show", "demo/dev", "--json"], "environment");
    assert_eq!(draft["revision"], "draft");
    assert!(
        draft["modules"]
            .as_array()
            .unwrap()
            .contains(&"mlflow".into())
    );
    assert!(
        !draft["modules"]
            .as_array()
            .unwrap()
            .contains(&"no-such-module".into())
    );
    assert_eq!(draft["knobs"]["mlflow"]["log_level"], "debug");

    let diff = home.ok(&["env", "diff", "demo/dev"]);
    assert!(
        diff.contains("--- r1/env.toml") && diff.contains("+++ draft/env.toml"),
        "{diff}"
    );
    assert!(diff.contains("+    \"mlflow\","), "{diff}");

    assert!(
        home.ok(&["env", "commit", "demo/dev", "-m", "add mlflow"])
            .contains("r2")
    );
    assert!(
        home.ok(&["env", "commit", "demo/dev"])
            .contains("nothing to commit")
    );
    let revisions = home.ok(&["env", "revisions", "demo/dev"]);
    assert!(revisions.contains("      add mlflow"), "{revisions}");
    assert!(
        home.ok(&["env", "diff", "demo/dev"])
            .contains("are the same")
    );
    let diff = home.ok(&["env", "diff", "demo/dev@1", "--to", "2"]);
    assert!(
        diff.contains("--- r1/env.toml") && diff.contains("+++ r2/env.toml"),
        "{diff}"
    );

    insta::assert_json_snapshot!(
        "env_revisions",
        home.json(&["env", "revisions", "demo/dev", "--json"], "revisions"),
        { "[].digest" => "[digest]", "[].created_at" => "[time]" }
    );
    insta::assert_json_snapshot!(
        "env_show_r1",
        home.json(&["env", "show", "demo/dev@1", "--json"], "environment"),
        { ".digest" => "[digest]" }
    );

    // A revision exports as an environment directory that renders on its own.
    home.ok(&["env", "export", "demo/dev@1", "out/dev"]);
    let toml = std::fs::read_to_string(home.path("out/dev/env.toml")).unwrap();
    assert!(
        toml.contains("unity-catalog-oss") && !toml.contains("mlflow"),
        "{toml}"
    );
    home.ok(&["env", "render", "out/dev"]);
    assert!(home.path("out/dev/compose.yaml").is_file());

    home.ok(&["env", "rm", "demo/dev"]);
    assert!(
        home.fails(&["env", "show", "demo/dev"])
            .contains("no environment `dev`")
    );
}

#[test]
fn vars_go_to_their_scope_and_secrets_to_the_keychain() {
    let home = Home::new();
    demo(&home);

    home.ok(&["var", "set", "demo", "REGION=eu"]);
    home.ok(&["var", "set", "demo/dev", "LOG=info", "EMPTY="]);
    home.ok_with_stdin(&["var", "set", "demo/dev", "--secret", "TOKEN"], "s3cr3t\n");
    home.ok(&["var", "set", "demo/dev", "--draft", "FEATURE=on"]);
    home.ok_with_stdin(
        &["var", "set", "demo/dev", "--draft", "--secret", "DRAFT_PW"],
        "pw",
    );

    // Keychain keys are built from the environment's id, not its name.
    let token = home.keychain_key(&format!("^{ID}/TOKEN$"));
    let draft_pw = home.keychain_key(&format!("^{ID}@r2/DRAFT_PW$"));
    assert_eq!(home.keychain()[&token], "s3cr3t");
    assert_eq!(home.keychain()[&draft_pw], "pw");
    insta::assert_json_snapshot!(
        "var_list_env",
        home.json(&["var", "list", "demo/dev", "--json"], "vars"),
        { "[].secret.key" => insta::dynamic_redaction(|value, _| {
            let re = regex::Regex::new(ID).unwrap();
            re.replace(value.as_str().unwrap(), "[id]").into_owned()
        }) }
    );
    let ws_vars = home.json(&["var", "list", "demo", "--json"], "vars");
    assert_eq!(ws_vars[0]["value"], "eu");
    // Revision 1 carries none of the draft's vars.
    assert_eq!(
        home.json(&["var", "list", "demo/dev@1", "--json"], "vars"),
        serde_json::json!([])
    );

    // A secret is never taken from the command line, a revision never changes, and the
    // draft scope needs an environment.
    assert!(
        home.fails(&["var", "set", "demo/dev", "--secret", "TOKEN=x"])
            .contains("stdin")
    );
    assert!(
        home.fails(&["var", "set", "demo/dev@1", "X=1"])
            .contains("immutable")
    );
    assert!(
        home.fails(&["var", "set", "demo", "--draft", "X=1"])
            .contains("environment")
    );
    assert!(
        home.fails(&["var", "set", "demo", "1X=1"])
            .contains("not a variable name")
    );

    // Committing freezes the draft's secret reference into r2; unsetting it from the draft
    // keeps the keychain entry r2 still uses.
    home.ok(&["env", "commit", "demo/dev"]);
    home.ok(&["var", "unset", "demo/dev", "--draft", "DRAFT_PW"]);
    assert!(home.keychain().contains_key(&draft_pw));
    // An environment secret nothing else uses goes with its var.
    home.ok(&["var", "unset", "demo/dev", "TOKEN"]);
    assert!(!home.keychain().contains_key(&token));

    // Removing the workspace takes its keychain entries along.
    home.ok(&["ws", "rm", "demo"]);
    assert!(home.keychain().is_empty(), "{:?}", home.keychain());
}

#[test]
fn revisions_run_side_by_side_as_instances() {
    let home = Home::new();
    demo(&home);
    home.ok_with_stdin(&["var", "set", "demo/dev", "--secret", "TOKEN"], "s3cr3t");
    home.ok(&["env", "add-module", "demo/dev", "jaeger"]);

    let up = home.ok(&["up", "demo/dev"]);
    assert!(up.contains("demo_dev_r1"), "{up}");
    home.ok(&["env", "commit", "demo/dev"]);
    home.ok(&["up", "demo/dev@2"]);
    assert_eq!(home.projects(), ["demo_dev_r1", "demo_dev_r2"]);
    // `up` again is idempotent: the same instance.
    home.ok(&["up", "demo/dev@1"]);

    insta::assert_json_snapshot!(
        "ps",
        home.json(&["ps", "--json"], "instances"),
        { "[].instance" => "[id]" }
    );
    let health = home.json(&["health", "demo/dev@2", "--json"], "health");
    assert_eq!(health["project"], "demo_dev_r2");
    assert!(
        !health["services"].as_object().unwrap().is_empty(),
        "{health}"
    );

    // The effective environment shows where each variable comes from, secrets masked.
    let effective = home.json(
        &["env", "show", "demo/dev@1", "--effective", "--json"],
        "effective_env",
    );
    let token = &effective["vars"]["TOKEN"];
    assert_eq!(token["secret"], true);
    assert_ne!(token["value"], "s3cr3t");
    assert_eq!(token["provenance"]["layer"], "environment_vars");
    assert_eq!(
        effective["vars"]["COMPOSE_PROJECT_NAME"]["value"],
        "demo_dev_r1"
    );
    assert!(!effective.to_string().contains("s3cr3t"));

    // An environment with a running instance isn't deleted by accident.
    assert!(home.fails(&["env", "rm", "demo/dev"]).contains("--force"));

    home.ok(&["down", "demo/dev@1"]);
    assert_eq!(home.projects(), ["demo_dev_r2"]);
    let ps = home.json(&["ps", "demo/dev", "--json"], "instances");
    assert_eq!(ps[0]["desired"], "stopped");
    assert_eq!(ps[1]["desired"], "running");

    home.ok(&["down", "demo", "--rm"]);
    assert!(home.projects().is_empty());
    assert_eq!(
        home.json(&["ps", "--json"], "instances"),
        serde_json::json!([])
    );
    assert!(home.fails(&["health", "demo/dev"]).contains("no instance"));
}

#[test]
fn services_lists_each_service_by_its_key_and_root() {
    let home = Home::new();
    demo(&home);
    home.ok(&["env", "add-module", "demo/dev", "mlflow"]);
    home.ok(&["env", "commit", "demo/dev"]);
    let err = home.fails(&["services", "demo/dev"]);
    assert!(
        err.contains("no instance") && err.contains("trestle up"),
        "{err}"
    );
    home.ok(&["up", "demo/dev"]);

    let doc = home.json(&["services", "demo/dev", "--json"], "services");
    assert_eq!(doc["project"], "demo_dev_r2");
    assert_eq!(doc["from"], "host");
    let services = doc["services"].as_array().unwrap();
    let service = |key: &str| {
        services
            .iter()
            .find(|s| s["key"] == key)
            .unwrap_or_else(|| panic!("no {key} in {doc}"))
            .clone()
    };
    // By the API it serves, at the gateway root, where its clients send their own paths.
    let uc = service("unity-catalog");
    assert_eq!(uc["placement"], "local");
    assert!(
        uc["url"].as_str().unwrap().starts_with("http://localhost:"),
        "{uc}"
    );
    assert!(services.iter().all(|s| s["key"] != "unity-catalog-oss"));
    // MLflow's UI is on the instance's own host name.
    let mlflow = service("mlflow");
    assert!(
        mlflow["url"].as_str().unwrap().ends_with("/mlflow/"),
        "{mlflow}"
    );
    assert!(
        mlflow["ui"]
            .as_str()
            .unwrap()
            .starts_with("http://demo-dev-r2.localhost:"),
        "{mlflow}"
    );

    // From a container on the instance's network: the gateway's service, no UIs.
    let inside = home.json(
        &["services", "demo/dev", "--from", "container", "--json"],
        "services",
    );
    assert_eq!(inside["from"], "container");
    for s in inside["services"].as_array().unwrap() {
        assert!(
            s["url"].as_str().unwrap().starts_with("http://envoy:"),
            "{s}"
        );
        assert!(s.get("ui").is_none(), "{s}");
    }

    let human = home.ok(&["services", "demo/dev"]);
    assert!(human.starts_with("KEY"), "{human}");
    assert!(
        human.contains("unity-catalog") && human.contains("ui: http://demo-dev-r2.localhost:"),
        "{human}"
    );

    // A stopped instance keeps its slot, so its roots; a removed one has none.
    home.ok(&["down", "demo", "--rm"]);
    assert!(
        home.fails(&["services", "demo/dev"])
            .contains("no instance")
    );
}

/// What `up`, `ps`, `health`, `logs` and `down` print for a person, pinned so the runner
/// behind them can change without their output changing.
#[test]
fn the_run_commands_print_the_same_for_a_person() {
    let home = Home::new();
    demo(&home);
    home.ok(&["env", "add-module", "demo/dev", "jaeger"]);
    home.ok(&["env", "commit", "demo/dev"]);
    let mut out = String::new();
    for args in [
        &["ps"][..],
        &["up", "demo/dev@1"],
        &["up", "demo/dev"],
        &["ps"],
        &["ps", "demo/dev@2"],
        &["health", "demo/dev"],
        &["logs", "demo/dev@1"],
        &["logs", "demo/dev", "--tail", "5", "-s", "app"],
        &["down", "demo/dev@1"],
        &["down", "demo/dev@1"],
        &["health", "demo/dev@1"],
        &["down", "demo", "--rm"],
        &["down", "demo"],
        &["ps"],
    ] {
        out.push_str(&format!("$ trestle {}\n{}", args.join(" "), home.ok(args)));
    }
    insta::assert_snapshot!("run_commands", out);
}

#[test]
fn environments_and_workspaces_are_renamed_once_no_instance_is_left() {
    let home = Home::new();
    demo(&home);
    home.ok_with_stdin(&["var", "set", "demo/dev", "--secret", "TOKEN"], "s3cr3t");
    home.ok(&["up", "demo/dev"]);

    // An instance, running or stopped, is named after the workspace and environment.
    let err = home.fails(&["env", "rename", "demo/dev", "staging"]);
    assert!(
        err.contains("environment `dev` has 1 instance")
            && err.contains("trestle down demo/dev --rm"),
        "{err}"
    );
    let err = home.fails(&["ws", "rename", "demo", "lab"]);
    assert!(
        err.contains("workspace `demo` has 1 instance") && err.contains("trestle down demo --rm"),
        "{err}"
    );
    assert!(
        home.fails(&["ws", "set-mesh", "demo", "off"])
            .contains("has 1 instance")
    );
    home.ok(&["down", "demo/dev"]);
    assert!(
        home.fails(&["env", "rename", "demo/dev", "staging"])
            .contains("has 1 instance")
    );
    home.ok(&["down", "demo", "--rm", "--volumes"]);

    home.ok(&["env", "rename", "demo/dev", "staging"]);
    assert!(
        home.fails(&["env", "show", "demo/dev"])
            .contains("no environment `dev`")
    );
    // r1 recorded the old name, but a rename alone is nothing to commit.
    assert!(
        home.ok(&["env", "commit", "demo/staging"])
            .contains("nothing to commit")
    );
    assert!(
        home.ok(&["env", "diff", "demo/staging"])
            .contains("are the same")
    );
    home.ok(&["ws", "rename", "demo", "lab"]);
    home.ok(&["ws", "set-mesh", "lab", "off"]);
    assert!(
        home.fails(&["ws", "set-mesh", "lab", "maybe"])
            .contains("maybe")
    );
    let ws = home.json(&["ws", "show", "lab", "--json"], "workspace");
    assert_eq!(ws["mesh"], false);
    assert_eq!(ws["environments"][0]["name"], "staging");
    assert_eq!(ws["environments"][0]["revisions"], 1);
    assert_eq!(ws["environments"][0]["draft_changed"], false);

    // The revision runs under the new names, with the secret set before the renames.
    assert!(home.ok(&["up", "lab/staging"]).contains("lab_staging_r1"));
    let effective = home.json(
        &["env", "show", "lab/staging@1", "--effective", "--json"],
        "effective_env",
    );
    assert_eq!(
        effective["vars"]["COMPOSE_PROJECT_NAME"]["value"],
        "lab_staging_r1"
    );
    assert_eq!(effective["vars"]["TOKEN"]["secret"], true);
    home.ok(&["down", "lab", "--rm"]);

    // The old names are free again, and the new owner's secrets don't touch the renamed
    // environment's.
    home.ok(&["ws", "create", "demo"]);
    home.ok(&["env", "create", "demo/dev", "--select", "unity-catalog-oss"]);
    home.ok_with_stdin(&["var", "set", "demo/dev", "--secret", "TOKEN"], "other");
    // Besides the two secrets, the keychain holds the OSS server's credential key the earlier
    // `up` minted.
    let keychain = home.keychain();
    let mut values: Vec<_> = keychain
        .iter()
        .filter(|(key, _)| !key.ends_with("/UC_SERVER_CREDENTIAL_ENCRYPTION_KEY"))
        .map(|(_, value)| value.clone())
        .collect();
    values.sort_by_key(|v| v.to_string());
    assert_eq!(values, ["other", "s3cr3t"]);
    assert_eq!(keychain.len(), 3, "{keychain:?}");

    assert!(
        home.fails(&["env", "rename", "lab/staging", "Bad_Name"])
            .contains("Bad_Name")
    );
    assert!(
        home.fails(&["ws", "rename", "lab", "demo"])
            .contains("workspace `demo` already exists")
    );
    assert!(
        home.fails(&["env", "rename", "lab/staging@1", "x"])
            .contains("immutable")
    );
}

/// A workspace directory as the deprecated `trestle workspace` writes it.
fn workspace_dir(home: &Home) -> PathBuf {
    let dir = home.path("legacy");
    std::fs::create_dir_all(&dir).unwrap();
    let out = home
        .cmd(&["workspace", "init", "--mesh", "--name", "legacy"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("deprecated"));
    for env in ["dev", "prod"] {
        let out = home
            .cmd(&[
                "workspace",
                "add",
                env,
                "--select",
                "unity-catalog-oss",
                "-y",
            ])
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    dir
}

#[test]
fn a_workspace_directory_imports_runs_and_exports() {
    let home = Home::new();
    let dir = workspace_dir(&home);
    let imported = home.ok(&["ws", "import", dir.to_str().unwrap()]);
    assert!(imported.contains("2 environments"), "{imported}");
    assert!(
        home.fails(&["ws", "import", dir.to_str().unwrap()])
            .contains("legacy")
    );

    home.ok(&["up", "legacy/prod"]);
    let out = home.path("exported");
    home.ok(&["ws", "export", "legacy", out.to_str().unwrap()]);
    let ws = std::fs::read_to_string(out.join("trestle-workspace.toml")).unwrap();
    assert!(
        ws.contains("name = \"legacy\"") && ws.contains("mesh = true"),
        "{ws}"
    );
    for env in ["dev", "prod"] {
        assert_eq!(
            read_toml(&out.join(env).join("env.toml")),
            read_toml(&dir.join(env).join("env.toml")),
            "{env}"
        );
    }
    // The export is a workspace directory again: it renders.
    let render = home
        .cmd(&["workspace", "render"])
        .current_dir(&out)
        .output()
        .unwrap();
    assert!(
        render.status.success(),
        "{}",
        String::from_utf8_lossy(&render.stderr)
    );
    // Exporting into a non-empty directory needs --force.
    assert!(
        home.fails(&["ws", "export", "legacy", out.to_str().unwrap()])
            .contains("not empty")
    );

    assert!(
        home.fails(&["ws", "rm", "legacy"])
            .contains("running instance")
    );
    home.ok(&["ws", "rm", "legacy", "--force"]);
    assert!(home.projects().is_empty());
}

/// An `env.toml` without its comments (the trailing knob reference), as a TOML value.
fn read_toml(path: &Path) -> toml::Value {
    toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn targets_are_checked() {
    let home = Home::new();
    demo(&home);
    for (args, needle) in [
        (&["up", "demo"][..], "names no environment"),
        (&["up", "demo/nope"], "no environment `nope`"),
        (&["up", "demo/dev@9"], "revision"),
        (&["up", "demo/dev@draft"], "draft"),
        (&["env", "commit", "demo@1"], "needs an environment"),
        (&["logs", "demo/dev"], "no instance"),
    ] {
        let err = home.fails(args);
        assert!(err.contains(needle), "{args:?}: {err}");
    }
}

#[cfg(unix)]
#[test]
fn a_hybrid_environment_runs_on_a_bound_neon_branch() {
    let home = Home::new();
    let scenario = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/scenarios/neon-hybrid");
    home.ok(&["ws", "create", "demo"]);
    home.ok(&[
        "env",
        "create",
        "demo/dev",
        "--from",
        scenario.to_str().unwrap(),
    ]);
    home.ok(&["env", "commit", "demo/dev"]);

    // It runs on Neon, so it needs a branch, and the workspace a project.
    let err = home.fails(&["up", "demo/dev"]);
    assert!(
        err.contains("bound to no branch") && err.contains("--neon-branch"),
        "{err}"
    );
    let err = home.fails(&["up", "demo/dev", "--neon-branch", "main"]);
    assert!(
        err.contains("no Neon project") && err.contains("ws set-neon"),
        "{err}"
    );
    home.ok(&["ws", "set-neon", "demo", "--project", "proj"]);

    let branches = home.json(
        &["neon", "branch", "list", "demo", "--json"],
        "neon_branches",
    );
    assert_eq!(branches[0]["name"], "main");
    assert_eq!(branches[0]["owned"], false);
    assert_eq!(branches[1]["owned"], true);
    // Branches trestle didn't make are left alone.
    let err = home.fails(&["neon", "branch", "delete", "demo", "main"]);
    assert!(err.contains("not created by trestle"), "{err}");

    let up = home.ok(&["up", "demo/dev", "--neon-branch", "main"]);
    assert!(up.contains("bound to Neon branch `main`"), "{up}");
    // Binding created what the branch lacked and minted a credential on it, whose secret went
    // to the keychain.
    let calls = home.neon_calls();
    for call in [
        "databases create --name mlflow --owner-name neondb_owner",
        "databases create --name omnigent --owner-name neondb_owner",
        "buckets create mlflow",
        "credentials create",
    ] {
        assert!(
            calls.iter().any(|c| c.starts_with(call)),
            "{call} in {calls:?}"
        );
    }
    let keychain = home.keychain();
    let (key, secret) = keychain.iter().next().unwrap();
    assert!(key.starts_with("neon/demo/dev/r1/nak_live_"), "{key}");
    assert_eq!(secret, "<s3-secret-access-key-2>");

    let ps = home.json(&["ps", "--json"], "instances");
    assert_eq!(ps[0]["neon_branch"], "main");
    let effective = home.json(
        &["env", "show", "demo/dev", "--effective", "--json"],
        "effective_env",
    );
    let vars = &effective["vars"];
    assert_eq!(
        vars["UNITY_CATALOG_URL"]["value"],
        "https://br-main-unitycatalog.compute.example.neon.tech/api/2.1/unity-catalog"
    );
    assert_eq!(vars["PGHOST"]["provenance"]["name"], "neon");
    // The gateway signs users in with the branch's Neon Auth, whose issuer the branch supplies.
    assert_eq!(vars["NEON_AUTH_BASE_URL"]["provenance"]["name"], "neon");
    assert_eq!(
        vars["NEON_AUTH_BASE_URL"]["value"],
        "https://ep-square-cloud-bgwjco55.neonauth.c-9.eu-central-1.aws.neon.tech/neondb/auth"
    );
    assert!(
        home.neon_calls()
            .iter()
            .any(|c| c.starts_with("neon-auth status")),
        "binding checks the branch's Neon Auth"
    );
    assert_eq!(vars["NEON_S3_SECRET_ACCESS_KEY"]["secret"], true);
    assert!(!effective.to_string().contains("<s3-secret-access-key-2>"));
    assert!(!effective.to_string().contains("<password-1>"));

    // `up` again keeps the binding: nothing is minted twice.
    home.ok(&["up", "demo/dev"]);
    let minted = home
        .neon_calls()
        .iter()
        .filter(|c| c.starts_with("credentials create"))
        .count();
    assert_eq!(minted, 1);

    // The branch's functions are the instance's remote services, keyed by their modules (by
    // the API Unity Catalog serves), at their URLs unless the gateway fronts them; the
    // credential the binding minted reaches none of it.
    let services = home.json(&["services", "demo/dev", "--json"], "services");
    let listed = services["services"].as_array().unwrap();
    let service = |key: &str| {
        listed
            .iter()
            .find(|s| s["key"] == key)
            .unwrap_or_else(|| panic!("no {key} in {services}"))
    };
    let uc = service("unity-catalog");
    assert_eq!(uc["placement"], "remote");
    // The gateway fronts it (and signs users in), so it is reached there, still remote.
    assert_eq!(uc["url"], "https://demo-dev-r1.localhost:9080/");
    assert!(
        listed.iter().any(|s| s["placement"] == "local"),
        "{services}"
    );
    assert!(
        listed.iter().all(|s| s["key"] != "unitycatalog"),
        "{services}"
    );
    assert!(!services.to_string().contains("<s3-secret-access-key-2>"));

    // Removing the instance revokes its credential and forgets the secret.
    home.ok(&["down", "demo", "--rm"]);
    assert!(
        home.neon_calls()
            .iter()
            .any(|c| c.starts_with("credentials revoke nak_live_"))
    );
    assert!(home.keychain().is_empty());

    // So does deleting the environment of a bound instance.
    home.ok(&["up", "demo/dev", "--neon-branch", "main"]);
    home.ok(&["down", "demo"]);
    assert_eq!(home.keychain().len(), 1);
    home.ok(&["env", "rm", "demo/dev"]);
    let revoked = home
        .neon_calls()
        .iter()
        .filter(|c| c.starts_with("credentials revoke"))
        .count();
    assert_eq!(revoked, 2);
    assert!(home.keychain().is_empty());
}

#[cfg(unix)]
#[test]
fn trestle_made_branches_carry_ownership_and_an_expiry() {
    let home = Home::new();
    home.ok(&["ws", "create", "demo"]);
    home.ok(&[
        "ws",
        "set-neon",
        "demo",
        "--project",
        "proj",
        "--parent",
        "main",
    ]);
    let out = home.ok(&[
        "neon", "branch", "create", "demo", "scratch", "--ttl", "12h",
    ]);
    assert!(out.contains("br-new-1"), "{out}");
    let create = home
        .neon_calls()
        .into_iter()
        .find(|c| c.starts_with("branches create"))
        .unwrap();
    for arg in [
        "--name scratch",
        "--parent main",
        "--expires-at 20",
        "\"trestle.owner\":\"trestle\"",
        "--no-secrets",
    ] {
        assert!(create.contains(arg), "{arg} in {create}");
    }
    home.ok(&["neon", "branch", "reset", "demo", "demo-dev-r1"]);
    home.ok(&["neon", "branch", "delete", "demo", "br-new-1"]);
    assert!(
        home.neon_calls()
            .iter()
            .any(|c| c.starts_with("branches delete br-new-1"))
    );
    home.ok(&["ws", "set-neon", "demo", "--clear"]);
    assert!(
        home.fails(&["neon", "branch", "list", "demo"])
            .contains("no Neon project")
    );
}

/// `trestle up` runs no host endpoint, so an environment whose secret server takes its values
/// from one fails before Compose, saying how to start it here.
#[test]
fn up_refuses_a_host_source_environment() {
    let home = Home::new();
    let scenario = tempfile::tempdir().unwrap();
    std::fs::write(
        scenario.path().join("env.toml"),
        r#"version = 9

[selection]
modules = ["envoy", "rustfs"]

[selection.egress]
source = "host"

[[selection.egress.routes]]
name = "search"
upstream = "https://api.search.example.com"
consumers = ["rustfs"]
credential = { kind = "bearer", secret = "SEARCH_API_KEY" }
"#,
    )
    .unwrap();
    home.ok(&["ws", "create", "demo"]);
    home.ok(&[
        "env",
        "create",
        "demo/dev",
        "--from",
        scenario.path().to_str().unwrap(),
    ]);
    home.ok(&["env", "commit", "demo/dev"]);
    let out = home
        .cmd(&["up", "demo/dev"])
        .env("SEARCH_API_KEY", "hostSENTINEL")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(
        err.contains("takes its values from a host endpoint") && err.contains("source = \"env\""),
        "{err}"
    );
    assert!(!err.contains("hostSENTINEL"), "{err}");
    assert!(home.projects().is_empty());
}

/// A secret the revision declares as minted (MLflow's key passphrase) is minted once, into the
/// keychain, as a desktop app mints it; one that is only required says how to set it.
#[test]
fn a_minted_secret_is_minted_once_and_a_required_one_says_how_to_set_it() {
    let home = Home::new();
    let scenario = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/scenarios/agents");
    home.ok(&["ws", "create", "demo"]);
    home.ok(&[
        "env",
        "create",
        "demo/dev",
        "--from",
        scenario.to_str().unwrap(),
    ]);
    home.ok(&["env", "commit", "demo/dev"]);
    let up = |home: &Home| {
        let out = home
            .cmd(&["up", "demo/dev"])
            .env_remove("MLFLOW_CRYPTO_KEK_PASSPHRASE")
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    let (ok, out, err) = up(&home);
    assert!(ok, "{err}");
    assert!(
        out.contains("minted MLFLOW_CRYPTO_KEK_PASSPHRASE for demo/dev"),
        "{out}"
    );
    let minted = home.keychain_key("/MLFLOW_CRYPTO_KEK_PASSPHRASE$");
    assert_eq!(home.keychain()[&minted].as_str().unwrap().len(), 44);
    // Kept: the next start mints nothing.
    home.ok(&["down", "demo/dev"]);
    let (ok, out, err) = up(&home);
    assert!(ok, "{err}");
    assert!(!out.contains("minted"), "{out}");
    home.ok(&["down", "demo/dev"]);

    // MLflow on a Databricks workspace needs its host, which nothing mints.
    home.ok(&["env", "set-knob", "demo/dev", "mlflow.upstream=databricks"]);
    home.ok(&["env", "commit", "demo/dev"]);
    let (ok, _, err) = up(&home);
    assert!(!ok);
    assert!(
        err.contains("required secrets are not set: DATABRICKS_HOST")
            && err.contains("trestle var set demo/dev --secret DATABRICKS_HOST"),
        "{err}"
    );
    assert!(home.projects().is_empty(), "{:?}", home.projects());
}

#[test]
fn local_vars_stay_on_this_machine_and_override_the_environments() {
    let home = Home::new();
    demo(&home);
    home.ok(&["var", "set", "demo/dev", "LOG=info"]);
    let out = home.ok(&["var", "set", "demo/dev", "--local", "LOG=debug"]);
    assert!(out.contains("this machine only"), "{out}");
    home.ok_with_stdin(
        &["var", "set", "demo/dev", "--local", "--secret", "API_KEY"],
        "k",
    );
    // Its keys are apart from the environment's own.
    let key = home.keychain_key(&format!("^{ID}@local/API_KEY$"));

    let rows = home.json(&["var", "list", "demo/dev", "--json"], "vars");
    let scopes: Vec<(&str, &str)> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["name"].as_str().unwrap(), r["scope"].as_str().unwrap()))
        .collect();
    assert_eq!(
        scopes,
        [
            ("LOG", "environment"),
            ("API_KEY", "local"),
            ("LOG", "local")
        ]
    );
    // This machine's value wins over the environment's.
    home.ok(&["up", "demo/dev"]);
    let effective = home.ok(&["env", "show", "demo/dev@1", "--effective"]);
    let log = effective
        .lines()
        .find(|l| l.contains("LOG"))
        .unwrap_or_default();
    assert!(
        log.contains("debug") && log.contains("local vars"),
        "{effective}"
    );

    // Not on a workspace or a draft, nor with `--shared`.
    assert!(
        home.fails(&["var", "set", "demo", "--local", "X=1"])
            .contains("environment")
    );
    home.fails(&["var", "set", "demo/dev", "--local", "--draft", "X=1"]);

    // Unset, and the keychain entry goes with it; on the local store, `--shared` changes
    // nothing.
    home.ok(&["var", "unset", "demo/dev", "--local", "API_KEY"]);
    assert!(!home.keychain().contains_key(&key));
    home.ok_with_stdin(
        &["var", "set", "demo/dev", "--secret", "--shared", "TOKEN"],
        "t",
    );
    home.keychain_key(&format!("^{ID}/TOKEN$"));
}

#[test]
fn shared_state_commands_say_what_is_attached() {
    let home = Home::new();
    assert!(
        home.ok(&["state", "list"])
            .contains("no shared state attached")
    );
    assert_eq!(
        home.json(&["state", "list", "--json"], "states"),
        serde_json::json!([])
    );
    let err = home.fails(&["--state", "team", "ws", "list"]);
    assert!(
        err.contains("no shared state `team` is attached") && err.contains("state attach"),
        "{err}"
    );
    // TRESTLE_STATE says the same.
    let out = home
        .cmd(&["ws", "list"])
        .env("TRESTLE_STATE", "team")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        home.fails(&["state", "detach", "team"])
            .contains("no shared state")
    );
}

/// `demo/dev` with one egress route to an outside upstream, called from rustfs, committed.
fn egress_demo(home: &Home) {
    let dir = home.path("egress-env");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("env.toml"),
        r#"version = 8

[selection]
modules = ["rustfs"]

[[selection.egress.routes]]
name = "search"
upstream = "https://api.search.example.com"
path = "/v1"
consumers = ["rustfs"]
credential = { kind = "bearer", secret = "SEARCH_API_KEY" }
"#,
    )
    .unwrap();
    home.ok(&["ws", "create", "demo"]);
    home.ok(&["env", "create", "demo/dev", "--from", dir.to_str().unwrap()]);
    home.ok(&["env", "commit", "demo/dev"]);
}

#[test]
fn a_route_credential_rotates_into_the_running_instances() {
    let home = Home::new();
    egress_demo(&home);

    // Not a route's credential: refused before anything is read or stored.
    let err = home.fails(&["secret", "rotate", "demo/dev", "OTHER_KEY"]);
    assert!(
        err.contains("`OTHER_KEY` is not a secret the secret server holds")
            && err.contains("var set"),
        "{err}"
    );
    // The value never comes from the command line.
    let err = home.fails(&["secret", "rotate", "demo/dev", "SEARCH_API_KEY=v"]);
    assert!(err.contains("read from stdin"), "{err}");
    assert!(home.keychain().is_empty());

    // Nothing runs yet: the value is stored, for the next `up`.
    let out = home.ok_with_stdin(&["secret", "rotate", "demo/dev", "SEARCH_API_KEY"], "v1\n");
    assert!(out.contains("stored SEARCH_API_KEY on demo/dev"), "{out}");
    assert!(out.contains("no instance of demo/dev is running"), "{out}");
    let key = home.keychain_key(&format!("^{ID}/SEARCH_API_KEY$"));
    assert_eq!(home.keychain()[&key], "v1");

    home.ok(&["up", "demo/dev"]);
    let out = home.ok_with_stdin(&["secret", "rotate", "demo/dev", "SEARCH_API_KEY"], "v2");
    assert!(
        out.contains("recreated secret-server in demo_dev_r1"),
        "{out}"
    );
    // The same keychain entry, so every revision that refers to it sees the new value.
    assert_eq!(home.keychain_key(&format!("^{ID}/SEARCH_API_KEY$")), key);
    assert_eq!(home.keychain()[&key], "v2");
    assert!(!out.contains("v2"), "{out}");

    // This machine's own value overrides the environment's, so a rotation stored there would
    // never reach the secret server: refused, and nothing is recreated or stored.
    home.ok(&["var", "set", "demo/dev", "--local", "SEARCH_API_KEY=pinned"]);
    let err = home.fails(&["secret", "rotate", "demo/dev", "SEARCH_API_KEY"]);
    assert!(
        err.contains("is set by its local vars") && err.contains("demo_dev_r1"),
        "{err}"
    );
    assert_eq!(home.keychain()[&key], "v2");
    // `--local` stores it there instead, and the rotation goes through.
    let out = home.ok_with_stdin(
        &["secret", "rotate", "demo/dev", "SEARCH_API_KEY", "--local"],
        "v3",
    );
    assert!(out.contains("(this machine only)"), "{out}");
    assert!(out.contains("recreated secret-server"), "{out}");
    let local = home.keychain_key(&format!("^{ID}@local/SEARCH_API_KEY$"));
    assert_eq!(home.keychain()[&local], "v3");

    // A stopped revision: stored, nothing recreated.
    home.ok(&["down", "demo/dev"]);
    let out = home.ok_with_stdin(
        &[
            "secret",
            "rotate",
            "demo/dev@1",
            "SEARCH_API_KEY",
            "--local",
        ],
        "v4",
    );
    assert!(
        out.contains("no instance of demo/dev@1 is running"),
        "{out}"
    );
    assert!(
        home.fails(&["secret", "rotate", "demo", "SEARCH_API_KEY"])
            .contains("<ws>/<env>")
    );
}

/// The keyring variable the planner derives for `keys-app`'s key `server-kek`.
const KEYRING_VAR: &str = "TRESTLE_KEYRING_KEYS_APP__SERVER_KEK";
/// Two existing 32-byte keys, as `openssl rand -base64 32` prints them.
const EXISTING_KEY: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
const OTHER_KEY: &str = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";

/// `demo/dev` with `keys-app` (one container sealing under the key `server-kek`), committed.
fn keys_demo(home: &Home) {
    use olai_stack_topology::{
        DataModule, ModuleId, Placement, Provides, RenderSpec, Role, ServiceSpec,
    };
    let module = DataModule {
        id: ModuleId::from("keys-app"),
        model: None,
        display_name: None,
        summary: None,
        category: None,
        provider_of: None,
        requires: vec![],
        conflicts_with: vec![],
        needs: vec![],
        service_specs: vec![ServiceSpec {
            name: "app".into(),
            role: Role::new("app"),
            placement: Placement::Container {
                service: "app".into(),
            },
            endpoints: vec![],
            depends_on: vec![],
            base_path: String::new(),
        }],
        provides: Provides {
            keys: vec!["server-kek".into()],
            ..Provides::default()
        },
        knobs: vec![],
        renders: RenderSpec {
            fragment: "services:\n  app:\n    image: example/app:1\n".into(),
            files: vec![],
        }
        .for_compose(),
    };
    let dir = home.path("keys-env");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("keys-app.module.yaml"),
        serde_yaml::to_string(&module).unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.join("env.toml"),
        r#"version = 8

[selection]
modules = ["keys-app"]

[selection.gateway]
enabled = false

[catalog]
manifests = ["keys-app.module.yaml"]
"#,
    )
    .unwrap();
    home.ok(&["ws", "create", "demo"]);
    home.ok(&["env", "create", "demo/dev", "--from", dir.to_str().unwrap()]);
    home.ok(&["env", "commit", "demo/dev"]);
}

/// The stored keyring of `keys-app/server-kek` on `demo/dev`, as JSON.
fn stored_keyring(home: &Home) -> Value {
    let key = home.keychain_key(&format!("^{ID}/{KEYRING_VAR}$"));
    serde_json::from_str(home.keychain()[&key].as_str().unwrap()).unwrap()
}

/// What `key show --json` reports.
fn shown(home: &Home) -> Value {
    home.json(
        &["key", "show", "demo/dev", "keys-app/server-kek", "--json"],
        "keyring",
    )
}

#[test]
fn a_key_is_imported_rotated_retired_and_shown_without_material() {
    let home = Home::new();
    keys_demo(&home);

    // Only a key a module declares.
    let err = home.fails(&["key", "rotate", "demo/dev", "keys-app/other"]);
    assert!(
        err.contains("`keys-app/other` is not a key of demo/dev") && err.contains("server-kek"),
        "{err}"
    );
    assert!(
        home.fails(&["key", "rotate", "demo/dev", "server-kek"])
            .contains("<module>/<key>")
    );
    assert!(
        home.fails(&["key", "show", "demo/dev", "keys-app/server-kek"])
            .contains("has no keyring")
    );
    // Not a key: refused before anything is stored.
    let err = home
        .cmd(&["key", "import", "demo/dev", "keys-app/server-kek"])
        .write_stdin("AQID")
        .output()
        .unwrap();
    assert!(!err.status.success());
    assert!(
        String::from_utf8_lossy(&err.stderr).contains("a key is 32 bytes"),
        "{}",
        String::from_utf8_lossy(&err.stderr)
    );
    assert!(home.keychain().is_empty());

    // Import an existing key as version 1, keeping its old id as an alias.
    let out = home.ok_with_stdin(
        &[
            "key",
            "import",
            "demo/dev",
            "keys-app/server-kek",
            "--alias",
            "kek-1",
        ],
        &format!("{EXISTING_KEY}\n"),
    );
    assert!(
        out.contains("imported keys-app/server-kek as server-kek@v1 (alias kek-1) on demo/dev"),
        "{out}"
    );
    assert!(out.contains("only copy"), "{out}");
    assert!(out.contains("no instance of demo/dev is running"), "{out}");
    assert!(!out.contains(EXISTING_KEY), "{out}");
    assert_eq!(
        stored_keyring(&home),
        serde_json::json!({
            "versions": {"1": EXISTING_KEY}, "active": 1, "min_decrypt": 1,
            "aliases": {"kek-1": 1}
        })
    );
    // Once only.
    let err = home
        .cmd(&["key", "import", "demo/dev", "keys-app/server-kek"])
        .write_stdin(OTHER_KEY)
        .output()
        .unwrap();
    assert!(!err.status.success());
    assert!(String::from_utf8_lossy(&err.stderr).contains("already has a keyring"));

    // Rotate in the running instance: a random v2, active, and the secret server recreated.
    home.ok(&["up", "demo/dev"]);
    let out = home.ok(&["key", "rotate", "demo/dev", "keys-app/server-kek"]);
    assert!(out.contains("server-kek@v2 is active on demo/dev"), "{out}");
    assert!(out.contains("--below 2 --confirm-swept"), "{out}");
    assert!(
        out.contains("recreated secret-server in demo_dev_r1"),
        "{out}"
    );
    let ring = stored_keyring(&home);
    assert_eq!(ring["active"], 2);
    assert_eq!(ring["versions"]["1"], EXISTING_KEY);
    let v2 = ring["versions"]["2"].as_str().unwrap().to_owned();
    assert_ne!(v2, EXISTING_KEY);
    assert!(!out.contains(&v2), "{out}");

    // Retire: above the active version, or unconfirmed, is refused and changes nothing.
    let err = home.fails(&[
        "key",
        "retire",
        "demo/dev",
        "keys-app/server-kek",
        "--below",
        "3",
        "--confirm-swept",
    ]);
    assert!(
        err.contains("can't retire versions below 3: the active version is 2"),
        "{err}"
    );
    let err = home.fails(&[
        "key",
        "retire",
        "demo/dev",
        "keys-app/server-kek",
        "--below",
        "2",
    ]);
    assert!(
        err.contains("unreadable")
            && err.contains("must report zero blobs below 2")
            && err.contains("server-kek@v1")
            && err.contains("--confirm-swept"),
        "{err}"
    );
    assert_eq!(stored_keyring(&home), ring);
    let out = home.ok(&[
        "key",
        "retire",
        "demo/dev",
        "keys-app/server-kek",
        "--below",
        "2",
        "--confirm-swept",
    ]);
    assert!(out.contains("only versions 2 and up"), "{out}");
    assert!(out.contains("recreated secret-server"), "{out}");
    let retired = stored_keyring(&home);
    assert_eq!(retired["min_decrypt"], 2);
    // The material of every version stays.
    assert_eq!(retired["versions"]["1"], EXISTING_KEY);
    assert_eq!(retired["versions"]["2"], v2.as_str());
    // Again: nothing to do.
    let out = home.ok(&[
        "key",
        "retire",
        "demo/dev",
        "keys-app/server-kek",
        "--below",
        "1",
        "--confirm-swept",
    ]);
    assert!(
        out.contains("already unwraps only versions 2 and up"),
        "{out}"
    );

    // Show: everything but the material.
    let view = shown(&home);
    assert_eq!(
        view,
        serde_json::json!({
            "key": "keys-app/server-kek",
            "variable": KEYRING_VAR,
            "versions": [1, 2],
            "active": 2,
            "min_decrypt": 2,
            "aliases": {"kek-1": 1},
        })
    );
    let human = home.ok(&["key", "show", "demo/dev", "keys-app/server-kek"]);
    assert!(human.contains("1 (retired), 2"), "{human}");
    for text in [human, view.to_string()] {
        assert!(
            !text.contains(EXISTING_KEY) && !text.contains(&v2),
            "{text}"
        );
    }

    // The keyring is in the keychain, and in no file under the trestle home.
    let mut stack = vec![home.path("home")];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(bytes) = std::fs::read(&path) {
                let text = String::from_utf8_lossy(&bytes);
                assert!(
                    !text.contains(EXISTING_KEY) && !text.contains(&v2),
                    "key material in {}",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn a_key_imports_from_an_existing_secret() {
    let home = Home::new();
    keys_demo(&home);
    // From the environment's keychain secret.
    home.ok_with_stdin(
        &["var", "set", "demo/dev", "--secret", "UC_SERVER_KEK"],
        EXISTING_KEY,
    );
    home.ok(&[
        "key",
        "import",
        "demo/dev",
        "keys-app/server-kek",
        "--from",
        "UC_SERVER_KEK",
        "--alias",
        "kek-1",
    ]);
    assert_eq!(stored_keyring(&home)["versions"]["1"], EXISTING_KEY);
    assert_eq!(shown(&home)["aliases"], serde_json::json!({"kek-1": 1}));

    // From this shell, when the environment doesn't set it.
    let other = Home::new();
    keys_demo(&other);
    let out = other
        .cmd(&[
            "key",
            "import",
            "demo/dev",
            "keys-app/server-kek",
            "--from",
            "SHELL_KEK",
        ])
        .env("SHELL_KEK", OTHER_KEY)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stored_keyring(&other)["versions"]["1"], OTHER_KEY);
    assert!(
        other
            .fails(&[
                "key",
                "import",
                "demo/dev",
                "keys-app/server-kek",
                "--from",
                "NOWHERE_KEK"
            ])
            .contains("already has a keyring")
    );
}

#[test]
fn rotating_with_no_keyring_mints_version_one() {
    let home = Home::new();
    keys_demo(&home);
    let out = home.ok(&["key", "rotate", "demo/dev", "keys-app/server-kek"]);
    assert!(out.contains("server-kek@v1 is active"), "{out}");
    assert!(!out.contains("--confirm-swept"), "{out}");
    let view = shown(&home);
    assert_eq!(view["versions"], serde_json::json!([1]));
    assert_eq!(view["aliases"], serde_json::json!({}));
    assert!(
        home.fails(&[
            "key",
            "import",
            "demo/dev",
            "keys-app/server-kek",
            "--from",
            "NOWHERE_KEK"
        ])
        .contains("already has a keyring")
    );
    let missing = Home::new();
    keys_demo(&missing);
    assert!(
        missing
            .fails(&[
                "key",
                "import",
                "demo/dev",
                "keys-app/server-kek",
                "--from",
                "NOWHERE_KEK"
            ])
            .contains("`NOWHERE_KEK` is set neither on demo/dev nor in this shell")
    );
}

/// A stored keyring that lost a version (edited by hand, say) is refused, not written over,
/// and so is anything that would write or remove a keyring other than `trestle key`.
#[test]
fn keyring_writes_that_drop_material_are_refused() {
    let home = Home::new();
    keys_demo(&home);
    home.ok_with_stdin(
        &[
            "key",
            "import",
            "demo/dev",
            "keys-app/server-kek",
            "--alias",
            "kek-1",
        ],
        EXISTING_KEY,
    );
    home.ok(&["key", "rotate", "demo/dev", "keys-app/server-kek"]);
    let before = stored_keyring(&home);

    // The keychain entry loses version 1 outside `trestle key` (edited by hand).
    let key = home.keychain_key(&format!("^{ID}/{KEYRING_VAR}$"));
    let mut tampered = before.clone();
    tampered["versions"].as_object_mut().unwrap().remove("1");
    tampered["aliases"] = serde_json::json!({});
    tampered["min_decrypt"] = 2.into();
    let mut keychain = home.keychain();
    keychain.insert(key.clone(), tampered.to_string().into());
    std::fs::write(
        home.path("keychain.json"),
        serde_json::to_string(&keychain).unwrap(),
    )
    .unwrap();
    // `show` reads what is there, but no write builds on it: that would make the loss
    // permanent.
    assert_eq!(shown(&home)["versions"], serde_json::json!([2]));
    let err = home.fails(&["key", "rotate", "demo/dev", "keys-app/server-kek"]);
    assert!(
        err.contains("missing version 1") && err.contains("restore"),
        "{err}"
    );
    let err = home.fails(&[
        "key",
        "retire",
        "demo/dev",
        "keys-app/server-kek",
        "--below",
        "2",
        "--confirm-swept",
    ]);
    assert!(err.contains("missing version 1"), "{err}");

    // `var set`, `var unset` and `secret rotate` never touch a keyring.
    let err = home.fails(&["var", "unset", "demo/dev", KEYRING_VAR]);
    assert!(err.contains("keyrings are add-only"), "{err}");
    let err = home
        .cmd(&["var", "set", "demo/dev", "--secret", KEYRING_VAR])
        .write_stdin("{}")
        .output()
        .unwrap();
    assert!(!err.status.success());
    assert!(String::from_utf8_lossy(&err.stderr).contains("only `trestle key` writes them"));
    assert!(
        home.fails(&["var", "set", "demo/dev", &format!("{KEYRING_VAR}=x")])
            .contains("add-only")
    );
    assert!(
        home.fails(&["secret", "rotate", "demo/dev", KEYRING_VAR])
            .contains("add-only")
    );
    assert_eq!(
        home.keychain()[&key].as_str(),
        Some(tampered.to_string().as_str())
    );

    // Removing the environment keeps the keyring's keychain entry.
    let out = home.ok(&["env", "rm", "demo/dev"]);
    assert!(out.contains("kept the keyring"), "{out}");
    assert!(home.keychain().contains_key(&key));
}

// `up` and `unity-catalog-rs`, which seals through the key service under `server-kek`: an
// environment that ran it on `UC_SERVER_KEK` has that key imported once as version 1 (alias
// `kek-1`); with no keyring and no `UC_SERVER_KEK`, nothing starts.

/// The variable the planner derives for `unity-catalog-rs`'s key `server-kek`.
const UC_KEYRING_VAR: &str = "TRESTLE_KEYRING_UNITY_CATALOG_RS__SERVER_KEK";

/// `demo/dev` with `unity-catalog-rs`, committed once.
fn uc_rs_demo(home: &Home) {
    home.ok(&["ws", "create", "demo"]);
    home.ok(&["env", "create", "demo/dev", "--select", "unity-catalog-rs"]);
    home.ok(&["env", "commit", "demo/dev"]);
}

/// The stored keyring of `unity-catalog-rs/server-kek` on `demo/dev`, as JSON.
fn uc_keyring(home: &Home) -> Value {
    let key = home.keychain_key(&format!("^{ID}/{UC_KEYRING_VAR}$"));
    serde_json::from_str(home.keychain()[&key].as_str().unwrap()).unwrap()
}

#[test]
fn up_imports_an_existing_kek_once() {
    let home = Home::new();
    uc_rs_demo(&home);
    home.ok_with_stdin(
        &["var", "set", "demo/dev", "--secret", "UC_SERVER_KEK"],
        EXISTING_KEY,
    );
    let out = home.ok(&["up", "demo/dev"]);
    assert!(
        out.contains(
            "imported `UC_SERVER_KEK` as server-kek@v1 (alias kek-1) for \
             unity-catalog-rs/server-kek on demo/dev, once"
        ),
        "{out}"
    );
    assert!(out.contains("demo_dev_r1"), "{out}");
    assert!(!out.contains(EXISTING_KEY), "{out}");
    let ring = uc_keyring(&home);
    assert_eq!(ring["versions"]["1"], EXISTING_KEY);
    assert_eq!(ring["active"], 1);
    let shown = home.json(
        &[
            "key",
            "show",
            "demo/dev",
            "unity-catalog-rs/server-kek",
            "--json",
        ],
        "keyring",
    );
    assert_eq!(shown["versions"], serde_json::json!([1]));
    assert_eq!(shown["aliases"], serde_json::json!({"kek-1": 1}));

    // Never again: a rotation and a changed `UC_SERVER_KEK` leave the keyring to `trestle key`.
    home.ok(&["down", "demo/dev"]);
    home.ok(&["key", "rotate", "demo/dev", "unity-catalog-rs/server-kek"]);
    let rotated = uc_keyring(&home);
    home.ok_with_stdin(
        &["var", "set", "demo/dev", "--secret", "UC_SERVER_KEK"],
        OTHER_KEY,
    );
    let again = home.ok(&["up", "demo/dev"]);
    assert!(!again.contains("imported"), "{again}");
    assert_eq!(uc_keyring(&home), rotated);
    assert_eq!(rotated["versions"]["1"], EXISTING_KEY);
    assert_eq!(rotated["active"], 2);
}

#[test]
fn up_imports_an_existing_kek_from_the_shell() {
    let home = Home::new();
    uc_rs_demo(&home);
    let out = home
        .cmd(&["up", "demo/dev"])
        .env("UC_SERVER_KEK", OTHER_KEY)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("imported `UC_SERVER_KEK`"));
    assert_eq!(uc_keyring(&home)["versions"]["1"], OTHER_KEY);
}

/// A new environment's key gets a keyring of its own, as a desktop app makes one: nothing
/// can be sealed under it yet.
#[test]
fn up_makes_a_new_environment_a_keyring() {
    let home = Home::new();
    uc_rs_demo(&home);
    let out = home.ok(&["up", "demo/dev"]);
    assert!(
        out.contains("made a keyring for unity-catalog-rs/server-kek on demo/dev"),
        "{out}"
    );
    assert!(out.contains("the keychain holds the only copy"), "{out}");
    assert_eq!(uc_keyring(&home)["active"], 1);
    assert_eq!(home.projects(), ["demo_dev_r1"]);

    // A bad old key is refused, not imported.
    let home = Home::new();
    uc_rs_demo(&home);
    let out = home
        .cmd(&["up", "demo/dev"])
        .env("UC_SERVER_KEK", "AQID")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("importing UC_SERVER_KEK"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(home.keychain().is_empty());
}

#[test]
fn a_keyring_that_exists_ignores_an_existing_kek() {
    let home = Home::new();
    uc_rs_demo(&home);
    home.ok_with_stdin(
        &[
            "key",
            "import",
            "demo/dev",
            "unity-catalog-rs/server-kek",
            "--alias",
            "kek-1",
        ],
        EXISTING_KEY,
    );
    let out = home
        .cmd(&["up", "demo/dev"])
        .env("UC_SERVER_KEK", OTHER_KEY)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains("imported"));
    assert_eq!(uc_keyring(&home)["versions"]["1"], EXISTING_KEY);
}

/// A copy of the `neon-hybrid` scenario in `dir`, with `edit` applied to its release manifest.
fn hybrid_copy(dir: &Path, edit: impl FnOnce(&mut Value)) -> PathBuf {
    let scenario = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/scenarios/neon-hybrid");
    std::fs::create_dir_all(dir).unwrap();
    for file in ["env.toml", "secrets.env"] {
        std::fs::copy(scenario.join(file), dir.join(file)).unwrap();
    }
    let mut manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(scenario.join("neon-manifest.json")).unwrap(),
    )
    .unwrap();
    edit(&mut manifest);
    std::fs::write(
        dir.join("neon-manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    dir.to_owned()
}

#[test]
fn the_release_manifest_is_stored_and_checked_with_the_environment() {
    let home = Home::new();
    home.ok(&["ws", "create", "demo"]);

    // One that doesn't fit the pin is refused up front, from a directory or beside a file.
    let other = hybrid_copy(&home.path("other"), |m| m["version"] = "0.0.9".into());
    let err = home.fails(&[
        "env",
        "create",
        "demo/dev",
        "--from",
        other.to_str().unwrap(),
    ]);
    assert!(
        err.contains("v0.0.9's") && err.contains("pins v0.0.8"),
        "{err}"
    );
    let file = other.join("env.toml");
    let err = home.fails(&[
        "env",
        "create",
        "demo/dev",
        "--from",
        file.to_str().unwrap(),
    ]);
    assert!(err.contains("pins v0.0.8"), "{err}");

    // One that fits is stored with the draft and the revision.
    let good = hybrid_copy(&home.path("good"), |_| {});
    home.ok(&[
        "env",
        "create",
        "demo/dev",
        "--from",
        good.to_str().unwrap(),
    ]);
    home.ok(&["env", "commit", "demo/dev"]);
    let shown = home.json(&["env", "show", "demo/dev@head", "--json"], "environment");
    assert_eq!(shown["release_manifest"], "0.0.8");

    // A pin bump: the new release's manifest, pinned in one edit, diffed and committed.
    let next = hybrid_copy(&home.path("next"), |m| m["version"] = "0.0.9".into());
    let manifest = next.join("neon-manifest.json");
    home.ok(&[
        "env",
        "set-release",
        "demo/dev",
        "--manifest",
        manifest.to_str().unwrap(),
    ]);
    let shown = home.json(&["env", "show", "demo/dev", "--json"], "environment");
    assert_eq!(shown["release_manifest"], "0.0.9");
    let diff = home.ok(&["env", "diff", "demo/dev"]);
    assert!(
        diff.contains("neon-manifest.json") && diff.contains(r#"version = "0.0.9""#),
        "{diff}"
    );
    home.ok(&["env", "commit", "demo/dev"]);
    let shown = home.json(&["env", "show", "demo/dev@head", "--json"], "environment");
    assert_eq!(
        (shown["revision"].as_str(), &shown["release_manifest"]),
        (Some("2"), &"0.0.9".into())
    );
    // The manifest alone is a change to commit.
    home.ok(&[
        "env",
        "set-release",
        "demo/dev",
        "--manifest",
        good.join("neon-manifest.json").to_str().unwrap(),
    ]);
    assert!(home.ok(&["env", "commit", "demo/dev"]).contains("r3"));

    // A release without one of the environment's functions (nor its steps) is refused, the
    // draft kept. (Not `authz`: v0.0.8's `unitycatalog` requires it, so that manifest wouldn't
    // parse.)
    let lacking = hybrid_copy(&home.path("lacking"), |m| {
        m["version"] = "0.0.9".into();
        m["functions"].as_object_mut().unwrap().remove("headwaters");
        m["steps"]
            .as_array_mut()
            .unwrap()
            .retain(|s| s["function"] != "headwaters");
    });
    let err = home.fails(&[
        "env",
        "set-release",
        "demo/dev",
        "--manifest",
        lacking.join("neon-manifest.json").to_str().unwrap(),
    ]);
    assert!(err.contains("no function `headwaters`"), "{err}");
    let shown = home.json(&["env", "show", "demo/dev", "--json"], "environment");
    assert_eq!(shown["release_manifest"], "0.0.8");

    // So is one whose function requires another the environment doesn't run.
    let requiring = hybrid_copy(&home.path("requiring"), |m| {
        m["functions"]["unitycatalog"]["requires"] = serde_json::json!(["workgraph"]);
    });
    let err = home.fails(&[
        "env",
        "set-release",
        "demo/dev",
        "--manifest",
        requiring.join("neon-manifest.json").to_str().unwrap(),
    ]);
    assert!(err.contains("`unitycatalog` needs `workgraph`"), "{err}");
}

#[cfg(unix)]
#[test]
fn every_path_plans_a_revision_with_its_release_manifest() {
    let home = Home::new();
    home.ok(&["ws", "create", "demo"]);
    let good = hybrid_copy(&home.path("good"), |_| {});
    home.ok(&[
        "env",
        "create",
        "demo/dev",
        "--from",
        good.to_str().unwrap(),
    ]);
    home.ok(&["env", "commit", "demo/dev"]);
    home.ok(&["ws", "set-neon", "demo", "--project", "proj"]);

    // A revision whose release manifest doesn't fit its pin, past the CLI's checks (another
    // client of the store, say).
    {
        let store = olai_stack_state::Store::open(&home.path("home/state.db")).unwrap();
        let ws = store.workspace("demo").unwrap().unwrap();
        let env = store
            .environments(&ws.id)
            .unwrap()
            .into_iter()
            .find(|e| e.name == "dev")
            .unwrap();
        let mut draft = env.draft.clone();
        let mut manifest: Value =
            serde_json::from_str(draft.release_manifest.as_deref().unwrap()).unwrap();
        manifest["version"] = "0.0.9".into();
        draft.release_manifest = Some(manifest.to_string());
        store.update_draft(&env.id, &draft).unwrap();
        store.commit_draft(&env.id).unwrap();
    }

    let mismatch = |err: String| {
        assert!(
            err.contains("v0.0.9's") && err.contains("pins v0.0.8"),
            "{err}"
        );
    };
    mismatch(home.fails(&["up", "demo/dev", "--neon-branch", "main"]));
    mismatch(home.fails(&["secret", "rotate", "demo/dev@2", "SEARCH_API_KEY"]));
    mismatch(home.fails(&["key", "show", "demo/dev@2", "unity-catalog-rs/kek"]));
    // Nothing touched the branch.
    assert!(
        home.neon_calls()
            .iter()
            .all(|c| !c.starts_with("credentials create"))
    );
}

#[test]
fn the_models_choice_sets_the_upstream_knob_and_commits_it_alone() {
    let home = Home::new();
    home.ok(&["ws", "create", "demo"]);
    home.ok(&["env", "create", "demo/dev"]);
    home.ok(&["env", "add-module", "demo/dev", "mlflow"]);
    home.ok(&["env", "commit", "demo/dev"]);
    let models = |args: &[&str]| {
        let mut all = vec!["env", "models", "demo/dev", "--no-check", "--json"];
        all.extend_from_slice(args);
        home.json(&all, "models")
    };

    let shown = models(&[]);
    assert_eq!(shown["environment"], "demo/dev");
    assert_eq!(shown["models"]["choice"]["kind"], "keys");
    assert_eq!(shown["models"]["chosen"], false);
    assert_eq!(shown["models"]["wantsModels"], true);
    assert_eq!(shown["check"], Value::Null);

    // Keys, chosen: the knob is all the draft changes, so it commits as r2.
    let keys = models(&["--upstream", "keys"]);
    assert_eq!(keys["applied"]["committed"]["number"], 2, "{keys}");
    assert_eq!(keys["models"]["applied"]["module"], "mlflow");
    assert_eq!(keys["models"]["applied"]["value"], "keys");
    assert_eq!(keys["models"]["chosen"], true);

    // The Neon AI Gateway is a branch's: refused without a project or a branch.
    let err = home.fails(&[
        "env",
        "models",
        "demo/dev",
        "--upstream",
        "neon",
        "--no-check",
    ]);
    assert!(
        err.contains("pick a Neon branch") && err.contains("ws set-neon demo"),
        "{err}"
    );
    home.ok(&["ws", "set-neon", "demo", "--project", "proj"]);
    let neon = models(&["--upstream", "neon"]);
    assert_eq!(neon["applied"]["committed"]["number"], 3, "{neon}");
    assert_eq!(neon["models"]["choice"]["kind"], "neonAiGateway");
    let head: Value = home.json(&["env", "show", "demo/dev@head", "--json"], "environment");
    assert!(head.to_string().contains(r#""upstream":"neon""#), "{head}");
    let revisions = home.json(&["env", "revisions", "demo/dev", "--json"], "revisions");
    assert!(
        revisions.to_string().contains("Models: Neon AI Gateway"),
        "{revisions}"
    );

    // A draft with other changes keeps the knob for the next commit.
    home.ok(&["env", "add-module", "demo/dev", "jaeger"]);
    let pending = models(&["--upstream", "keys"]);
    assert_eq!(pending["applied"]["committed"], Value::Null);
    assert_eq!(pending["applied"]["needsCommit"], true);
    let out = home.ok(&[
        "env",
        "models",
        "demo/dev",
        "--upstream",
        "keys",
        "--no-check",
    ]);
    assert!(out.contains("trestle env commit demo/dev"), "{out}");
    assert!(out.contains("head: mlflow.upstream = neon"), "{out}");

    // Without `--no-check` it says whether the keys are there.
    let out = home.ok(&["env", "models", "demo/dev"]);
    assert!(
        out.contains("models from provider keys") && out.contains("check:"),
        "{out}"
    );

    // A profile needs `--profile`.
    let err = home.fails(&["env", "models", "demo/dev", "--upstream", "databricks"]);
    assert!(err.contains("--profile"), "{err}");
}

#[test]
fn a_pinned_environment_without_its_manifest_fetches_its_release() {
    let home = Home::new();
    home.ok(&["ws", "create", "demo"]);
    // The neon-hybrid scenario's env.toml pins v0.0.8, but brings no manifest.
    let dir = home.path("pinned");
    std::fs::create_dir_all(&dir).unwrap();
    let scenario = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/scenarios/neon-hybrid");
    for file in ["env.toml", "secrets.env"] {
        std::fs::copy(scenario.join(file), dir.join(file)).unwrap();
    }
    let from = dir.to_str().unwrap();

    // The pin names no repository, and the CLI has no default: it says how to give one.
    let err = home.fails(&["env", "create", "demo/dev", "--from", from]);
    assert!(
        err.contains("names no repository") && err.contains("TRESTLE_RELEASE_REPOSITORY"),
        "{err}"
    );
    assert!(err.contains("trestle env set-release"), "{err}");

    // With one, the release is fetched (here from the fixture release's assets) and kept.
    let release =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../stack-host/tests/fixtures/release-v0.0.8");
    let out = home
        .cmd(&["env", "create", "demo/dev", "--from", from])
        .env("TRESTLE_RELEASE_REPOSITORY", "example/distribution")
        .env("TRESTLE_FAKE_RELEASES", &release)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let shown = home.json(&["env", "show", "demo/dev", "--json"], "environment");
    assert_eq!(shown["release_manifest"], "0.0.8");
}

#[test]
fn a_pin_without_a_web_origin_takes_the_cli_s() {
    let home = Home::new();
    home.ok(&["ws", "create", "demo"]);
    // The neon-hybrid scenario, its pin without the Neon Auth pages' origin.
    let dir = home.path("pinned");
    std::fs::create_dir_all(&dir).unwrap();
    let scenario = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/scenarios/neon-hybrid");
    let toml = std::fs::read_to_string(scenario.join("env.toml")).unwrap();
    let originless: String = toml
        .lines()
        .filter(|l| !l.starts_with("web_origin"))
        .map(|l| format!("{l}\n"))
        .collect();
    assert_ne!(originless, toml);
    std::fs::write(dir.join("env.toml"), originless).unwrap();
    std::fs::copy(scenario.join("secrets.env"), dir.join("secrets.env")).unwrap();
    let from = dir.to_str().unwrap();
    let release =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../stack-host/tests/fixtures/release-v0.0.8");
    let create = |origin: Option<&str>| {
        let mut cmd = home.cmd(&["env", "create", "demo/dev", "--from", from]);
        cmd.env("TRESTLE_RELEASE_REPOSITORY", "example/distribution")
            .env("TRESTLE_FAKE_RELEASES", &release);
        if let Some(origin) = origin {
            cmd.env("TRESTLE_RELEASE_WEB_ORIGIN", origin);
        }
        cmd.output().unwrap()
    };

    // The deploy repository needs one, and the CLI has none: it says what's missing.
    let out = create(None);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("no `web_origin`") && err.contains("`[web] origin`"),
        "{err}"
    );

    // TRESTLE_RELEASE_WEB_ORIGIN's goes into the pin, and from it into deploy.toml.
    let out = create(Some("https://pages.example.com"));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    home.ok(&["env", "commit", "demo/dev"]);
    home.ok(&["env", "export", "demo/dev@1", "out/dev"]);
    let exported = std::fs::read_to_string(home.path("out/dev/env.toml")).unwrap();
    assert!(
        exported.contains("web_origin = \"https://pages.example.com\""),
        "{exported}"
    );
}

#[test]
fn a_file_pin_without_a_web_origin_renders_with_the_cli_s() {
    let home = Home::new();
    let dir = home.path("env");
    std::fs::create_dir_all(&dir).unwrap();
    let scenario = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/scenarios/neon-hybrid");
    let toml = std::fs::read_to_string(scenario.join("env.toml")).unwrap();
    let originless: String = toml
        .lines()
        .filter(|l| !l.starts_with("web_origin"))
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(dir.join("env.toml"), originless).unwrap();
    for file in ["secrets.env", "neon-manifest.json"] {
        std::fs::copy(scenario.join(file), dir.join(file)).unwrap();
    }

    let err = home.fails(&["env", "render", "env"]);
    assert!(
        err.contains("no `web_origin`") && err.contains("TRESTLE_RELEASE_WEB_ORIGIN"),
        "{err}"
    );

    let out = home
        .cmd(&["env", "render", "env"])
        .env("TRESTLE_RELEASE_WEB_ORIGIN", "https://pages.example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let deploy = std::fs::read_to_string(dir.join("neon/deploy.toml")).unwrap();
    assert!(
        deploy.contains("origin = \"https://pages.example.com\""),
        "{deploy}"
    );
}

#[test]
fn var_set_refuses_keyrings_and_keeps_scopes_apart() {
    let home = Home::new();
    home.ok(&["ws", "create", "demo"]);
    home.ok(&["env", "create", "demo/dev", "--select", "postgres"]);
    let err = home.fails(&["var", "set", "demo/dev", "TRESTLE_KEYRING_UC__KEK=x"]);
    assert!(err.contains("holds a keyring"), "{err}");

    // A secret on this machine's vars holds `<env>@local/TOKEN`; an environment secret of
    // the same name gets a key of its own, so both stand.
    home.ok_with_stdin(
        &["var", "set", "demo/dev", "--local", "--secret", "TOKEN"],
        "a",
    );
    home.ok_with_stdin(&["var", "set", "demo/dev", "--secret", "TOKEN"], "b");
    assert_eq!(home.keychain().len(), 2);
    // Unset, a secret's keychain entry goes with it.
    home.ok(&["var", "unset", "demo/dev", "--local", "TOKEN"]);
    assert_eq!(home.keychain().len(), 1);
}
