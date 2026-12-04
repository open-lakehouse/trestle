//! A branch's Neon Auth, reconciled with deploy.toml and the release's manifest after every
//! `neon deploy` (neon.ts can only switch Neon Auth on: `auth: true`). It sets:
//!
//! - the OAuth server's protected resources: one per deployed function with an OAuth resource;
//! - the trusted domains: adds missing ones, and reports others;
//! - when the release names its sign-in pages ([`AuthPages`]), the OAuth server, enabled with
//!   this branch's pages under the web origin;
//! - when the deploy config or the release names one, the CLI's public OAuth client.
//!
//! Neon Auth's settings live in the branch, so a new branch starts with its parent's; this
//! brings an existing branch in line. Idempotent: a second run changes nothing. On the default
//! branch it also warns about the production checklist items it can't set.

use anyhow::{Context, bail, ensure};
use olai_stack_runtime::neon::{
    NeonControl, NewOAuthClient, OAuthClient, OAuthClientUpdate, OAuthServerUpdate,
};
use olai_stack_topology::deploy_config::CliClient;
use olai_stack_topology::distribution::AuthPages;
use olai_stack_topology::{DeployConfig, DistributionManifest};

use super::Log;

/// What a branch's Neon Auth should be.
#[derive(Clone, Debug, PartialEq)]
pub struct AuthSetup {
    /// The OAuth resources, in deploy order.
    pub resources: Vec<String>,
    /// The trusted domains: the web origin, then deploy.toml's.
    pub trusted_domains: Vec<String>,
    /// The sign-in and consent pages, when the release ships them.
    pub pages: Option<(String, String)>,
    /// The CLI's public client, when the deploy config or the release names one.
    pub cli_client: Option<CliClient>,
}

/// Check that `auth_url` (`neon-auth status`'s `base_url`) is a Neon Auth URL:
/// `https://<host>/<id>/auth`, no port.
pub fn check_auth_url(auth_url: &str) -> anyhow::Result<()> {
    let url =
        url::Url::parse(auth_url).with_context(|| format!("not a Neon Auth URL: {auth_url}"))?;
    let path = url.path().trim_end_matches('/');
    let valid_path = path
        .strip_prefix('/')
        .and_then(|p| p.strip_suffix("/auth"))
        .is_some_and(|id| {
            !id.is_empty()
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        });
    ensure!(
        url.scheme() == "https" && url.port().is_none() && url.host_str().is_some() && valid_path,
        "not a Neon Auth URL: {auth_url}"
    );
    Ok(())
}

/// The pages `pages` names for a branch whose Auth URL is `auth_url`, under `web_origin`.
pub fn branch_pages(
    pages: &AuthPages,
    web_origin: &str,
    auth_url: &str,
) -> anyhow::Result<(String, String)> {
    check_auth_url(auth_url)?;
    Ok(pages.resolve(web_origin, auth_url))
}

/// The Neon Auth `config` wants for a branch whose Auth URL is `auth_url`.
pub fn desired(
    config: &DeployConfig,
    manifest: &DistributionManifest,
    auth_url: &str,
) -> anyhow::Result<AuthSetup> {
    let mut resources = Vec::new();
    for slug in config.deployed(manifest)? {
        let resource = config
            .settings(slug)
            .oauth_resource
            .or_else(|| manifest.functions[slug].oauth_resource.clone());
        if let Some(r) = resource {
            resources.push(r);
        }
    }
    let origin = config.web.origin.trim_end_matches('/').to_owned();
    let release = manifest.auth.as_ref();
    let pages = release
        .and_then(|a| a.pages.as_ref())
        .map(|p| branch_pages(p, &origin, auth_url))
        .transpose()?;
    let mut trusted_domains = vec![origin];
    for d in &config.auth.trusted_domains {
        if !trusted_domains.contains(d) {
            trusted_domains.push(d.clone());
        }
    }
    let cli_client = config.auth.cli_client.clone().or_else(|| {
        release
            .and_then(|a| a.cli_client.clone())
            .map(CliClient::from)
    });
    Ok(AuthSetup {
        resources,
        trusted_domains,
        pages,
        cli_client,
    })
}

fn same_set(a: &[String], b: &[String]) -> bool {
    let mut a = a.to_vec();
    let mut b = b.to_vec();
    a.sort();
    b.sort();
    a == b
}

/// What the CLI's public client needs.
#[derive(Debug, PartialEq)]
pub(crate) enum ClientChange {
    Create,
    /// Its redirect URIs and resources, by client id.
    Update(String),
    None,
}

/// The change the branch's OAuth `clients` need for `want` (with the `resources` it should
/// accept): one public client by its name, which this creates or updates but never replaces.
pub(crate) fn client_change(
    clients: &[OAuthClient],
    want: &CliClient,
    resources: &[String],
) -> anyhow::Result<ClientChange> {
    let named: Vec<_> = clients.iter().filter(|c| c.name == want.name).collect();
    Ok(match named.as_slice() {
        [] => ClientChange::Create,
        [client] if client.kind != "public" => bail!(
            "OAuth client '{}' is {}, not public; delete it to recreate it",
            want.name,
            client.kind
        ),
        [client] => {
            if same_set(&client.redirect_uris, &want.redirect_uris)
                && same_set(&client.resources, resources)
            {
                ClientChange::None
            } else {
                ClientChange::Update(client.client_id.clone())
            }
        }
        _ => bail!(
            "more than one OAuth client is named '{}'; delete the extras",
            want.name
        ),
    })
}

/// Reconcile the branch; returns the number of changes made, and logs each (and the notes) as
/// it goes.
pub async fn auth_setup(
    neon: &dyn NeonControl,
    project: &str,
    branch: &str,
    is_default: bool,
    config: &DeployConfig,
    manifest: &DistributionManifest,
    log: Log<'_>,
) -> anyhow::Result<usize> {
    let auth = neon
        .neon_auth(project, branch)
        .await?
        .with_context(|| format!("Neon Auth isn't enabled on {branch}"))?;
    let want = desired(config, manifest, &auth.base_url)?;
    let mut changed = 0;
    let mut change = |what: String| {
        log(&format!("→ {what}"));
        changed += 1;
    };

    // Protected resources: exactly the deployed functions'. Neon refuses an empty list, so a
    // deployment with none leaves the server's alone.
    let mut server = neon.oauth_server(project, branch).await?;
    let have: Vec<String> = server
        .resources
        .iter()
        .map(|r| r.identifier.clone())
        .collect();
    if want.resources.is_empty() {
        if !have.is_empty() {
            log(&format!(
                "  note: no deployed function has an OAuth resource; the server's ({}) are left \
                 alone",
                have.join(", ")
            ));
        }
    } else if !same_set(&want.resources, &have) {
        neon.update_oauth_server(
            project,
            branch,
            &OAuthServerUpdate::Resources(want.resources.clone()),
        )
        .await?;
        change(format!("OAuth resources: {}", want.resources.join(", ")));
    }

    // Trusted domains: added, never removed. Previews and local tools may add their own.
    let domains = neon.auth_domains(project, branch).await?;
    for domain in want.trusted_domains.iter().filter(|d| !domains.contains(d)) {
        neon.add_auth_domain(project, branch, domain).await?;
        change(format!("trusted domain {domain}"));
    }
    for domain in domains.iter().filter(|d| !want.trusted_domains.contains(d)) {
        log(&format!(
            "  note: trusted domain {domain} is not in deploy.toml; left alone"
        ));
    }

    // The OAuth server, with the release's pages: it can't be enabled without them.
    if let Some((login_page, consent_page)) = &want.pages
        && (!server.enabled
            || server.login_page.as_ref() != Some(login_page)
            || server.consent_page.as_ref() != Some(consent_page))
    {
        neon.update_oauth_server(
            project,
            branch,
            &OAuthServerUpdate::Enable {
                login_page: login_page.clone(),
                consent_page: consent_page.clone(),
                mcp_resource: None,
            },
        )
        .await?;
        change("OAuth server: enabled".into());
        server = neon.oauth_server(project, branch).await?;
        ensure!(server.enabled, "the OAuth server on {branch} didn't enable");
    }

    // The CLI's client, which can't exist without the server.
    if let Some(cli) = &want.cli_client {
        if !server.enabled {
            log(&format!(
                "  note: the OAuth server on {branch} is off (the release names no sign-in \
                 pages), so OAuth client '{}' isn't set up",
                cli.name
            ));
        } else {
            let clients = neon.oauth_clients(project, branch).await?;
            match client_change(&clients, cli, &want.resources)? {
                ClientChange::Create => {
                    neon.create_oauth_client(
                        project,
                        branch,
                        &NewOAuthClient {
                            name: cli.name.clone(),
                            redirect_uris: cli.redirect_uris.clone(),
                            resources: want.resources.clone(),
                        },
                    )
                    .await?;
                    change(format!("OAuth client '{}'", cli.name));
                }
                ClientChange::Update(client_id) => {
                    neon.update_oauth_client(
                        project,
                        branch,
                        &client_id,
                        &OAuthClientUpdate {
                            redirect_uris: Some(cli.redirect_uris.clone()),
                            resources: Some(want.resources.clone()),
                        },
                    )
                    .await?;
                    change(format!(
                        "OAuth client '{}': redirect URIs and resources",
                        cli.name
                    ));
                }
                ClientChange::None => {}
            }
        }
    }

    // Production checklist items that need credentials or a decision, so only reported
    // (https://neon.com/docs/auth/production-checklist.md).
    if is_default {
        let providers = neon.oauth_providers(project, branch).await?;
        if !providers.iter().any(|p| p.kind != "shared") {
            log(
                "  warning: the default branch has no sign-in provider with your own OAuth app \
                 (neon neon-auth oauth-provider add …)",
            );
        }
        for p in providers.iter().filter(|p| p.kind == "shared") {
            log(&format!(
                "  warning: the default branch uses Neon's shared {} OAuth app; it is meant for \
                 development",
                p.id
            ));
        }
    }

    if changed == 0 {
        log(&format!("→ Neon Auth on {branch}: up to date"));
    } else {
        log(&format!("→ Neon Auth on {branch}: {changed} change(s)"));
    }
    Ok(changed)
}
