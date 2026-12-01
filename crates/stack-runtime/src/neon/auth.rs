//! Neon Auth on a branch: its status, OAuth server, trusted domains, OAuth clients and sign-in
//! providers, as `neon neon-auth …` prints them.

use serde::{Deserialize, Serialize};

/// A branch's Neon Auth, as `neon neon-auth status` prints it once it is enabled.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeonAuth {
    /// The Auth URL clients sign in at (`https://ep-….neonauth.<region>.aws.neon.tech/neondb/auth`).
    pub base_url: String,
}

/// A branch's Neon Auth OAuth server (`neon-auth config oauth-server get`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthServer {
    /// Whether it issues tokens.
    #[serde(default)]
    pub enabled: bool,
    /// The sign-in page it sends users to.
    #[serde(default)]
    pub login_page: Option<String>,
    /// The consent page it sends users to.
    #[serde(default)]
    pub consent_page: Option<String>,
    /// The MCP resource, when one is set.
    #[serde(default)]
    pub mcp: Option<McpResource>,
    /// The resources (token audiences) it issues tokens for.
    #[serde(default)]
    pub resources: Vec<OAuthResource>,
}

/// The MCP resource of an [`OAuthServer`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpResource {
    /// Its identifier.
    #[serde(default)]
    pub resource: Option<String>,
}

/// A resource an [`OAuthServer`] issues tokens for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthResource {
    /// Its identifier (a URL), the `aud` of its tokens.
    pub identifier: String,
}

/// A change to a branch's [`OAuthServer`] (`neon-auth config oauth-server update`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OAuthServerUpdate {
    /// Set the resources it issues tokens for (`--resources …`).
    Resources(Vec<String>),
    /// Enable it with these pages (`--enabled --login-page … --consent-page …
    /// [--mcp-resource …]`).
    Enable {
        /// The sign-in page.
        login_page: String,
        /// The consent page.
        consent_page: String,
        /// The MCP resource.
        mcp_resource: Option<String>,
    },
}

/// An OAuth client of a branch's Neon Auth (`neon-auth oauth-client list`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthClient {
    /// Its client id.
    pub client_id: String,
    /// Its name.
    pub name: String,
    /// `public` or `confidential`.
    #[serde(rename = "type")]
    pub kind: String,
    /// Where it may be redirected after sign-in.
    #[serde(default)]
    pub redirect_uris: Vec<String>,
    /// The resources it may ask tokens for.
    #[serde(default)]
    pub resources: Vec<String>,
}

/// A public OAuth client to create (`neon-auth oauth-client create --type public`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewOAuthClient {
    /// Its name.
    pub name: String,
    /// Where it may be redirected after sign-in.
    pub redirect_uris: Vec<String>,
    /// The resources it may ask tokens for.
    pub resources: Vec<String>,
}

/// A change to an [`OAuthClient`] (`neon-auth oauth-client update`); `None` leaves a field as
/// it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OAuthClientUpdate {
    /// Its redirect URIs.
    pub redirect_uris: Option<Vec<String>>,
    /// Its resources.
    pub resources: Option<Vec<String>>,
}

/// A sign-in provider of a branch's Neon Auth (`neon-auth oauth-provider list`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthProvider {
    /// Its id (`google`, `github`, …).
    pub id: String,
    /// `shared` (Neon's own OAuth app) or `custom`.
    #[serde(rename = "type")]
    pub kind: String,
}
