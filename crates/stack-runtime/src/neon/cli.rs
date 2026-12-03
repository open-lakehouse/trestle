//! [`NeonCli`]: the [`NeonControl`] that runs the Neon CLI.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::process::Command;

use super::{
    AiGateway, AiGatewayCredential, Branch, Connection, CreateBranch, DatabaseWait, DeployOptions,
    Function, NeonAuth, NeonControl, NeonError, NewOAuthClient, OAuthClient, OAuthClientUpdate,
    OAuthProvider, OAuthServer, OAuthServerUpdate, Storage, StorageCredential,
};
use crate::secrets::SecretValue;

/// The environment variable naming the Neon CLI to run, ahead of every other place it is
/// looked for.
pub const NEON_CLI_VAR: &str = "NEON_CLI";

/// The environment variable that bounds how long [`NeonCli::new`]'s
/// [`create_database`](NeonControl::create_database) waits for a new database, in seconds
/// (default 60; `0` doesn't wait at all, e.g. when nothing can connect to the branch from here).
pub const NEON_DATABASE_WAIT_VAR: &str = "NEON_DATABASE_WAIT";

/// Where the Neon CLI is, in order: `explicit`, `$NEON_CLI`, `neon` on `PATH`, the Homebrew
/// prefixes and `~/.npm-global/bin`, a login shell's `command -v neon`, then the same for
/// `neonctl`. An app started from the Finder has launchd's `PATH`, which holds none of them,
/// hence the fixed places and the login shell.
pub fn locate_neon(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return path.is_file().then(|| path.to_owned());
    }
    if let Some(path) = std::env::var_os(NEON_CLI_VAR).map(PathBuf::from)
        && path.is_file()
    {
        return Some(path);
    }
    ["neon", "neonctl"].into_iter().find_map(find_program)
}

fn find_program(name: &str) -> Option<PathBuf> {
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|dir| dir.join(name));
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let fixed = ["/opt/homebrew/bin", "/usr/local/bin"]
        .into_iter()
        .map(PathBuf::from)
        .chain(home.map(|h| h.join(".npm-global/bin")))
        .map(|dir| dir.join(name));
    on_path
        .chain(fixed)
        .find(|p| p.is_file())
        .or_else(|| login_shell_lookup(name))
}

/// `command -v <name>` in the user's login shell, which reads their profile's `PATH`.
fn login_shell_lookup(name: &str) -> Option<PathBuf> {
    let shell = std::env::var_os("SHELL")?;
    let out = std::process::Command::new(shell)
        .args(["-lc", &format!("command -v {name}")])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let path = PathBuf::from(String::from_utf8(out.stdout).ok()?.trim());
    (out.status.success() && path.is_file()).then_some(path)
}

/// Checks that a database accepts connections, for [`NeonControl::create_database`].
#[async_trait]
pub trait DatabaseProbe: Send + Sync {
    /// Connect to the database at `url` once; the error when it refuses.
    async fn connect(&self, url: &SecretValue) -> Result<(), String>;
}

/// How long [`PgProbe`] waits for one connection attempt.
pub const PG_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The [`DatabaseProbe`] that opens (and closes) a Postgres connection, giving up on an attempt
/// after [`PG_PROBE_TIMEOUT`].
#[derive(Clone, Copy, Debug, Default)]
pub struct PgProbe;

#[async_trait]
impl DatabaseProbe for PgProbe {
    async fn connect(&self, url: &SecretValue) -> Result<(), String> {
        use sqlx::Connection as _;
        // Bounded, so a host that drops packets costs a try, not the OS's TCP timeout.
        let conn =
            tokio::time::timeout(PG_PROBE_TIMEOUT, sqlx::PgConnection::connect(url.expose()))
                .await
                .map_err(|_| format!("no answer within {} s", PG_PROBE_TIMEOUT.as_secs()))?
                .map_err(|e| e.to_string())?;
        // A failed goodbye doesn't make the database unreachable.
        let _ = conn.close().await;
        Ok(())
    }
}

/// The Neon CLI (`neon`, or `neonctl`), run with `--output json`. Signed in the way the CLI is
/// (`~/.config/neon`, shared with the terminal) or with `NEON_API_KEY`.
#[derive(Clone)]
pub struct NeonCli {
    program: PathBuf,
    probe: Arc<dyn DatabaseProbe>,
    wait: DatabaseWait,
}

impl fmt::Debug for NeonCli {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NeonCli")
            .field("program", &self.program)
            .field("wait", &self.wait)
            .finish_non_exhaustive()
    }
}

/// How [`NeonCli::exec`] runs a command.
#[derive(Default)]
struct Exec<'a> {
    /// The working directory.
    dir: Option<&'a Path>,
    /// Extra environment.
    env: Option<&'a BTreeMap<String, String>>,
}

impl NeonCli {
    /// The CLI [`locate_neon`] finds; [`NeonError::NotInstalled`] when there is none. New
    /// databases are waited for as long as [`NEON_DATABASE_WAIT_VAR`] says.
    pub fn new() -> Result<Self, NeonError> {
        let mut cli = locate_neon(None)
            .map(Self::with_program)
            .ok_or(NeonError::NotInstalled)?;
        if let Some(wait) = std::env::var(NEON_DATABASE_WAIT_VAR)
            .ok()
            .and_then(|s| DatabaseWait::from_secs(&s))
        {
            cli.wait = wait;
        }
        Ok(cli)
    }

    /// The CLI at `program`.
    pub fn with_program(program: impl Into<PathBuf>) -> Self {
        NeonCli {
            program: program.into(),
            probe: Arc::new(PgProbe),
            wait: DatabaseWait::default(),
        }
    }

    /// Check new databases with `probe`, `wait` long, instead of a Postgres connection 30 times
    /// 2 s apart.
    pub fn with_database_probe(
        mut self,
        probe: Arc<dyn DatabaseProbe>,
        wait: DatabaseWait,
    ) -> Self {
        self.probe = probe;
        self.wait = wait;
        self
    }

    /// The program it runs.
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Run `neon <args> --output json` and return its stdout.
    async fn run(&self, args: &[&str]) -> Result<String, NeonError> {
        self.exec(args, Exec::default()).await
    }

    /// [`run`](Self::run) as `how` says.
    async fn exec(&self, args: &[&str], how: Exec<'_>) -> Result<String, NeonError> {
        let command = redact(args);
        let mut cmd = Command::new(&self.program);
        cmd.args(args)
            .args(["--output", "json"])
            .stdin(Stdio::null())
            .kill_on_drop(true);
        if let Some(dir) = how.dir {
            cmd.current_dir(dir);
        }
        if let Some(env) = how.env {
            cmd.envs(env);
        }
        let out = cmd.output().await.map_err(|source| match source.kind() {
            // A missing working directory is the caller's, not a missing CLI.
            std::io::ErrorKind::NotFound if how.dir.is_none_or(Path::is_dir) => {
                NeonError::NotInstalled
            }
            _ => NeonError::Io {
                command: command.clone(),
                source,
            },
        })?;
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        if !out.status.success() {
            return Err(if is_auth_error(&stderr) {
                NeonError::NotAuthenticated(stderr)
            } else {
                // `neon deploy` reports some failures on stdout.
                let stderr = if stderr.is_empty() {
                    String::from_utf8_lossy(&out.stdout).trim().to_owned()
                } else {
                    stderr
                };
                NeonError::Failed { command, stderr }
            });
        }
        String::from_utf8(out.stdout).map_err(|e| NeonError::Parse {
            command,
            reason: e.to_string(),
        })
    }

    /// Run `args` and parse the first JSON value it prints.
    async fn json<T: DeserializeOwned>(&self, args: &[&str]) -> Result<T, NeonError> {
        let stdout = self.run(args).await?;
        parse(args, &stdout)
    }

    /// `neon-auth <args> --project-id <project> --branch <branch>`.
    async fn auth<T: DeserializeOwned>(
        &self,
        project: &str,
        branch: &str,
        args: &[&str],
    ) -> Result<T, NeonError> {
        self.json(&auth_args(project, branch, args)).await
    }

    /// [`auth`](Self::auth), ignoring the output (a sentence, not JSON).
    async fn auth_change(
        &self,
        project: &str,
        branch: &str,
        args: &[&str],
    ) -> Result<(), NeonError> {
        self.run(&auth_args(project, branch, args)).await.map(drop)
    }
}

fn auth_args<'a>(project: &'a str, branch: &'a str, args: &[&'a str]) -> Vec<&'a str> {
    let mut all = vec!["neon-auth"];
    all.extend_from_slice(args);
    all.extend(["--project-id", project, "--branch", branch]);
    all
}

fn parse<T: DeserializeOwned>(args: &[&str], stdout: &str) -> Result<T, NeonError> {
    first_json(stdout).map_err(|reason| NeonError::Parse {
        command: redact(args),
        reason,
    })
}

/// `args` joined, with the value of every `--env K=V` hidden.
fn redact(args: &[&str]) -> String {
    let mut out = Vec::with_capacity(args.len());
    let mut hide = false;
    for a in args {
        out.push(if hide {
            a.split_once('=').map_or_else(
                || "<redacted>".to_owned(),
                |(k, _)| format!("{k}=<redacted>"),
            )
        } else {
            (*a).to_owned()
        });
        hide = *a == "--env";
    }
    out.join(" ")
}

/// Whether `stderr` says the CLI isn't signed in.
fn is_auth_error(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    [
        "unauthorized",
        "not authenticated",
        "authentication",
        "401",
        "neon auth",
    ]
    .iter()
    .any(|needle| s.contains(needle))
}

/// The first JSON value in `text`, which several verbs surround with lines of text (a
/// `WARNING:` after `credentials create`, progress lines around `functions deploy`).
pub(super) fn first_json<T: DeserializeOwned>(text: &str) -> Result<T, String> {
    let mut last = String::from("no JSON in the output");
    for (at, _) in text
        .match_indices(['{', '['])
        .filter(|(at, _)| *at == 0 || text[..*at].ends_with('\n'))
    {
        let mut values = serde_json::Deserializer::from_str(&text[at..]).into_iter::<T>();
        match values.next() {
            Some(Ok(value)) => return Ok(value),
            Some(Err(e)) => last = e.to_string(),
            None => {}
        }
    }
    Err(last)
}

/// `GET /projects/<p>/branches`: the branches, and their annotations keyed by branch id.
#[derive(Deserialize)]
pub(super) struct ApiBranches {
    pub branches: Vec<Branch>,
    #[serde(default)]
    pub annotations: BTreeMap<String, ApiAnnotation>,
}

#[derive(Deserialize)]
pub(super) struct ApiAnnotation {
    #[serde(default)]
    pub value: BTreeMap<String, String>,
}

impl ApiBranches {
    /// The branches with their annotations filled in.
    pub fn into_branches(mut self) -> Vec<Branch> {
        for branch in &mut self.branches {
            if let Some(a) = self.annotations.remove(&branch.id) {
                branch.annotations = a.value;
            }
        }
        self.branches
    }
}

/// `connection-string --extended`.
#[derive(Deserialize)]
pub(super) struct Extended {
    pub connection_string: String,
    pub host: String,
    pub role: String,
    pub password: String,
    pub database: String,
    #[serde(default)]
    pub options: String,
}

impl From<Extended> for Connection {
    fn from(e: Extended) -> Self {
        Connection {
            url: SecretValue::new(e.connection_string),
            host: e.host,
            role: e.role,
            password: SecretValue::new(e.password),
            database: e.database,
            options: e.options,
        }
    }
}

/// `credentials create`.
#[derive(Deserialize)]
pub(super) struct CreatedCredential {
    pub token_id: String,
    /// The credential's bearer token, for the AI Gateway and Functions.
    #[serde(default)]
    pub api_token: String,
    /// The S3 secret access key, for object storage.
    #[serde(default)]
    pub s3_secret_access_key: String,
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

/// A database of `databases list`.
#[derive(Deserialize)]
struct Database {
    name: String,
    owner_name: String,
}

/// The database Neon creates with a project. `connection-string` and `databases create` only
/// pick a default while the branch has one database and one role; a branch that hosts more
/// (another service's database, a read-only role) needs both named.
const DEFAULT_DATABASE: &str = "neondb";

impl NeonCli {
    async fn database_list(&self, project: &str, branch: &str) -> Result<Vec<Database>, NeonError> {
        self.json(&[
            "databases",
            "list",
            "--project-id",
            project,
            "--branch",
            branch,
        ])
        .await
    }

    /// The branch's main database: `neondb` when it has one, else the first.
    async fn main_database(&self, project: &str, branch: &str) -> Result<Database, NeonError> {
        let mut dbs = self.database_list(project, branch).await?;
        if dbs.is_empty() {
            return Err(NeonError::Failed {
                command: "databases list".into(),
                stderr: format!("branch {branch} has no database"),
            });
        }
        let at = dbs
            .iter()
            .position(|d| d.name == DEFAULT_DATABASE)
            .unwrap_or(0);
        Ok(dbs.swap_remove(at))
    }
}

#[async_trait]
impl NeonControl for NeonCli {
    async fn auth_status(&self) -> Result<String, NeonError> {
        #[derive(Deserialize)]
        struct Me {
            #[serde(default)]
            login: Option<String>,
            #[serde(default)]
            email: Option<String>,
        }
        let me: Me = self.json(&["me"]).await?;
        Ok(me.login.or(me.email).unwrap_or_default())
    }

    async fn branches(&self, project: &str) -> Result<Vec<Branch>, NeonError> {
        let path = format!("/projects/{project}/branches");
        let api: ApiBranches = self.json(&["api", &path]).await?;
        Ok(api.into_branches())
    }

    async fn create_branch(&self, project: &str, spec: &CreateBranch) -> Result<Branch, NeonError> {
        #[derive(Deserialize)]
        struct Created {
            branch: Branch,
        }
        let annotations = serde_json::to_string(&spec.annotations).unwrap_or_default();
        let mut args = vec![
            "branches",
            "create",
            "--project-id",
            project,
            "--name",
            &spec.name,
            "--no-secrets",
        ];
        if let Some(parent) = &spec.parent {
            args.extend(["--parent", parent]);
        }
        if let Some(at) = &spec.expires_at {
            args.extend(["--expires-at", at]);
        }
        if !spec.annotations.is_empty() {
            args.extend(["--annotation", &annotations]);
        }
        let mut created: Created = self.json(&args).await?;
        // The CLI stores annotations but doesn't print them back.
        created.branch.annotations = spec.annotations.clone();
        Ok(created.branch)
    }

    async fn delete_branch(&self, project: &str, id: &str) -> Result<(), NeonError> {
        self.run(&["branches", "delete", id, "--project-id", project])
            .await
            .map(drop)
    }

    async fn reset_branch(&self, project: &str, id: &str) -> Result<(), NeonError> {
        self.run(&["branches", "reset", id, "--parent", "--project-id", project])
            .await
            .map(drop)
    }

    async fn connection(
        &self,
        project: &str,
        branch: &str,
        database: Option<&str>,
        pooled: bool,
    ) -> Result<Connection, NeonError> {
        let mut args = vec![
            "connection-string",
            branch,
            "--project-id",
            project,
            "--extended",
        ];
        if pooled {
            args.push("--pooled");
        }
        let main;
        let db = match database {
            Some(db) => db,
            None => {
                main = self.main_database(project, branch).await?;
                main.name.as_str()
            }
        };
        args.extend(["--database-name", db]);
        let extended: Extended = self.json(&args).await?;
        Ok(extended.into())
    }

    async fn databases(&self, project: &str, branch: &str) -> Result<Vec<String>, NeonError> {
        let dbs = self.database_list(project, branch).await?;
        Ok(dbs.into_iter().map(|d| d.name).collect())
    }

    async fn create_database(
        &self,
        project: &str,
        branch: &str,
        name: &str,
    ) -> Result<(), NeonError> {
        // Owned like the main database, by the role `connection-string` connects as.
        let owner = self.main_database(project, branch).await?.owner_name;
        self.run(&[
            "databases",
            "create",
            "--name",
            name,
            "--owner-name",
            &owner,
            "--project-id",
            project,
            "--branch",
            branch,
        ])
        .await?;
        // `databases create` returns before the branch's compute serves the new database.
        if self.wait.attempts == 0 {
            return Ok(());
        }
        let url = self
            .connection(project, branch, Some(name), false)
            .await?
            .url;
        let mut last = String::new();
        for attempt in 0..self.wait.attempts {
            if attempt > 0 {
                tokio::time::sleep(self.wait.delay).await;
            }
            match self.probe.connect(&url).await {
                Ok(()) => return Ok(()),
                Err(e) => last = e,
            }
        }
        Err(NeonError::DatabaseUnreachable {
            branch: branch.to_owned(),
            database: name.to_owned(),
            reason: last,
        })
    }

    async fn functions(&self, project: &str, branch: &str) -> Result<Vec<Function>, NeonError> {
        self.json(&[
            "functions",
            "list",
            "--project-id",
            project,
            "--branch",
            branch,
        ])
        .await
    }

    async fn storage(&self, project: &str, branch: &str) -> Result<Storage, NeonError> {
        let path = format!("/projects/{project}/branches/{branch}/storage");
        self.json(&["api", &path]).await
    }

    async fn buckets(&self, project: &str, branch: &str) -> Result<Vec<String>, NeonError> {
        let buckets: Vec<Named> = self
            .json(&[
                "buckets",
                "list",
                "--project-id",
                project,
                "--branch",
                branch,
            ])
            .await?;
        Ok(buckets.into_iter().map(|b| b.name).collect())
    }

    async fn create_bucket(
        &self,
        project: &str,
        branch: &str,
        name: &str,
    ) -> Result<(), NeonError> {
        // Prints a sentence, not JSON.
        self.run(&[
            "buckets",
            "create",
            name,
            "--project-id",
            project,
            "--branch",
            branch,
        ])
        .await
        .map(drop)
    }

    async fn create_credential(
        &self,
        project: &str,
        branch: &str,
        name: &str,
    ) -> Result<StorageCredential, NeonError> {
        let created: CreatedCredential = self
            .json(&[
                "credentials",
                "create",
                "--project-id",
                project,
                "--branch",
                branch,
                "--name",
                name,
                "--scope",
                "storage:read",
                "--scope",
                "storage:write",
            ])
            .await?;
        Ok(StorageCredential {
            token_id: created.token_id,
            secret_access_key: SecretValue::new(created.s3_secret_access_key),
        })
    }

    async fn ai_gateway(&self, project: &str, branch: &str) -> Result<AiGateway, NeonError> {
        let path = format!("/projects/{project}/branches/{branch}/ai_gateway");
        self.json(&["api", &path]).await
    }

    async fn create_ai_gateway_credential(
        &self,
        project: &str,
        branch: &str,
        name: &str,
    ) -> Result<AiGatewayCredential, NeonError> {
        let created: CreatedCredential = self
            .json(&[
                "credentials",
                "create",
                "--project-id",
                project,
                "--branch",
                branch,
                "--name",
                name,
                "--scope",
                "ai_gateway:invoke",
            ])
            .await?;
        if created.api_token.is_empty() {
            return Err(NeonError::Parse {
                command: "credentials create".into(),
                reason: "no `api_token` in the created credential".into(),
            });
        }
        Ok(AiGatewayCredential {
            token_id: created.token_id,
            token: SecretValue::new(created.api_token),
        })
    }

    async fn revoke_credential(
        &self,
        project: &str,
        branch: &str,
        token_id: &str,
    ) -> Result<(), NeonError> {
        self.run(&[
            "credentials",
            "revoke",
            token_id,
            "--project-id",
            project,
            "--branch",
            branch,
        ])
        .await
        .map(drop)
    }

    async fn deploy(
        &self,
        project: &str,
        branch: &str,
        options: &DeployOptions,
    ) -> Result<String, NeonError> {
        let mut args = vec![
            "deploy",
            "--project-id",
            project,
            "--branch",
            branch,
            "--no-env-pull",
        ];
        if options.update_existing {
            args.push("--update-existing");
        }
        if options.allow_protected {
            args.push("--allow-protected");
        }
        self.exec(
            &args,
            Exec {
                dir: Some(&options.dir),
                env: Some(&options.env),
            },
        )
        .await
    }

    async fn function_env(
        &self,
        project: &str,
        branch: &str,
        slug: &str,
    ) -> Result<Option<Vec<String>>, NeonError> {
        if !self
            .functions(project, branch)
            .await?
            .iter()
            .any(|f| f.slug == slug)
        {
            return Ok(None);
        }
        let args = [
            "functions",
            "get",
            slug,
            "--list-env-variables",
            "--project-id",
            project,
            "--branch",
            branch,
        ];
        let function: FunctionDetails = self.json(&args).await?;
        function
            .env_names()
            .map(Some)
            .ok_or_else(|| NeonError::Parse {
                command: redact(&args),
                reason: "the function has no deployment".into(),
            })
    }

    async fn set_function_env(
        &self,
        project: &str,
        branch: &str,
        slug: &str,
        src: &Path,
        env: &[(String, SecretValue)],
    ) -> Result<(), NeonError> {
        // Redeployed under the name it has: `neon.ts` must give one.
        let args = [
            "functions",
            "get",
            slug,
            "--project-id",
            project,
            "--branch",
            branch,
        ];
        let function: FunctionDetails = self.json(&args).await?;
        let name = function.name.unwrap_or_else(|| slug.to_owned());
        let src = std::path::absolute(src).map_err(|source| NeonError::Io {
            command: format!("resolving {}", src.display()),
            source,
        })?;
        let dir = tempfile::tempdir().map_err(|source| NeonError::Io {
            command: "creating a directory for neon.ts".into(),
            source,
        })?;
        let (neon_ts, values) = function_env_config(slug, &name, &src, env);
        std::fs::write(dir.path().join("neon.ts"), neon_ts).map_err(|source| NeonError::Io {
            command: "writing neon.ts".into(),
            source,
        })?;
        // The values reach the CLI only through its environment, which other users' processes
        // can't read (argv they can). `functions deploy` doesn't check a branch's protection
        // either.
        let args = [
            "deploy",
            "--project-id",
            project,
            "--branch",
            branch,
            "--no-env-pull",
            "--update-existing",
            "--allow-protected",
        ];
        self.exec(
            &args,
            Exec {
                dir: Some(dir.path()),
                env: Some(&values),
            },
        )
        .await
        .map(drop)
    }

    async fn neon_auth(&self, project: &str, branch: &str) -> Result<Option<NeonAuth>, NeonError> {
        let args = auth_args(project, branch, &["status"]);
        let stdout = self.run(&args).await?;
        // Off, it exits 0 and prints a sentence, even with `--output json`.
        if stdout.contains("not configured") {
            return Ok(None);
        }
        parse(&args, &stdout).map(Some)
    }

    async fn enable_neon_auth(
        &self,
        project: &str,
        branch: &str,
        database: &str,
    ) -> Result<(), NeonError> {
        self.auth_change(project, branch, &["enable", "--database-name", database])
            .await
    }

    async fn oauth_server(&self, project: &str, branch: &str) -> Result<OAuthServer, NeonError> {
        self.auth(project, branch, &["config", "oauth-server", "get"])
            .await
    }

    async fn update_oauth_server(
        &self,
        project: &str,
        branch: &str,
        update: &OAuthServerUpdate,
    ) -> Result<(), NeonError> {
        update.check()?;
        let mut args = vec!["config", "oauth-server", "update"];
        match update {
            OAuthServerUpdate::Resources(resources) => {
                args.push("--resources");
                args.extend(resources.iter().map(String::as_str));
            }
            OAuthServerUpdate::Enable {
                login_page,
                consent_page,
                mcp_resource,
            } => {
                args.extend([
                    "--enabled",
                    "--login-page",
                    login_page,
                    "--consent-page",
                    consent_page,
                ]);
                if let Some(mcp) = mcp_resource {
                    args.extend(["--mcp-resource", mcp]);
                }
            }
        }
        self.auth_change(project, branch, &args).await
    }

    async fn auth_domains(&self, project: &str, branch: &str) -> Result<Vec<String>, NeonError> {
        #[derive(Deserialize)]
        struct Domain {
            domain: String,
        }
        let domains: Vec<Domain> = self.auth(project, branch, &["domain", "list"]).await?;
        Ok(domains.into_iter().map(|d| d.domain).collect())
    }

    async fn add_auth_domain(
        &self,
        project: &str,
        branch: &str,
        domain: &str,
    ) -> Result<(), NeonError> {
        self.auth_change(project, branch, &["domain", "add", domain])
            .await
    }

    async fn oauth_clients(
        &self,
        project: &str,
        branch: &str,
    ) -> Result<Vec<OAuthClient>, NeonError> {
        self.auth(project, branch, &["oauth-client", "list"]).await
    }

    async fn create_oauth_client(
        &self,
        project: &str,
        branch: &str,
        client: &NewOAuthClient,
    ) -> Result<(), NeonError> {
        client.check()?;
        let mut args = vec![
            "oauth-client",
            "create",
            "--name",
            &client.name,
            "--type",
            "public",
        ];
        list_flag(&mut args, "--redirect-uris", &client.redirect_uris);
        list_flag(&mut args, "--resources", &client.resources);
        self.auth_change(project, branch, &args).await
    }

    async fn update_oauth_client(
        &self,
        project: &str,
        branch: &str,
        client_id: &str,
        update: &OAuthClientUpdate,
    ) -> Result<(), NeonError> {
        update.check()?;
        let mut args = vec!["oauth-client", "update", client_id];
        if let Some(uris) = &update.redirect_uris {
            list_flag(&mut args, "--redirect-uris", uris);
        }
        if let Some(resources) = &update.resources {
            list_flag(&mut args, "--resources", resources);
        }
        self.auth_change(project, branch, &args).await
    }

    async fn oauth_providers(
        &self,
        project: &str,
        branch: &str,
    ) -> Result<Vec<OAuthProvider>, NeonError> {
        self.auth(project, branch, &["oauth-provider", "list"])
            .await
    }
}

/// `flag v1 v2 …` (the requests' `check` keeps `values` from being empty: a bare flag is a
/// usage error).
fn list_flag<'a>(args: &mut Vec<&'a str>, flag: &'a str, values: &'a [String]) {
    if !values.is_empty() {
        args.push(flag);
        args.extend(values.iter().map(String::as_str));
    }
}

/// `functions get <slug> --list-env-variables`: the function itself, with the env names of its
/// deployments.
/// The variable of the CLI's process the `n`th value of a function's env is passed in:
/// one of trestle's, so a value named like one the CLI reads (`NEON_API_KEY`) doesn't change
/// what the CLI does.
const FUNCTION_ENV_VAR_PREFIX: &str = "TRESTLE_FUNCTION_ENV_";

/// The `neon.ts` that deploys the function `slug` (named `name`) from the built directory `src`
/// as it is, with `env`, and the process environment it reads the values from. The file holds
/// names only: each value is `process.env[…]` of a variable of [`FUNCTION_ENV_VAR_PREFIX`].
fn function_env_config(
    slug: &str,
    name: &str,
    src: &Path,
    env: &[(String, SecretValue)],
) -> (String, BTreeMap<String, String>) {
    let quote = |s: &str| serde_json::Value::from(s).to_string();
    let mut values = BTreeMap::new();
    let mut entries = String::new();
    for (i, (key, value)) in env.iter().enumerate() {
        let var = format!("{FUNCTION_ENV_VAR_PREFIX}{i}");
        entries.push_str(&format!(
            "        {}: process.env[{}]!,\n",
            quote(key),
            quote(&var)
        ));
        values.insert(var, value.expose().to_owned());
    }
    let ts = format!(
        "// Written by trestle to set the function's env; it holds no values.\n\
         export default {{\n  functions: {{\n    {slug}: {{\n      name: {name},\n      \
         source: {source},\n      bundler: \"none\",\n      env: {{\n{entries}      }},\n    \
         }},\n  }},\n}};\n",
        slug = quote(slug),
        name = quote(name),
        source = quote(&src.to_string_lossy()),
    );
    (ts, values)
}

#[derive(Deserialize)]
struct FunctionDetails {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    active_deployment: Option<DeploymentEnv>,
    #[serde(default)]
    current_deployment: Option<DeploymentEnv>,
}

#[derive(Deserialize)]
struct DeploymentEnv {
    #[serde(default)]
    environment: Vec<String>,
}

impl FunctionDetails {
    /// The active deployment's env names, else the current (still building) one's.
    fn env_names(self) -> Option<Vec<String>> {
        self.active_deployment
            .or(self.current_deployment)
            .map(|d| d.environment)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_json_value_wins_around_text() {
        let v: serde_json::Value =
            first_json("Function deployment triggered.\n{\"id\": 1}\nDone.\n").unwrap();
        assert_eq!(v["id"], 1);
        let v: serde_json::Value = first_json("{\"a\": [1]}\nWARNING: store it\n").unwrap();
        assert_eq!(v["a"][0], 1);
        // A `{` inside a line of text isn't the start of a value.
        let v: serde_json::Value = first_json("note {curly}\n[2]").unwrap();
        assert_eq!(v[0], 2);
        assert!(first_json::<serde_json::Value>("Bucket created").is_err());
    }

    #[test]
    fn auth_errors_are_told_apart() {
        assert!(is_auth_error("ERROR: Unauthorized. Run `neon auth`"));
        assert!(!is_auth_error("ERROR: branch not found"));
    }

    #[test]
    fn the_database_wait_reads_seconds() {
        let wait = DatabaseWait::from_secs("60").unwrap();
        assert_eq!((wait.attempts, wait.delay.as_secs()), (30, 2));
        assert_eq!(DatabaseWait::from_secs(" 3 ").unwrap().attempts, 2);
        assert_eq!(DatabaseWait::from_secs("0").unwrap().attempts, 0);
        assert!(DatabaseWait::from_secs("soon").is_none());
    }

    #[test]
    fn env_values_are_redacted() {
        assert_eq!(
            redact(&[
                "functions",
                "deploy",
                "f",
                "--env",
                "A=secret",
                "--env",
                "B"
            ]),
            "functions deploy f --env A=<redacted> --env <redacted>"
        );
    }

    #[test]
    fn a_function_without_an_active_deployment_reports_the_current_one() {
        let f: FunctionDetails = serde_json::from_str(
            r#"{"active_deployment": null, "current_deployment": {"environment": ["A"]}}"#,
        )
        .unwrap();
        assert_eq!(f.env_names().unwrap(), ["A"]);
        let f: FunctionDetails = serde_json::from_str(r#"{"slug": "f"}"#).unwrap();
        assert!(f.env_names().is_none());
    }
}
