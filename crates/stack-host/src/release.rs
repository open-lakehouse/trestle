//! Releases of a distribution: a GitHub repository whose releases publish a [distribution
//! manifest](olai_stack_topology::distribution) (`manifest.json`) with its assets, checked
//! against the release's `SHA256SUMS`.
//!
//! One release client for every front end: the [deploy engine](crate::deploy) fetches a
//! release into a deploy repository through [`fetch_manifest`], and an environment editor
//! plans an environment on Neon from its release's manifest through [`Releases`], which
//! fetches each release once and remembers a failed fetch for a while, so saving a draft as
//! you edit doesn't wait on the network every time while it is down.
//!
//! Which release a new environment on Neon is pinned to, and which repository and Neon Auth
//! web origin a pin without them names, is the front end's ([`ReleaseDefaults`]): a desktop
//! app pins the release it ships with, the CLI reads [`RELEASE_REPOSITORY_VAR`] and
//! [`RELEASE_WEB_ORIGIN_VAR`].

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use async_trait::async_trait;
use olai_stack_state::Draft;
use olai_stack_topology::deploy_check::{is_plain_name, is_sha256};
use olai_stack_topology::distribution::{DISTRIBUTION_FILE, DistributionManifest};
use olai_stack_topology::{Catalog, NeonRelease, on_neon};
use sha2::{Digest, Sha256};

/// The release's checksums file (`sha256sum`'s format).
pub const SUMS_FILE: &str = "SHA256SUMS";

/// Overrides where [`GithubRelease`] downloads from (`<base>/v<version>/<asset>`), for a
/// mirror or a test server.
pub const RELEASE_BASE_URL_VAR: &str = "TRESTLE_RELEASE_BASE_URL";

/// Where a release's assets come from.
#[async_trait]
pub trait ReleaseSource: Send + Sync {
    /// The asset `name`'s bytes.
    async fn get(&self, name: &str) -> anyhow::Result<Vec<u8>>;
    /// Where, for messages.
    fn describe(&self) -> String;
}

/// A GitHub release's assets: `https://github.com/<repo>/releases/download/v<version>/<name>`
/// ([`RELEASE_BASE_URL_VAR`] replaces the part before `/v<version>`).
pub struct GithubRelease {
    client: reqwest::Client,
    base: String,
}

impl GithubRelease {
    /// The release `v<version>` of `repository` (`owner/name`).
    pub fn new(repository: &str, version: &str) -> anyhow::Result<Self> {
        let base = std::env::var(RELEASE_BASE_URL_VAR)
            .ok()
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| format!("https://github.com/{repository}/releases/download"));
        let client = reqwest::Client::builder()
            .user_agent(concat!("olai-stack-host/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(GithubRelease {
            client,
            base: format!("{}/v{version}", base.trim_end_matches('/')),
        })
    }
}

#[async_trait]
impl ReleaseSource for GithubRelease {
    async fn get(&self, name: &str) -> anyhow::Result<Vec<u8>> {
        let url = format!("{}/{name}", self.base);
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .with_context(|| format!("downloading {url}"))?;
        let status = response.status();
        ensure!(status.is_success(), "downloading {url}: {status}");
        Ok(response
            .bytes()
            .await
            .with_context(|| format!("downloading {url}"))?
            .to_vec())
    }

    fn describe(&self) -> String {
        self.base.clone()
    }
}

/// A directory holding a release's assets, as a release pipeline leaves them before it
/// uploads them.
pub struct DirRelease(pub PathBuf);

#[async_trait]
impl ReleaseSource for DirRelease {
    async fn get(&self, name: &str) -> anyhow::Result<Vec<u8>> {
        let path = self.0.join(name);
        std::fs::read(&path).with_context(|| format!("reading {}", path.display()))
    }

    fn describe(&self) -> String {
        self.0.display().to_string()
    }
}

/// `SHA256SUMS` (`sha256sum`'s format): asset name → sha256.
pub fn parse_sums(text: &str) -> anyhow::Result<BTreeMap<String, String>> {
    let mut sums = BTreeMap::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let (sum, name) = line
            .split_once("  ")
            .or_else(|| line.split_once(" *"))
            .with_context(|| format!("SHA256SUMS line {}: not `<sha256>  <name>`", i + 1))?;
        ensure!(
            is_sha256(sum),
            "SHA256SUMS line {}: '{sum}' is not a sha256",
            i + 1
        );
        ensure!(
            is_plain_name(name),
            "SHA256SUMS line {}: '{name}' is not a file name",
            i + 1
        );
        ensure!(
            sums.insert(name.to_owned(), sum.to_owned()).is_none(),
            "SHA256SUMS lists {name} twice"
        );
    }
    Ok(sums)
}

/// The sha256 of `bytes`, in lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Check `bytes` against `SHA256SUMS`, and against `expected` (the manifest's sum) when
/// given.
pub fn verify(
    name: &str,
    bytes: &[u8],
    sums: &BTreeMap<String, String>,
    expected: Option<&str>,
) -> anyhow::Result<()> {
    let actual = sha256_hex(bytes);
    let listed = sums
        .get(name)
        .with_context(|| format!("{name} is not in the release's SHA256SUMS"))?;
    ensure!(
        *listed == actual,
        "{name}: sha256 {actual} doesn't match SHA256SUMS ({listed})"
    );
    if let Some(expected) = expected {
        ensure!(
            expected == actual,
            "{name}: sha256 {actual} doesn't match manifest.json ({expected})"
        );
    }
    Ok(())
}

/// A release's manifest, fetched and checked: listed in its `SHA256SUMS` with the sum of its
/// bytes, a manifest trestle reads, of the version asked for.
#[derive(Debug)]
pub struct CheckedManifest {
    /// `manifest.json`'s bytes.
    pub bytes: Vec<u8>,
    /// The same, as text.
    pub text: String,
    /// It, parsed.
    pub manifest: DistributionManifest,
    /// `SHA256SUMS`, as fetched.
    pub sums_text: Vec<u8>,
    /// It, parsed: asset name → sha256.
    pub sums: BTreeMap<String, String>,
}

/// Why [`fetch_manifest`] refused.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    /// The assets couldn't be fetched, or don't match `SHA256SUMS`.
    #[error("{0:#}")]
    Fetch(anyhow::Error),
    /// `manifest.json` isn't a distribution manifest trestle reads.
    #[error("{0}")]
    Unreadable(String),
    /// It is another release's manifest.
    #[error("it is release {found}'s manifest")]
    WrongVersion {
        /// The version it is.
        found: String,
    },
}

/// Fetch release `version`'s `manifest.json` from `source` (a leading `v` is fine), checked
/// against its `SHA256SUMS` and the version.
pub async fn fetch_manifest(
    source: &dyn ReleaseSource,
    version: &str,
) -> Result<CheckedManifest, ManifestError> {
    let version = version.strip_prefix('v').unwrap_or(version);
    let fetched = async {
        let sums_text = source.get(SUMS_FILE).await?;
        let sums = parse_sums(std::str::from_utf8(&sums_text).context("SHA256SUMS is not UTF-8")?)?;
        let bytes = source.get(DISTRIBUTION_FILE).await?;
        verify(DISTRIBUTION_FILE, &bytes, &sums, None)?;
        let text = String::from_utf8(bytes.clone()).context("manifest.json is not UTF-8")?;
        anyhow::Ok((sums_text, sums, bytes, text))
    };
    let (sums_text, sums, bytes, text) = fetched.await.map_err(ManifestError::Fetch)?;
    let manifest = DistributionManifest::from_json(&text)
        .map_err(|e| ManifestError::Unreadable(e.to_string()))?;
    if manifest.version() != version {
        return Err(ManifestError::WrongVersion {
            found: manifest.version().to_owned(),
        });
    }
    Ok(CheckedManifest {
        bytes,
        text,
        manifest,
        sums_text,
        sums,
    })
}

/// The environment variable naming the CLI's default release repository (`owner/name`): the
/// repository a pin without one names.
pub const RELEASE_REPOSITORY_VAR: &str = "TRESTLE_RELEASE_REPOSITORY";

/// The environment variable naming the CLI's default Neon Auth web origin (`https://…`): the
/// origin a pin without one names, which a deploy repository's `deploy.toml` needs.
pub const RELEASE_WEB_ORIGIN_VAR: &str = "TRESTLE_RELEASE_WEB_ORIGIN";

/// The front end's releases, as `neon::ProjectDefaults` is its Neon project: what an
/// environment that goes onto Neon is pinned to, and the repository and web origin a pin
/// without them names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReleaseDefaults {
    /// The version a draft that goes onto Neon is pinned to when it pins none (a desktop
    /// app's own). `None`: such a draft isn't pinned, and plans only once it is.
    pub version: Option<String>,
    /// The repository (`owner/name`) a pin without one names.
    pub repository: Option<String>,
    /// The origin serving the Neon Auth pages (`https://…`, no path) a pin without one names:
    /// `deploy.toml`'s `[web] origin`. `None`: a pin plans with Neon Functions to deploy only
    /// once it names one.
    pub web_origin: Option<String>,
    /// What to do when a release can't be fetched, in the front end's words (`choose another
    /// release in Settings`), appended to the error.
    pub hint: Option<String>,
}

impl ReleaseDefaults {
    /// The CLI's: no default version, the repository from [`RELEASE_REPOSITORY_VAR`] and the
    /// web origin from [`RELEASE_WEB_ORIGIN_VAR`].
    pub fn from_env() -> Self {
        let var = |name| {
            std::env::var(name)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        ReleaseDefaults {
            repository: var(RELEASE_REPOSITORY_VAR),
            web_origin: var(RELEASE_WEB_ORIGIN_VAR),
            ..Default::default()
        }
    }

    /// The pin a draft that goes onto Neon gets when it has none, naming the repository and
    /// the web origin.
    pub fn pin(&self) -> Option<NeonRelease> {
        Some(NeonRelease {
            version: self.version.clone()?,
            repository: self.repository.clone(),
            web_origin: self.web_origin.clone(),
        })
    }

    /// The repository `pin` names: its own, else the default.
    pub fn repository_of<'a>(&'a self, pin: &'a NeonRelease) -> Option<&'a str> {
        pin.repository.as_deref().or(self.repository.as_deref())
    }

    /// `pin`, naming its repository ([`repository_of`](Self::repository_of)) and its web
    /// origin: its own, else the default.
    pub fn resolve(&self, pin: &NeonRelease) -> NeonRelease {
        NeonRelease {
            repository: self.repository_of(pin).map(str::to_owned),
            web_origin: pin.web_origin.clone().or_else(|| self.web_origin.clone()),
            ..pin.clone()
        }
    }
}

/// Why a release's manifest isn't there. The message says which release, from where, and
/// what to do.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReleaseError {
    /// The pin names no repository, and the front end has no default.
    #[error(
        "release v{version} names no repository to fetch it from: pin one (`owner/name`), or \
         set {RELEASE_REPOSITORY_VAR}{}",
        or_hint(hint)
    )]
    NoRepository {
        version: String,
        hint: Option<String>,
    },
    /// It couldn't be fetched (offline, no such release, sums that don't match).
    #[error(
        "couldn't fetch release v{version}'s manifest from github.com/{repository} ({cause}). An \
         environment on Neon plans from its release: check your connection{}",
        or_hint(hint)
    )]
    Fetch {
        version: String,
        repository: String,
        cause: String,
        hint: Option<String>,
    },
    /// Its `manifest.json` isn't one trestle reads.
    #[error("release v{version}'s manifest.json isn't one trestle reads: {cause}")]
    Unreadable { version: String, cause: String },
    /// Its `manifest.json` is another release's.
    #[error("release v{version}'s manifest.json is v{found}'s")]
    WrongVersion { version: String, found: String },
}

fn or_hint(hint: &Option<String>) -> String {
    hint.as_deref()
        .map(|h| format!(", or {h}"))
        .unwrap_or_default()
}

/// How long one fetch may take before it fails.
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a failed fetch is remembered.
const FAILURE_TTL: Duration = Duration::from_secs(30);

/// Where a release's assets come from, by repository and version.
type SourceFor =
    dyn Fn(&str, &str) -> anyhow::Result<Box<dyn ReleaseSource>> + Send + Sync + 'static;

enum Cached {
    Manifest(String),
    Failed { error: ReleaseError, at: Instant },
}

/// Release manifests by (repository, version), fetched once (a release's assets never
/// change), with the front end's [`ReleaseDefaults`].
pub struct Releases {
    source: Box<SourceFor>,
    defaults: ReleaseDefaults,
    cache: Mutex<BTreeMap<(String, String), Cached>>,
}

impl Default for Releases {
    /// GitHub releases, with no defaults: nothing is pinned for you.
    fn default() -> Self {
        Releases::github(ReleaseDefaults::default())
    }
}

impl std::fmt::Debug for Releases {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Releases")
            .field("defaults", &self.defaults)
            .finish_non_exhaustive()
    }
}

impl Releases {
    /// Releases fetched from `source(repository, version)`.
    pub fn new(
        defaults: ReleaseDefaults,
        source: impl Fn(&str, &str) -> anyhow::Result<Box<dyn ReleaseSource>> + Send + Sync + 'static,
    ) -> Self {
        Releases {
            source: Box::new(source),
            defaults,
            cache: Mutex::new(BTreeMap::new()),
        }
    }

    /// Releases fetched from their GitHub releases ([`GithubRelease`]).
    pub fn github(defaults: ReleaseDefaults) -> Self {
        Releases::new(defaults, |repository, version| {
            Ok(Box::new(GithubRelease::new(repository, version)?))
        })
    }

    /// Releases read from `dir`, one release's assets (an offline mirror, tests).
    pub fn from_dir(defaults: ReleaseDefaults, dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        Releases::new(defaults, move |_, _| Ok(Box::new(DirRelease(dir.clone()))))
    }

    /// The front end's defaults.
    pub fn defaults(&self) -> &ReleaseDefaults {
        &self.defaults
    }

    /// The text of `pin`'s `manifest.json`, fetched on first use. Blocking: it runs the
    /// fetch on a thread of its own, with a runtime of its own, so it may be called from any
    /// context, but call it off an async runtime's worker threads (it can take
    /// twenty seconds).
    pub fn manifest(&self, pin: &NeonRelease) -> Result<String, ReleaseError> {
        let version = pin.version().to_owned();
        let Some(repository) = self.defaults.repository_of(pin).map(str::to_owned) else {
            return Err(ReleaseError::NoRepository {
                version,
                hint: self.defaults.hint.clone(),
            });
        };
        let key = (repository.clone(), version.clone());
        match self.cache.lock().unwrap().get(&key) {
            Some(Cached::Manifest(text)) => return Ok(text.clone()),
            Some(Cached::Failed { error, at }) if at.elapsed() < FAILURE_TTL => {
                return Err(error.clone());
            }
            _ => {}
        }
        let fetched = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|e| self.fetch_error(&repository, &version, e))?;
                    rt.block_on(self.fetch(&repository, &version))
                })
                .join()
                .unwrap_or_else(|_| {
                    Err(self.fetch_error(&repository, &version, "the fetch panicked"))
                })
        });
        let entry = match &fetched {
            Ok(text) => Cached::Manifest(text.clone()),
            Err(error) => Cached::Failed {
                error: error.clone(),
                at: Instant::now(),
            },
        };
        self.cache.lock().unwrap().insert(key, entry);
        fetched
    }

    fn fetch_error(
        &self,
        repository: &str,
        version: &str,
        cause: impl std::fmt::Display,
    ) -> ReleaseError {
        ReleaseError::Fetch {
            version: version.to_owned(),
            repository: repository.to_owned(),
            cause: cause.to_string(),
            hint: self.defaults.hint.clone(),
        }
    }

    async fn fetch(&self, repository: &str, version: &str) -> Result<String, ReleaseError> {
        let source = (self.source)(repository, version)
            .map_err(|e| self.fetch_error(repository, version, format!("{e:#}")))?;
        let checked = tokio::time::timeout(FETCH_TIMEOUT, fetch_manifest(source.as_ref(), version))
            .await
            .map_err(|_| {
                self.fetch_error(
                    repository,
                    version,
                    format!("timed out after {FETCH_TIMEOUT:?}"),
                )
            })?;
        match checked {
            Ok(checked) => Ok(checked.text),
            Err(ManifestError::Fetch(e)) => {
                Err(self.fetch_error(repository, version, format!("{e:#}")))
            }
            Err(ManifestError::Unreadable(cause)) => Err(ReleaseError::Unreadable {
                version: version.to_owned(),
                cause,
            }),
            Err(ManifestError::WrongVersion { found }) => Err(ReleaseError::WrongVersion {
                version: version.to_owned(),
                found,
            }),
        }
    }

    /// Give `draft` the release it plans from, if it runs on Neon ([`on_neon`]): pin the
    /// default ([`ReleaseDefaults::pin`]) when it pins none, give a pin without a web origin
    /// the default one, and fetch the pinned release's manifest when the draft holds none. A fetch that fails is the error (the pin is kept).
    /// A manifest the draft holds is left as it is, another release's too, so planning says
    /// it doesn't fit; [`set`](Self::set) replaces it.
    pub fn attach(&self, draft: &mut Draft, catalog: &Catalog) -> AttachResult {
        if !on_neon(&draft.manifest.selection, catalog) {
            return AttachResult::default();
        }
        let ctx = &mut draft.manifest.context;
        let mut changed = ctx.neon_release.is_none();
        if changed {
            match self.defaults.pin() {
                Some(pin) => ctx.neon_release = Some(pin),
                None => return AttachResult::default(),
            }
        }
        let pin = ctx.neon_release.as_mut().expect("pinned above");
        if pin.web_origin.is_none() && self.defaults.web_origin.is_some() {
            pin.web_origin = self.defaults.web_origin.clone();
            changed = true;
        }
        let release = pin.clone();
        // A manifest the draft holds is kept, even another release's: the plan then says it
        // doesn't fit the pin, rather than one given by hand being replaced unseen.
        if draft.release_manifest.is_some() {
            return AttachResult {
                changed,
                error: None,
            };
        }
        match self.manifest(&release) {
            Ok(text) => {
                draft.release_manifest = Some(text);
                AttachResult {
                    changed: true,
                    error: None,
                }
            }
            Err(error) => AttachResult {
                changed,
                error: Some(error),
            },
        }
    }

    /// Pin `draft` to `pin` and fetch its manifest. The draft is unchanged when the fetch
    /// fails.
    pub fn set(&self, draft: &mut Draft, pin: NeonRelease) -> Result<(), ReleaseError> {
        let text = self.manifest(&pin)?;
        draft.manifest.context.neon_release = Some(pin);
        draft.release_manifest = Some(text);
        Ok(())
    }
}

/// What [`Releases::attach`] did.
#[derive(Debug, Default)]
#[must_use]
pub struct AttachResult {
    /// The draft changed: save it.
    pub changed: bool,
    /// Its release's manifest couldn't be fetched: it doesn't plan until it is.
    pub error: Option<ReleaseError>,
}

#[cfg(test)]
mod tests;
