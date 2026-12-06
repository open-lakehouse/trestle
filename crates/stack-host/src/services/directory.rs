//! Which services an environment binds, and where each is reached: the Rust side of
//! `@open-lakehouse/host`'s `ServiceDirectory`.
//!
//! A front end lists [`ServiceInfo`]s (a key and a placement, never a URL or a credential)
//! and resolves a key to an [`Upstream`] on its own side, as the [proxy](super::proxy) does.
//! [`CurrentDirectory`] follows the environment a front end shows, under any services bound
//! by hand, which win.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::RwLock;

use serde::Serialize;
use url::Url;

/// Where a bound service runs, as far as a UI needs to know (`@open-lakehouse/host`'s
/// `Placement`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub enum Placement {
    /// A module of a local instance, or a service the front end runs in-process.
    Local,
    /// A function on a site outside the machine (a Neon branch).
    Remote,
}

/// A bound service, as a UI may see it: no URL, no credential.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct ServiceInfo {
    /// Its service key: the API its module serves, else its module id (`ServiceKeys`).
    pub key: String,
    pub placement: Placement,
}

/// A service's root: the URL its clients send their own paths under, by its key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct ServiceRoot {
    /// Its service key: the API its module serves, else its module id (`ServiceKeys`).
    pub key: String,
    pub url: String,
}

/// Where a service's requests go. Stays on the front end's own side: its headers may hold a
/// credential, so it is never serialized, and its `Debug` shows only the header names.
#[derive(Clone)]
pub struct Upstream {
    pub base_url: Url,
    pub placement: Placement,
    /// Added to every request, replacing any the caller sent under the same name.
    pub headers: Vec<(String, String)>,
}

impl fmt::Debug for Upstream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.headers.iter().map(|(n, _)| n.as_str()).collect();
        f.debug_struct("Upstream")
            .field("base_url", &self.base_url.as_str())
            .field("placement", &self.placement)
            .field("headers", &names)
            .finish()
    }
}

impl Upstream {
    pub fn new(base_url: Url, placement: Placement) -> Self {
        Upstream {
            base_url,
            placement,
            headers: Vec::new(),
        }
    }
}

/// A spec or a root that doesn't parse. Never holds a token.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ParseError(String);

/// Which services an environment binds.
pub trait ServiceDirectory: Send + Sync {
    /// The bound services, sorted by key.
    fn list(&self) -> Vec<ServiceInfo>;
    /// Where `key`'s requests go, if it is bound.
    fn resolve(&self, key: &str) -> Option<Upstream>;
}

/// A fixed set of bindings.
#[derive(Clone, Debug, Default)]
pub struct StaticDirectory(BTreeMap<String, Upstream>);

impl StaticDirectory {
    pub fn with(mut self, key: impl Into<String>, upstream: Upstream) -> Self {
        self.0.insert(key.into(), upstream);
        self
    }

    /// Parse services bound by hand: `key=url` pairs, comma-separated. A loopback URL (a local
    /// instance's gateway) is [`Placement::Local`], any other (a Neon Function) is
    /// [`Placement::Remote`].
    pub fn parse(spec: &str) -> Result<Self, ParseError> {
        spec.split(',')
            .map(str::trim)
            .filter(|pair| !pair.is_empty())
            .try_fold(StaticDirectory::default(), |dir, pair| {
                let (key, url) = pair
                    .split_once('=')
                    .ok_or_else(|| ParseError(format!("`{pair}` is not key=url")))?;
                let url =
                    Url::parse(url.trim()).map_err(|e| ParseError(format!("`{pair}`: {e}")))?;
                if !matches!(url.scheme(), "http" | "https") {
                    return Err(ParseError(format!("`{pair}`: not an http(s) URL")));
                }
                let placement = placement_of(&url);
                Ok(dir.with(key.trim(), Upstream::new(url, placement)))
            })
    }

    /// Whether `key` is bound.
    pub fn contains(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    /// The bound services with their roots, sorted by key: for a front end that shows where
    /// each is reached (none of them carries a credential: [`Upstream::headers`] aren't
    /// shown).
    pub fn roots(&self) -> Vec<(ServiceInfo, String)> {
        self.0
            .iter()
            .map(|(key, up)| {
                (
                    ServiceInfo {
                        key: key.clone(),
                        placement: up.placement,
                    },
                    up.base_url.to_string(),
                )
            })
            .collect()
    }
}

/// Where a hand-bound URL runs: on this machine when its host is loopback.
pub(crate) fn placement_of(url: &Url) -> Placement {
    let host = url.host_str().unwrap_or_default();
    let ip = host.trim_start_matches('[').trim_end_matches(']');
    let local = host == "localhost"
        || host.ends_with(".localhost")
        || ip
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if local {
        Placement::Local
    } else {
        Placement::Remote
    }
}

impl ServiceDirectory for StaticDirectory {
    fn list(&self) -> Vec<ServiceInfo> {
        self.0
            .iter()
            .map(|(key, up)| ServiceInfo {
                key: key.clone(),
                placement: up.placement,
            })
            .collect()
    }

    fn resolve(&self, key: &str) -> Option<Upstream> {
        self.0.get(key).cloned()
    }
}

/// The bearer token of each service, sent to its [`Placement::Remote`] upstreams only (a
/// service account's API key for a function, say). Never shown in `Debug` output.
#[derive(Clone, Default)]
pub struct ServiceTokens(BTreeMap<String, String>);

impl fmt::Debug for ServiceTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

impl ServiceTokens {
    pub fn with(mut self, key: impl Into<String>, token: impl Into<String>) -> Self {
        self.0.insert(key.into(), token.into());
        self
    }

    /// Parse `key=token` pairs, comma-separated. A token is everything after the first `=`.
    /// An error names the key, never the token.
    pub fn parse(spec: &str) -> Result<Self, ParseError> {
        spec.split(',')
            .map(str::trim)
            .filter(|pair| !pair.is_empty())
            .try_fold(ServiceTokens::default(), |tokens, pair| {
                let (key, token) = pair
                    .split_once('=')
                    .map(|(k, t)| (k.trim(), t.trim()))
                    .filter(|(k, t)| !k.is_empty() && !t.is_empty())
                    .ok_or_else(|| {
                        // Never echo the pair: it holds the token.
                        let key = pair.split('=').next().unwrap_or_default().trim();
                        ParseError(format!("the entry for `{key}` is not key=token"))
                    })?;
                if !token.bytes().all(|b| b.is_ascii_graphic()) {
                    return Err(ParseError(format!(
                        "the token for `{key}` is not printable ASCII"
                    )));
                }
                Ok(tokens.with(key, token))
            })
    }

    /// Whether no service has a token.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// `upstream` with `key`'s token as its `Authorization`, when it is remote.
    pub fn apply(&self, key: &str, mut upstream: Upstream) -> Upstream {
        if upstream.placement == Placement::Remote
            && let Some(token) = self.0.get(key)
        {
            upstream
                .headers
                .retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
            upstream
                .headers
                .push(("authorization".into(), format!("Bearer {token}")));
        }
        upstream
    }
}

/// The services of a running instance: its gateway roots (`local`) and the function URLs of
/// the Neon branch it runs on (`remote`). A function the gateway fronts is reached there, at
/// its gateway root, and still shows as remote; one it doesn't front is reached at its URL.
/// Refused when a root doesn't parse.
pub fn instance_directory(
    local: &[ServiceRoot],
    remote: &[ServiceRoot],
) -> Result<StaticDirectory, ParseError> {
    let parse = |root: &ServiceRoot| {
        Url::parse(&root.url).map_err(|e| ParseError(format!("`{}`: {e}", root.url)))
    };
    let mut dir = StaticDirectory::default();
    for root in local {
        if remote.iter().any(|r| r.key == root.key) {
            continue;
        }
        dir = dir.with(&root.key, Upstream::new(parse(root)?, Placement::Local));
    }
    for root in remote {
        let fronted = local.iter().find(|l| l.key == root.key);
        let url = parse(fronted.unwrap_or(root))?;
        dir = dir.with(&root.key, Upstream::new(url, Placement::Remote));
    }
    Ok(dir)
}

/// The services of the environment a front end shows, switched as it changes, under any
/// bound by hand ([`new`](Self::new)), which win. Remote ones carry their token
/// ([`with_tokens`](Self::with_tokens)).
pub struct CurrentDirectory {
    overrides: StaticDirectory,
    current: RwLock<StaticDirectory>,
    tokens: ServiceTokens,
}

impl CurrentDirectory {
    /// Bound by hand: `overrides`, ahead of whatever the current environment binds.
    pub fn new(overrides: StaticDirectory) -> Self {
        CurrentDirectory {
            overrides,
            current: RwLock::new(StaticDirectory::default()),
            tokens: ServiceTokens::default(),
        }
    }

    /// Send `tokens` to the remote upstreams of their services, bound by hand or not. A
    /// function the gateway fronts is remote too, so the gateway gets its token to forward.
    pub fn with_tokens(mut self, tokens: ServiceTokens) -> Self {
        self.tokens = tokens;
        self
    }

    /// Bind `dir` as the current environment's services ([`Host::directory`](crate::Host::directory)).
    pub fn set(&self, dir: StaticDirectory) {
        *self.current.write().expect("directory lock") = dir;
    }

    /// A running instance: its gateway roots (`local`) and the function URLs of the Neon
    /// branch it runs on (`remote`), as [`instance_directory`] binds them. Nothing changes
    /// when a root doesn't parse.
    pub fn set_instance(
        &self,
        local: &[ServiceRoot],
        remote: &[ServiceRoot],
    ) -> Result<(), ParseError> {
        self.set(instance_directory(local, remote)?);
        Ok(())
    }

    /// Where `key` of an instance with these roots is reached, current or not: what
    /// [`ServiceDirectory::resolve`] would give were it current (bound by hand first, its
    /// token on a remote upstream). For a front end's own clients of a service, which may
    /// target an instance that isn't current.
    pub fn resolve_instance(
        &self,
        local: &[ServiceRoot],
        remote: &[ServiceRoot],
        key: &str,
    ) -> Result<Option<Upstream>, ParseError> {
        let upstream = match self.overrides.resolve(key) {
            Some(upstream) => Some(upstream),
            None => instance_directory(local, remote)?.resolve(key),
        };
        Ok(upstream.map(|upstream| self.tokens.apply(key, upstream)))
    }

    /// No current environment: only what is bound by hand.
    pub fn clear(&self) {
        self.set(StaticDirectory::default());
    }
}

impl Default for CurrentDirectory {
    fn default() -> Self {
        CurrentDirectory::new(StaticDirectory::default())
    }
}

impl ServiceDirectory for CurrentDirectory {
    fn list(&self) -> Vec<ServiceInfo> {
        let mut list = self.overrides.list();
        for info in self.current.read().expect("directory lock").list() {
            if !list.iter().any(|i| i.key == info.key) {
                list.push(info);
            }
        }
        list.sort_by(|a, b| a.key.cmp(&b.key));
        list
    }

    fn resolve(&self, key: &str) -> Option<Upstream> {
        let upstream = self
            .overrides
            .resolve(key)
            .or_else(|| self.current.read().expect("directory lock").resolve(key))?;
        Some(self.tokens.apply(key, upstream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn root(key: &str, url: &str) -> ServiceRoot {
        ServiceRoot {
            key: key.into(),
            url: url.into(),
        }
    }

    fn bearer(up: &Upstream) -> Option<String> {
        up.headers
            .iter()
            .find(|(n, _)| n == "authorization")
            .map(|(_, v)| v.clone())
    }

    #[test]
    fn lists_without_urls() {
        let dir = StaticDirectory::default().with(
            "lineage",
            Upstream::new(url("http://127.0.0.1:1/"), Placement::Remote),
        );
        assert_eq!(
            dir.list(),
            vec![ServiceInfo {
                key: "lineage".into(),
                placement: Placement::Remote
            }]
        );
        assert_eq!(
            serde_json::to_value(&dir.list()[0]).unwrap(),
            serde_json::json!({"key": "lineage", "placement": "remote"})
        );
    }

    #[test]
    fn an_upstream_s_debug_hides_its_header_values() {
        let mut up = Upstream::new(url("https://fn.example/"), Placement::Remote);
        up.headers
            .push(("authorization".into(), "Bearer olk_secret".into()));
        let shown = format!("{up:?}");
        assert!(shown.contains("authorization"), "{shown}");
        assert!(!shown.contains("olk_secret"), "{shown}");
    }

    #[test]
    fn service_tokens_reach_remote_upstreams_only() {
        let tokens =
            ServiceTokens::parse(" unity-catalog = olk_ab_cd , headwaters=a.b-c_d ").unwrap();
        let remote = Upstream::new(url("https://uc.example/"), Placement::Remote);
        let local = Upstream::new(url("http://localhost:9080/"), Placement::Local);

        let uc = tokens.apply("unity-catalog", remote.clone());
        assert_eq!(
            uc.headers,
            [("authorization".to_string(), "Bearer olk_ab_cd".to_string())]
        );
        // Applied again, it replaces rather than adds.
        assert_eq!(tokens.apply("unity-catalog", uc).headers.len(), 1);
        assert!(tokens.apply("unity-catalog", local).headers.is_empty());
        assert!(tokens.apply("rustfs", remote).headers.is_empty());
        assert!(ServiceTokens::parse("").unwrap().is_empty());
    }

    #[test]
    fn service_token_errors_never_echo_the_token() {
        for spec in [
            "unity-catalog",
            "unity-catalog=",
            "=olk_secret",
            "unity-catalog=olk secret",
        ] {
            let err = ServiceTokens::parse(spec).unwrap_err().to_string();
            assert!(
                !err.contains("olk") && !err.contains("secret"),
                "{spec}: {err}"
            );
        }
        let tokens = ServiceTokens::parse("unity-catalog=olk_secret").unwrap();
        assert_eq!(format!("{tokens:?}"), r#"{"unity-catalog"}"#);
    }

    #[test]
    fn parses_services_bound_by_hand() {
        let dir = StaticDirectory::parse(" a=http://127.0.0.1:1/x , b=https://h ,").unwrap();
        assert_eq!(
            dir.list()
                .iter()
                .map(|s| s.key.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(
            dir.resolve("a").unwrap().base_url.as_str(),
            "http://127.0.0.1:1/x"
        );
        assert_eq!(dir.list()[0].placement, Placement::Local);
        assert_eq!(dir.list()[1].placement, Placement::Remote);
        assert!(dir.contains("a") && !dir.contains("c"));
        assert_eq!(dir.roots()[1].1, "https://h/");
        assert!(StaticDirectory::parse("nourl").is_err());
        assert!(StaticDirectory::parse("a=not a url").is_err());
        assert!(StaticDirectory::parse("a=file:///etc").is_err());
    }

    #[test]
    fn loopback_urls_are_local() {
        for (spec, placement) in [
            ("http://localhost:9080", Placement::Local),
            ("http://dev.localhost:9080", Placement::Local),
            ("http://127.0.0.1:9080", Placement::Local),
            ("http://[::1]:9080", Placement::Local),
            ("https://unitycatalog-x.fn.neon.tech", Placement::Remote),
            ("http://192.168.1.2:9080", Placement::Remote),
        ] {
            assert_eq!(placement_of(&url(spec)), placement, "{spec}");
        }
    }

    #[test]
    fn follows_the_current_environment_under_the_overrides() {
        let overrides = StaticDirectory::parse("smoke-echo=http://127.0.0.1:1/").unwrap();
        let dir = CurrentDirectory::new(overrides);
        assert_eq!(dir.list().len(), 1);
        assert!(dir.resolve("unity-catalog").is_none());

        dir.set_instance(
            &[
                root("unity-catalog", "http://localhost:9080/"),
                root("smoke-echo", "http://localhost:9999/"),
            ],
            &[],
        )
        .unwrap();
        let uc = dir.resolve("unity-catalog").unwrap();
        assert_eq!(uc.base_url.as_str(), "http://localhost:9080/");
        assert_eq!(uc.placement, Placement::Local);
        // Bound by hand wins.
        assert_eq!(
            dir.resolve("smoke-echo").unwrap().base_url.as_str(),
            "http://127.0.0.1:1/"
        );
        let keys: Vec<String> = dir.list().into_iter().map(|i| i.key).collect();
        assert_eq!(keys, ["smoke-echo", "unity-catalog"]);

        dir.clear();
        assert!(dir.resolve("unity-catalog").is_none());
        assert!(dir.resolve("smoke-echo").is_some());
    }

    #[test]
    fn remote_upstreams_carry_their_service_s_token() {
        let overrides =
            StaticDirectory::parse("headwaters=https://br-x-headwaters.compute.neon.tech/")
                .unwrap();
        let tokens =
            ServiceTokens::parse("unity-catalog=olk_uc,headwaters=olk_hw,rustfs=olk_fs").unwrap();
        let dir = CurrentDirectory::new(overrides).with_tokens(tokens);
        dir.set_instance(
            &[root("rustfs", "http://localhost:9080/")],
            &[root(
                "unity-catalog",
                "https://br-x-unitycatalog.compute.neon.tech/",
            )],
        )
        .unwrap();
        let bearer = |key: &str| bearer(&dir.resolve(key).unwrap());
        assert_eq!(bearer("unity-catalog").as_deref(), Some("Bearer olk_uc"));
        // Bound by hand, on a branch.
        assert_eq!(bearer("headwaters").as_deref(), Some("Bearer olk_hw"));
        // Local services never get one.
        assert_eq!(bearer("rustfs"), None);
    }

    #[test]
    fn an_instance_on_a_branch_binds_its_gateway_and_the_branch_s_functions() {
        let dir = CurrentDirectory::default();
        dir.set_instance(
            &[root("rustfs", "http://localhost:9080/")],
            &[root(
                "unity-catalog",
                "https://br-x-unitycatalog.compute.neon.tech/",
            )],
        )
        .unwrap();
        assert_eq!(dir.resolve("rustfs").unwrap().placement, Placement::Local);
        let uc = dir.resolve("unity-catalog").unwrap();
        assert_eq!(uc.placement, Placement::Remote);
        assert_eq!(
            uc.base_url.as_str(),
            "https://br-x-unitycatalog.compute.neon.tech/"
        );
        // A function the gateway fronts is reached there, still on the branch.
        dir.set_instance(
            &[
                root("rustfs", "http://localhost:9080/"),
                root("headwaters", "http://localhost:9080/lineage/"),
            ],
            &[root(
                "headwaters",
                "https://br-x-headwaters.compute.neon.tech/",
            )],
        )
        .unwrap();
        let hw = dir.resolve("headwaters").unwrap();
        assert_eq!(hw.placement, Placement::Remote);
        assert_eq!(hw.base_url.as_str(), "http://localhost:9080/lineage/");
        // The next instance replaces both.
        dir.set_instance(&[root("headwaters", "http://localhost:10080/")], &[])
            .unwrap();
        assert!(dir.resolve("unity-catalog").is_none());
        assert_eq!(dir.list().len(), 1);
    }

    #[test]
    fn resolves_an_instance_that_is_not_current() {
        let tokens = ServiceTokens::parse("unity-catalog=olk_uc").unwrap();
        let dir = CurrentDirectory::default().with_tokens(tokens);
        dir.set_instance(&[root("unity-catalog", "http://localhost:9080/")], &[])
            .unwrap();

        // Another instance, local: its own root, no token.
        let local = dir
            .resolve_instance(
                &[root("unity-catalog", "http://localhost:10080/")],
                &[],
                "unity-catalog",
            )
            .unwrap()
            .unwrap();
        assert_eq!(local.base_url.as_str(), "http://localhost:10080/");
        assert_eq!(local.placement, Placement::Local);
        assert_eq!(bearer(&local), None);

        // On a branch: the function, with its token.
        let remote = dir
            .resolve_instance(
                &[root("rustfs", "http://localhost:10080/")],
                &[root(
                    "unity-catalog",
                    "https://br-x-unitycatalog.compute.neon.tech/",
                )],
                "unity-catalog",
            )
            .unwrap()
            .unwrap();
        assert_eq!(remote.placement, Placement::Remote);
        assert_eq!(bearer(&remote).as_deref(), Some("Bearer olk_uc"));

        // Fronted by the gateway: reached there, still remote, still with the token.
        let fronted = dir
            .resolve_instance(
                &[root("unity-catalog", "http://localhost:10080/uc/")],
                &[root(
                    "unity-catalog",
                    "https://br-x-unitycatalog.compute.neon.tech/",
                )],
                "unity-catalog",
            )
            .unwrap()
            .unwrap();
        assert_eq!(fronted.base_url.as_str(), "http://localhost:10080/uc/");
        assert_eq!(bearer(&fronted).as_deref(), Some("Bearer olk_uc"));

        // Neither is bound now: the current one is untouched.
        assert_eq!(
            dir.resolve("unity-catalog").unwrap().base_url.as_str(),
            "http://localhost:9080/"
        );
        assert!(
            dir.resolve_instance(&[], &[], "unity-catalog")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn bound_by_hand_wins_for_any_instance() {
        let overrides =
            StaticDirectory::parse("unity-catalog=https://br-y-unitycatalog.compute.neon.tech/")
                .unwrap();
        let dir = CurrentDirectory::new(overrides);
        let uc = dir
            .resolve_instance(
                &[root("unity-catalog", "http://localhost:9080/")],
                &[],
                "unity-catalog",
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            uc.base_url.as_str(),
            "https://br-y-unitycatalog.compute.neon.tech/"
        );
    }

    #[test]
    fn a_bad_root_is_refused_and_changes_nothing() {
        let dir = CurrentDirectory::default();
        dir.set_instance(&[root("a", "http://localhost:1/")], &[])
            .unwrap();
        assert!(dir.set_instance(&[root("b", "not a url")], &[]).is_err());
        assert!(dir.resolve("a").is_some());
    }
}
