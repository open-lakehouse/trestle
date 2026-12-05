//! [`FakeNeon`]: an in-memory [`NeonControl`] for tests (feature `testing`).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;

use super::cli::{ApiBranches, first_json};
use super::{
    AiGateway, AiGatewayCredential, Branch, Connection, CreateBranch, DeployOptions, Function,
    McpResource, NeonAuth, NeonControl, NeonError, NewOAuthClient, OAuthClient, OAuthClientUpdate,
    OAuthProvider, OAuthResource, OAuthServer, OAuthServerUpdate, Storage, StorageCredential,
};
use crate::secrets::SecretValue;

/// A call [`FakeNeon`] was asked to make.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NeonCall {
    /// [`create_branch`](NeonControl::create_branch) named this.
    CreateBranch(String),
    /// [`delete_branch`](NeonControl::delete_branch) of this id.
    DeleteBranch(String),
    /// [`reset_branch`](NeonControl::reset_branch) of this id.
    ResetBranch(String),
    /// [`create_database`](NeonControl::create_database): branch id, name.
    CreateDatabase(String, String),
    /// [`create_bucket`](NeonControl::create_bucket): branch id, name.
    CreateBucket(String, String),
    /// [`create_credential`](NeonControl::create_credential): branch id, token id.
    CreateCredential(String, String),
    /// [`revoke_credential`](NeonControl::revoke_credential): branch id, token id.
    RevokeCredential(String, String),
    /// [`deploy`](NeonControl::deploy): branch id, the directory.
    Deploy(String, std::path::PathBuf),
    /// [`set_function_env`](NeonControl::set_function_env): branch id, slug, the env names.
    SetFunctionEnv(String, String, Vec<String>),
    /// [`enable_neon_auth`](NeonControl::enable_neon_auth): branch id, database.
    EnableNeonAuth(String, String),
    /// [`update_oauth_server`](NeonControl::update_oauth_server): branch id.
    UpdateOAuthServer(String),
    /// [`add_auth_domain`](NeonControl::add_auth_domain): branch id, domain.
    AddAuthDomain(String, String),
    /// [`create_oauth_client`](NeonControl::create_oauth_client): branch id, name.
    CreateOAuthClient(String, String),
    /// [`update_oauth_client`](NeonControl::update_oauth_client): branch id, client id.
    UpdateOAuthClient(String, String),
}

/// A branch's Neon Auth.
#[derive(Clone, Default)]
struct FakeAuth {
    base_url: String,
    server: OAuthServer,
    domains: Vec<String>,
    clients: Vec<OAuthClient>,
    providers: Vec<OAuthProvider>,
}

#[derive(Clone, Default)]
struct FakeBranch {
    branch: Branch,
    functions: Vec<Function>,
    databases: Vec<String>,
    buckets: Vec<String>,
    /// Token id → secret.
    credentials: BTreeMap<String, String>,
    /// Whether its AI Gateway is enabled (never copied to a child: it is a branch setting).
    ai_gateway: bool,
    /// Each function's env names.
    function_env: BTreeMap<String, Vec<String>>,
    /// Its Neon Auth, when enabled (copied to a child: its data lives in the branch's database).
    auth: Option<FakeAuth>,
}

#[derive(Default)]
struct Inner {
    project: String,
    branches: Vec<FakeBranch>,
    calls: Vec<NeonCall>,
    signed_in: bool,
    next: u32,
    /// The functions (slug, env names) a [`deploy`](NeonControl::deploy) leaves on a branch.
    deploys: Vec<(String, Vec<String>)>,
}

/// One Neon project in memory, behaving as the spike found the real one does (`docs/neon.md`):
/// a new branch copies its parent's functions, buckets and credentials at creation, a reset
/// leaves functions alone, and annotations are kept. Every change is recorded
/// ([`calls`](Self::calls)).
#[derive(Clone)]
pub struct FakeNeon {
    inner: Arc<Mutex<Inner>>,
}

impl FakeNeon {
    /// The project `project` with one default branch, `main` (database `neondb`, storage
    /// enabled), signed in.
    pub fn new(project: &str) -> Self {
        Self::with_default_branch(project, "main")
    }

    /// [`new`](Self::new), with the default branch named `name` (id `br-<name>`): Neon names a
    /// project's default branch `main` or `production`, so code that needs the default
    /// branch must ask for it rather than assume a name.
    pub fn with_default_branch(project: &str, name: &str) -> Self {
        let main = FakeBranch {
            branch: Branch {
                id: format!("br-{name}"),
                name: name.into(),
                parent_id: None,
                expires_at: None,
                default: true,
                annotations: BTreeMap::new(),
            },
            databases: vec!["neondb".into()],
            ..FakeBranch::default()
        };
        FakeNeon {
            inner: Arc::new(Mutex::new(Inner {
                project: project.to_owned(),
                branches: vec![main],
                signed_in: true,
                ..Inner::default()
            })),
        }
    }

    /// The project as the spike captured it in `dir` (`tests/fixtures/neon/<version>/`): its
    /// branches with their annotations (`api-branches.json`, `branches-list.json`) and the
    /// functions on the default branch (`functions-list.json`).
    pub fn from_fixtures(project: &str, dir: &Path) -> Result<Self, String> {
        let read = |name: &str| {
            std::fs::read_to_string(dir.join(name)).map_err(|e| format!("{name}: {e}"))
        };
        let listed: Vec<Branch> = first_json(&read("branches-list.json")?)?;
        let annotated: ApiBranches = first_json(&read("api-branches.json")?)?;
        let annotated = annotated.into_branches();
        let functions: Vec<Function> = first_json(&read("functions-list.json")?)?;
        let fake = FakeNeon::new(project);
        {
            let mut inner = fake.lock();
            inner.branches = listed
                .into_iter()
                .map(|b| {
                    let annotations = annotated
                        .iter()
                        .find(|a| a.id == b.id)
                        .map(|a| a.annotations.clone())
                        .unwrap_or_default();
                    FakeBranch {
                        functions: if b.default {
                            functions.clone()
                        } else {
                            Vec::new()
                        },
                        databases: vec!["neondb".into()],
                        branch: Branch { annotations, ..b },
                        ..FakeBranch::default()
                    }
                })
                .collect();
        }
        Ok(fake)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Deploy the function `slug` on the branch `name_or_id`.
    pub fn deploy_function(&self, name_or_id: &str, slug: &str) {
        let mut inner = self.lock();
        if let Some(b) = inner.branches.iter_mut().find(|b| b.branch.is(name_or_id)) {
            let url = format!("https://{}-{slug}.compute.fake.neon.tech/", b.branch.id);
            b.functions.retain(|f| f.slug != slug);
            b.functions.push(Function {
                slug: slug.to_owned(),
                invocation_url: url,
            });
        }
    }

    /// Make [`deploy`](NeonControl::deploy) leave these functions (slug, env names) on the
    /// branch, as a `neon.ts` declaring them would.
    pub fn on_deploy(&self, functions: &[(&str, &[&str])]) {
        self.lock().deploys = functions
            .iter()
            .map(|(slug, env)| {
                (
                    (*slug).to_owned(),
                    env.iter().map(|e| (*e).to_owned()).collect(),
                )
            })
            .collect();
    }

    /// The env names of the function `slug` on the branch `name_or_id`.
    pub fn function_env_names(&self, name_or_id: &str, slug: &str) -> Vec<String> {
        self.lock()
            .branches
            .iter()
            .find(|b| b.branch.is(name_or_id))
            .and_then(|b| b.function_env.get(slug).cloned())
            .unwrap_or_default()
    }

    /// Add the sign-in provider `id` to the Neon Auth of the branch `name_or_id` (a no-op while
    /// it has none).
    pub fn add_oauth_provider(&self, name_or_id: &str, id: &str) {
        if let Some(auth) = self
            .lock()
            .branches
            .iter_mut()
            .find(|b| b.branch.is(name_or_id))
            .and_then(|b| b.auth.as_mut())
        {
            auth.providers.push(OAuthProvider {
                id: id.to_owned(),
                kind: "shared".into(),
            });
        }
    }

    /// Disable Neon Auth on the branch `name_or_id`, as `neon neon-auth disable` would.
    pub fn disable_neon_auth(&self, name_or_id: &str) {
        if let Some(b) = self
            .lock()
            .branches
            .iter_mut()
            .find(|b| b.branch.is(name_or_id))
        {
            b.auth = None;
        }
    }

    /// Sign the CLI out (or back in).
    pub fn set_signed_in(&self, signed_in: bool) {
        self.lock().signed_in = signed_in;
    }

    /// Every change asked of it, in order.
    pub fn calls(&self) -> Vec<NeonCall> {
        self.lock().calls.clone()
    }

    /// Enable (or disable) the AI Gateway of the branch `name_or_id`.
    pub fn set_ai_gateway(&self, name_or_id: &str, enabled: bool) {
        if let Some(b) = self
            .lock()
            .branches
            .iter_mut()
            .find(|b| b.branch.is(name_or_id))
        {
            b.ai_gateway = enabled;
        }
    }

    /// The credentials on the branch `name_or_id`, by token id.
    pub fn credentials(&self, name_or_id: &str) -> Vec<String> {
        self.lock()
            .branches
            .iter()
            .find(|b| b.branch.is(name_or_id))
            .map(|b| b.credentials.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn with_branch<T>(
        &self,
        project: &str,
        name_or_id: &str,
        f: impl FnOnce(&mut FakeBranch, &mut Vec<NeonCall>) -> T,
    ) -> Result<T, NeonError> {
        let mut inner = self.lock();
        check(&inner, project)?;
        let Inner {
            branches, calls, ..
        } = &mut *inner;
        let b = branches
            .iter_mut()
            .find(|b| b.branch.is(name_or_id))
            .ok_or_else(|| NeonError::NoSuchBranch(name_or_id.to_owned()))?;
        Ok(f(b, calls))
    }
}

impl FakeNeon {
    /// `f` on the Neon Auth of the branch; an error, as the CLI's, while it has none.
    fn with_auth<T>(
        &self,
        project: &str,
        name_or_id: &str,
        f: impl FnOnce(&mut FakeAuth, &str, &mut Vec<NeonCall>) -> T,
    ) -> Result<T, NeonError> {
        self.with_branch(project, name_or_id, |b, calls| match &mut b.auth {
            Some(auth) => Ok(f(auth, &b.branch.id, calls)),
            None => Err(NeonError::Failed {
                command: "neon-auth".into(),
                stderr: format!("Neon Auth is not configured for branch {}", b.branch.id),
            }),
        })?
    }
}

fn check(inner: &Inner, project: &str) -> Result<(), NeonError> {
    if !inner.signed_in {
        return Err(NeonError::NotAuthenticated("signed out".into()));
    }
    if inner.project != project {
        return Err(NeonError::Failed {
            command: format!("--project-id {project}"),
            stderr: "project not found".into(),
        });
    }
    Ok(())
}

#[async_trait]
impl NeonControl for FakeNeon {
    async fn auth_status(&self) -> Result<String, NeonError> {
        if self.lock().signed_in {
            Ok("fake-user".into())
        } else {
            Err(NeonError::NotAuthenticated("signed out".into()))
        }
    }

    async fn branches(&self, project: &str) -> Result<Vec<Branch>, NeonError> {
        let inner = self.lock();
        check(&inner, project)?;
        Ok(inner.branches.iter().map(|b| b.branch.clone()).collect())
    }

    async fn create_branch(&self, project: &str, spec: &CreateBranch) -> Result<Branch, NeonError> {
        let mut inner = self.lock();
        check(&inner, project)?;
        let parent = match &spec.parent {
            Some(p) => inner.branches.iter().find(|b| b.branch.is(p)),
            None => inner.branches.iter().find(|b| b.branch.default),
        }
        .cloned()
        .ok_or_else(|| NeonError::NoSuchBranch(spec.parent.clone().unwrap_or_default()))?;
        if inner.branches.iter().any(|b| b.branch.name == spec.name) {
            return Err(NeonError::Failed {
                command: "branches create".into(),
                stderr: format!("branch {} already exists", spec.name),
            });
        }
        inner.next += 1;
        let id = format!("br-fake-{}", inner.next);
        // A child gets a copy of the parent's functions (each under its own URL), buckets and
        // credentials, as the spike found.
        let child = FakeBranch {
            branch: Branch {
                id: id.clone(),
                name: spec.name.clone(),
                parent_id: Some(parent.branch.id.clone()),
                expires_at: spec.expires_at.clone(),
                default: false,
                annotations: spec.annotations.clone(),
            },
            functions: parent
                .functions
                .iter()
                .map(|f| Function {
                    slug: f.slug.clone(),
                    invocation_url: format!("https://{id}-{}.compute.fake.neon.tech/", f.slug),
                })
                .collect(),
            databases: parent.databases.clone(),
            buckets: parent.buckets.clone(),
            credentials: parent.credentials.clone(),
            ai_gateway: false,
            function_env: parent.function_env.clone(),
            auth: parent.auth.clone().map(|a| FakeAuth {
                base_url: a.base_url.replace(&parent.branch.id, &id),
                ..a
            }),
        };
        let branch = child.branch.clone();
        inner.branches.push(child);
        inner.calls.push(NeonCall::CreateBranch(spec.name.clone()));
        Ok(branch)
    }

    async fn delete_branch(&self, project: &str, id: &str) -> Result<(), NeonError> {
        let mut inner = self.lock();
        check(&inner, project)?;
        let before = inner.branches.len();
        inner.branches.retain(|b| b.branch.id != id);
        if inner.branches.len() == before {
            return Err(NeonError::NoSuchBranch(id.to_owned()));
        }
        inner.calls.push(NeonCall::DeleteBranch(id.to_owned()));
        Ok(())
    }

    async fn reset_branch(&self, project: &str, id: &str) -> Result<(), NeonError> {
        self.with_branch(project, id, |_, calls| {
            calls.push(NeonCall::ResetBranch(id.to_owned()))
        })
    }

    async fn connection(
        &self,
        project: &str,
        branch: &str,
        database: Option<&str>,
        pooled: bool,
    ) -> Result<Connection, NeonError> {
        self.with_branch(project, branch, |b, _| {
            let id = b.branch.id.trim_start_matches("br-");
            let host = format!(
                "ep-{id}{}.c-8.eu-central-1.aws.neon.tech",
                if pooled { "-pooler" } else { "" }
            );
            let database = database.unwrap_or("neondb").to_owned();
            let password = format!("fake-password-{id}");
            let options = "sslmode=require&channel_binding=require".to_owned();
            let userinfo = ["neondb_owner", password.as_str()].join(":");
            Connection {
                url: SecretValue::new(format!(
                    "postgresql://{userinfo}@{host}/{database}?{options}"
                )),
                host,
                role: "neondb_owner".into(),
                password: SecretValue::new(password),
                database,
                options,
            }
        })
    }

    async fn databases(&self, project: &str, branch: &str) -> Result<Vec<String>, NeonError> {
        self.with_branch(project, branch, |b, _| b.databases.clone())
    }

    async fn create_database(
        &self,
        project: &str,
        branch: &str,
        name: &str,
    ) -> Result<(), NeonError> {
        self.with_branch(project, branch, |b, calls| {
            b.databases.push(name.to_owned());
            calls.push(NeonCall::CreateDatabase(
                b.branch.id.clone(),
                name.to_owned(),
            ));
        })
    }

    async fn functions(&self, project: &str, branch: &str) -> Result<Vec<Function>, NeonError> {
        self.with_branch(project, branch, |b, _| b.functions.clone())
    }

    async fn storage(&self, project: &str, branch: &str) -> Result<Storage, NeonError> {
        self.with_branch(project, branch, |b, _| Storage {
            enabled: true,
            s3_endpoint: format!(
                "https://{}.storage.c-8.eu-central-1.aws.neon.tech",
                b.branch.id
            ),
            region: "eu-central-1".into(),
            force_path_style: true,
        })
    }

    async fn buckets(&self, project: &str, branch: &str) -> Result<Vec<String>, NeonError> {
        self.with_branch(project, branch, |b, _| b.buckets.clone())
    }

    async fn create_bucket(
        &self,
        project: &str,
        branch: &str,
        name: &str,
    ) -> Result<(), NeonError> {
        self.with_branch(project, branch, |b, calls| {
            b.buckets.push(name.to_owned());
            calls.push(NeonCall::CreateBucket(b.branch.id.clone(), name.to_owned()));
        })
    }

    async fn create_credential(
        &self,
        project: &str,
        branch: &str,
        name: &str,
    ) -> Result<StorageCredential, NeonError> {
        let n = {
            let mut inner = self.lock();
            inner.next += 1;
            inner.next
        };
        self.with_branch(project, branch, |b, calls| {
            let token_id = format!("nak_fake_{n:032}");
            let secret = format!("fake-s3-secret-{name}-{n}");
            b.credentials.insert(token_id.clone(), secret.clone());
            calls.push(NeonCall::CreateCredential(
                b.branch.id.clone(),
                token_id.clone(),
            ));
            StorageCredential {
                token_id,
                secret_access_key: SecretValue::new(secret),
            }
        })
    }

    async fn ai_gateway(&self, project: &str, branch: &str) -> Result<AiGateway, NeonError> {
        self.with_branch(project, branch, |b, _| AiGateway {
            enabled: b.ai_gateway,
            base_url: if b.ai_gateway {
                format!(
                    "https://{}-api.ai.c-8.eu-central-1.aws.neon.tech",
                    b.branch.id
                )
            } else {
                String::new()
            },
        })
    }

    async fn create_ai_gateway_credential(
        &self,
        project: &str,
        branch: &str,
        name: &str,
    ) -> Result<AiGatewayCredential, NeonError> {
        let n = {
            let mut inner = self.lock();
            inner.next += 1;
            inner.next
        };
        self.with_branch(project, branch, |b, calls| {
            let token_id = format!("nak_fake_{n:032}");
            let token = format!("nt_fake_{name}_{n}");
            b.credentials.insert(token_id.clone(), token.clone());
            calls.push(NeonCall::CreateCredential(
                b.branch.id.clone(),
                token_id.clone(),
            ));
            AiGatewayCredential {
                token_id,
                token: SecretValue::new(token),
            }
        })
    }

    async fn revoke_credential(
        &self,
        project: &str,
        branch: &str,
        token_id: &str,
    ) -> Result<(), NeonError> {
        self.with_branch(project, branch, |b, calls| {
            b.credentials.remove(token_id);
            calls.push(NeonCall::RevokeCredential(
                b.branch.id.clone(),
                token_id.to_owned(),
            ));
        })
    }

    async fn deploy(
        &self,
        project: &str,
        branch: &str,
        options: &DeployOptions,
    ) -> Result<String, NeonError> {
        let deploys = self.lock().deploys.clone();
        self.with_branch(project, branch, |b, calls| {
            for (slug, env) in deploys {
                let url = format!("https://{}-{slug}.compute.fake.neon.tech/", b.branch.id);
                b.functions.retain(|f| f.slug != slug);
                b.functions.push(Function {
                    slug: slug.clone(),
                    invocation_url: url,
                });
                // `neon deploy` leaves env it doesn't declare alone.
                let names = b.function_env.entry(slug).or_default();
                for name in env {
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
            }
            calls.push(NeonCall::Deploy(b.branch.id.clone(), options.dir.clone()));
            String::new()
        })
    }

    async fn function_env(
        &self,
        project: &str,
        branch: &str,
        slug: &str,
    ) -> Result<Option<Vec<String>>, NeonError> {
        self.with_branch(project, branch, |b, _| {
            b.functions
                .iter()
                .any(|f| f.slug == slug)
                .then(|| b.function_env.get(slug).cloned().unwrap_or_default())
        })
    }

    async fn set_function_env(
        &self,
        project: &str,
        branch: &str,
        slug: &str,
        _src: &Path,
        env: &[(String, SecretValue)],
    ) -> Result<(), NeonError> {
        self.with_branch(project, branch, |b, calls| {
            if !b.functions.iter().any(|f| f.slug == slug) {
                return Err(NeonError::Failed {
                    command: format!("functions deploy {slug}"),
                    stderr: format!("function {slug} not found"),
                });
            }
            let names = b.function_env.entry(slug.to_owned()).or_default();
            for (name, _) in env {
                if !names.contains(name) {
                    names.push(name.clone());
                }
            }
            calls.push(NeonCall::SetFunctionEnv(
                b.branch.id.clone(),
                slug.to_owned(),
                env.iter().map(|(k, _)| k.clone()).collect(),
            ));
            Ok(())
        })?
    }

    async fn neon_auth(&self, project: &str, branch: &str) -> Result<Option<NeonAuth>, NeonError> {
        self.with_branch(project, branch, |b, _| {
            b.auth.as_ref().map(|a| NeonAuth {
                base_url: a.base_url.clone(),
                jwks_url: format!("{}/.well-known/jwks.json", a.base_url),
            })
        })
    }

    async fn enable_neon_auth(
        &self,
        project: &str,
        branch: &str,
        database: &str,
    ) -> Result<(), NeonError> {
        self.with_branch(project, branch, |b, calls| {
            if b.auth.is_none() {
                b.auth = Some(FakeAuth {
                    base_url: format!(
                        "https://ep-{}.neonauth.c-8.eu-central-1.aws.neon.tech/{database}/auth",
                        b.branch.id
                    ),
                    ..FakeAuth::default()
                });
            }
            calls.push(NeonCall::EnableNeonAuth(
                b.branch.id.clone(),
                database.to_owned(),
            ));
        })
    }

    async fn oauth_server(&self, project: &str, branch: &str) -> Result<OAuthServer, NeonError> {
        self.with_auth(project, branch, |a, _, _| a.server.clone())
    }

    async fn update_oauth_server(
        &self,
        project: &str,
        branch: &str,
        update: &OAuthServerUpdate,
    ) -> Result<(), NeonError> {
        update.check()?;
        self.with_auth(project, branch, |a, id, calls| {
            match update {
                OAuthServerUpdate::Resources(resources) => {
                    a.server.resources = resources
                        .iter()
                        .map(|r| OAuthResource {
                            identifier: r.clone(),
                        })
                        .collect();
                }
                OAuthServerUpdate::Enable {
                    login_page,
                    consent_page,
                    mcp_resource,
                } => {
                    a.server.enabled = true;
                    a.server.login_page = Some(login_page.clone());
                    a.server.consent_page = Some(consent_page.clone());
                    if let Some(mcp) = mcp_resource {
                        a.server.mcp = Some(McpResource {
                            resource: Some(mcp.clone()),
                        });
                    }
                }
            }
            calls.push(NeonCall::UpdateOAuthServer(id.to_owned()));
        })
    }

    async fn auth_domains(&self, project: &str, branch: &str) -> Result<Vec<String>, NeonError> {
        self.with_auth(project, branch, |a, _, _| a.domains.clone())
    }

    async fn add_auth_domain(
        &self,
        project: &str,
        branch: &str,
        domain: &str,
    ) -> Result<(), NeonError> {
        self.with_auth(project, branch, |a, id, calls| {
            if !a.domains.iter().any(|d| d == domain) {
                a.domains.push(domain.to_owned());
            }
            calls.push(NeonCall::AddAuthDomain(id.to_owned(), domain.to_owned()));
        })
    }

    async fn oauth_clients(
        &self,
        project: &str,
        branch: &str,
    ) -> Result<Vec<OAuthClient>, NeonError> {
        self.with_auth(project, branch, |a, _, _| a.clients.clone())
    }

    async fn create_oauth_client(
        &self,
        project: &str,
        branch: &str,
        client: &NewOAuthClient,
    ) -> Result<(), NeonError> {
        client.check()?;
        let n = {
            let mut inner = self.lock();
            inner.next += 1;
            inner.next
        };
        self.with_auth(project, branch, |a, id, calls| {
            a.clients.push(OAuthClient {
                client_id: format!("fake-client-{n}"),
                name: client.name.clone(),
                kind: "public".into(),
                redirect_uris: client.redirect_uris.clone(),
                resources: client.resources.clone(),
            });
            calls.push(NeonCall::CreateOAuthClient(
                id.to_owned(),
                client.name.clone(),
            ));
        })
    }

    async fn update_oauth_client(
        &self,
        project: &str,
        branch: &str,
        client_id: &str,
        update: &OAuthClientUpdate,
    ) -> Result<(), NeonError> {
        update.check()?;
        self.with_auth(project, branch, |a, id, calls| {
            let client = a
                .clients
                .iter_mut()
                .find(|c| c.client_id == client_id)
                .ok_or_else(|| NeonError::Failed {
                    command: format!("neon-auth oauth-client update {client_id}"),
                    stderr: "client not found".into(),
                })?;
            if let Some(uris) = &update.redirect_uris {
                client.redirect_uris = uris.clone();
            }
            if let Some(resources) = &update.resources {
                client.resources = resources.clone();
            }
            calls.push(NeonCall::UpdateOAuthClient(
                id.to_owned(),
                client_id.to_owned(),
            ));
            Ok(())
        })?
    }

    async fn oauth_providers(
        &self,
        project: &str,
        branch: &str,
    ) -> Result<Vec<OAuthProvider>, NeonError> {
        self.with_auth(project, branch, |a, _, _| a.providers.clone())
    }
}
