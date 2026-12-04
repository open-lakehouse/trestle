//! A release's assets in `.trestle/` (gitignored), checked against its `SHA256SUMS` and
//! `manifest.json`, and `.trestle/release.ts` written from them.
//!
//! ```text
//! .trestle/
//!   release.ts                    neon.ts imports it
//!   v1.2.3/manifest.json
//!   v1.2.3/SHA256SUMS
//!   v1.2.3/dist/<slug>/           a function's unpacked zip: index.mjs, …
//!   v1.2.3/dist/<slug>.sha256     the zip it was unpacked from
//!   v1.2.3/cli/<target>/          the release's CLI tarball for this host, unpacked
//!   v1.2.3/cli/<target>.sha256    the tarball it was unpacked from
//! ```
//!
//! Every asset is checked twice before it is used: against `SHA256SUMS` and against the sum
//! `manifest.json` gives it (the manifest itself only against `SHA256SUMS`). Archives are
//! unpacked into a staging directory, refusing any entry that would leave it, and only then
//! moved into place.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, bail, ensure};
use async_trait::async_trait;
use olai_stack_topology::DeployConfig;
use olai_stack_topology::deploy_check::{is_plain_name, is_sha256};
use olai_stack_topology::distribution::{Asset, DISTRIBUTION_FILE, DistributionManifest};
use sha2::{Digest, Sha256};

use super::render::{RELEASE_TS, release_ts};

/// The directory the deploy engine owns, under the deploy repository.
pub const STATE_DIR: &str = ".trestle";

/// The release's checksums file (`sha256sum`'s format).
pub const SUMS_FILE: &str = "SHA256SUMS";

/// Overrides where [`GithubRelease`] downloads from (`<base>/v<version>/<asset>`), for a
/// mirror or a test server.
pub const RELEASE_BASE_URL_VAR: &str = "TRESTLE_RELEASE_BASE_URL";

/// The target triple this host runs: which of the release's [CLI
/// tarballs](DistributionManifest::cli) its steps come from.
pub const HOST_TARGET: &str = env!("OLAI_STACK_HOST_TARGET");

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

/// The source of `config`'s release: the directory `assets` when given, else the GitHub
/// release of `release.repository`.
pub fn release_source(
    config: &DeployConfig,
    assets: Option<&Path>,
) -> anyhow::Result<Box<dyn ReleaseSource>> {
    if let Some(dir) = assets {
        return Ok(Box::new(DirRelease(dir.to_owned())));
    }
    let repository = config.release.repository.as_deref().context(
        "deploy.toml sets no `release.repository`, the GitHub repository whose releases it \
         deploys (or give the assets' directory, --assets)",
    )?;
    Ok(Box::new(GithubRelease::new(
        repository,
        config.release.version(),
    )?))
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

/// A fetched release.
#[derive(Debug)]
pub struct Fetched {
    /// Its manifest.
    pub manifest: DistributionManifest,
    /// `.trestle/v<version>`, under the deploy repository.
    pub dir: PathBuf,
    /// Each deployed function's `source`, relative to the deploy repository.
    pub sources: BTreeMap<String, String>,
    /// The env `release.ts` leaves out until its functions' URLs are known (`<slug>.<VAR>`;
    /// see [`render`](super::render)).
    pub pending: Vec<String>,
    sums: BTreeMap<String, String>,
}

impl Fetched {
    /// Write `release.ts` under `root` again, its `${<SLUG>_FUNCTION_URL}` references resolved
    /// from `urls` (a branch's function URLs by slug). Returns, and keeps, what is still
    /// pending.
    pub fn render(
        &mut self,
        root: &Path,
        config: &DeployConfig,
        urls: &BTreeMap<String, String>,
    ) -> anyhow::Result<&[String]> {
        let rendered = release_ts(&self.manifest, config, &self.sources, urls)?;
        std::fs::write(root.join(RELEASE_TS), rendered.ts)?;
        self.pending = rendered.pending;
        Ok(&self.pending)
    }

    /// The function `slug`'s source in the deploy repository, relative to it.
    pub fn source(&self, slug: &str) -> PathBuf {
        self.sources
            .get(slug)
            .map(PathBuf::from)
            .unwrap_or_else(|| self.dir.join("dist").join(slug))
    }

    /// The release's CLI tarball for this host ([`HOST_TARGET`]), unpacked under
    /// `cli/<target>/`; fetched from `source` unless already unpacked from the same tarball.
    pub async fn cli(&self, source: &dyn ReleaseSource) -> anyhow::Result<PathBuf> {
        let asset = self.manifest.cli.get(HOST_TARGET).with_context(|| {
            format!(
                "release v{} ships no CLI for {HOST_TARGET} (it has {}), so its steps can't \
                 run here",
                self.manifest.version(),
                if self.manifest.cli.is_empty() {
                    "none".to_owned()
                } else {
                    self.manifest
                        .cli
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                },
            )
        })?;
        let dir = self.dir.join("cli");
        std::fs::create_dir_all(&dir)?;
        let unpacked = dir.join(HOST_TARGET);
        let marker = dir.join(format!("{HOST_TARGET}.sha256"));
        if !is_cached(&unpacked, &marker, asset) {
            let bytes = get_checked(source, asset, &self.sums).await?;
            unpack_tar_gz(&bytes, &unpacked)
                .with_context(|| format!("unpacking {}", asset.name))?;
            std::fs::write(&marker, format!("{}\n", asset.sha256))?;
        }
        Ok(unpacked)
    }
}

/// What [`fetch`] did with each function, for its report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Got {
    /// Downloaded (or read from the assets' directory) and unpacked.
    Downloaded,
    /// Already unpacked from the same zip.
    Cached,
}

/// Fetch `config`'s release from `source` into `<root>/.trestle/` and write `release.ts`.
/// Idempotent: a function already unpacked from the same zip isn't fetched again.
pub async fn fetch(
    root: &Path,
    config: &DeployConfig,
    source: &dyn ReleaseSource,
) -> anyhow::Result<(Fetched, BTreeMap<String, Got>)> {
    let version = config.release.version();
    let state = root.join(STATE_DIR);
    let dir = state.join(format!("v{version}"));
    std::fs::create_dir_all(dir.join("dist"))
        .with_context(|| format!("creating {}", dir.display()))?;
    // Ignored even in a repository whose .gitignore misses it.
    std::fs::write(state.join(".gitignore"), "*\n")?;

    let sums_text = source.get(SUMS_FILE).await?;
    let sums = parse_sums(std::str::from_utf8(&sums_text).context("SHA256SUMS is not UTF-8")?)?;
    let manifest_bytes = source.get(DISTRIBUTION_FILE).await?;
    verify(DISTRIBUTION_FILE, &manifest_bytes, &sums, None)?;
    let manifest = DistributionManifest::from_json(
        std::str::from_utf8(&manifest_bytes).context("manifest.json is not UTF-8")?,
    )?;
    ensure!(
        manifest.version() == version,
        "{} is release {}, but deploy.toml pins {version}",
        source.describe(),
        manifest.version()
    );
    std::fs::write(dir.join(SUMS_FILE), &sums_text)?;
    std::fs::write(dir.join(DISTRIBUTION_FILE), &manifest_bytes)?;

    let mut sources = BTreeMap::new();
    let mut got = BTreeMap::new();
    for slug in config.deployed(&manifest)? {
        let asset = &manifest.functions[slug].asset;
        let unpacked = dir.join("dist").join(slug);
        let marker = dir.join("dist").join(format!("{slug}.sha256"));
        if is_cached(&unpacked, &marker, asset) {
            got.insert(slug.to_owned(), Got::Cached);
        } else {
            let zip = get_checked(source, asset, &sums).await?;
            unpack_zip(&zip, &unpacked).with_context(|| format!("unpacking {}", asset.name))?;
            std::fs::write(&marker, format!("{}\n", asset.sha256))?;
            got.insert(slug.to_owned(), Got::Downloaded);
        }
        sources.insert(slug.to_owned(), relative(root, &unpacked));
    }

    let mut fetched = Fetched {
        manifest,
        dir,
        sources,
        pending: Vec::new(),
        sums,
    };
    fetched.render(root, config, &BTreeMap::new())?;
    Ok((fetched, got))
}

fn is_cached(unpacked: &Path, marker: &Path, asset: &Asset) -> bool {
    unpacked.is_dir() && std::fs::read_to_string(marker).is_ok_and(|s| s.trim() == asset.sha256)
}

/// `asset`'s bytes from `source`, checked against its size and both sums.
async fn get_checked(
    source: &dyn ReleaseSource,
    asset: &Asset,
    sums: &BTreeMap<String, String>,
) -> anyhow::Result<Vec<u8>> {
    let bytes = source.get(&asset.name).await?;
    ensure!(
        bytes.len() as u64 == asset.size,
        "{}: {} bytes, manifest.json says {}",
        asset.name,
        bytes.len(),
        asset.size
    );
    verify(&asset.name, &bytes, sums, Some(&asset.sha256))?;
    Ok(bytes)
}

/// A fresh staging directory beside `dest`.
fn staging_for(dest: &Path) -> anyhow::Result<PathBuf> {
    let parent = dest.parent().context("no parent directory")?;
    let staging = parent.join(format!(
        ".{}.partial",
        dest.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unpack")
    ));
    if staging.exists() {
        std::fs::remove_dir_all(&staging)?;
    }
    std::fs::create_dir_all(&staging)?;
    Ok(staging)
}

/// Move `staging` into place as `dest`, replacing it.
fn commit(staging: &Path, dest: &Path) -> anyhow::Result<()> {
    if dest.exists() {
        std::fs::remove_dir_all(dest)?;
    }
    std::fs::rename(staging, dest)?;
    Ok(())
}

/// Unpack a function zip into `dest`, replacing it. Entries must stay inside `dest`, and the
/// zip must hold an `index.mjs` (or `index.js`) at its root.
pub fn unpack_zip(zip: &[u8], dest: &Path) -> anyhow::Result<()> {
    let mut archive = zip::ZipArchive::new(Cursor::new(zip))?;
    let staging = staging_for(dest)?;
    let result = (|| {
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i)?;
            let Some(rel) = entry.enclosed_name() else {
                bail!("zip entry '{}' leaves the directory", entry.name());
            };
            let path = staging.join(rel);
            if entry.is_dir() {
                std::fs::create_dir_all(&path)?;
                continue;
            }
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let mut out = std::fs::File::create(&path)?;
            std::io::copy(&mut entry, &mut out)?;
            #[cfg(unix)]
            if let Some(mode) = entry.unix_mode() {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode & 0o755))?;
            }
        }
        ensure!(
            staging.join("index.mjs").is_file() || staging.join("index.js").is_file(),
            "no index.mjs at the zip's root"
        );
        Ok(())
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }
    commit(&staging, dest)
}

/// Whether `path` is relative and never climbs out of the directory it is joined to.
fn stays_inside(path: &Path) -> bool {
    path.components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// Unpack a `.tar.gz` (a release's CLI tarball) into `dest`, replacing it. Entries, and the
/// targets of links, must stay inside `dest`.
pub fn unpack_tar_gz(bytes: &[u8], dest: &Path) -> anyhow::Result<()> {
    let staging = staging_for(dest)?;
    let result = (|| {
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(Cursor::new(bytes)));
        for entry in archive.entries()? {
            let mut entry = entry?;
            let path = entry.path()?.into_owned();
            ensure!(
                stays_inside(&path),
                "tar entry '{}' leaves the directory",
                path.display()
            );
            if entry.header().entry_type().is_symlink()
                || entry.header().entry_type().is_hard_link()
            {
                let target = entry
                    .link_name()?
                    .with_context(|| format!("link '{}' has no target", path.display()))?;
                // A symlink's target is relative to its own directory.
                let resolved = path.parent().unwrap_or(Path::new("")).join(&target);
                ensure!(
                    target.is_relative() && normalizes_inside(&resolved),
                    "tar link '{}' points out of the directory ({})",
                    path.display(),
                    target.display()
                );
            }
            ensure!(
                entry.unpack_in(&staging)?,
                "tar entry '{}' leaves the directory",
                path.display()
            );
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }
    commit(&staging, dest)
}

/// Whether `path`, with its `..` applied, stays inside the directory it is relative to.
fn normalizes_inside(path: &Path) -> bool {
    let mut depth = 0usize;
    for c in path.components() {
        match c {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => return false,
            },
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

/// The program `name` (a plain name) in an unpacked CLI tarball: at its root, in `bin/`, or
/// in either under the tarball's one leading directory.
pub fn find_program(cli: &Path, name: &str) -> anyhow::Result<PathBuf> {
    ensure!(is_plain_name(name), "'{name}' is not a program name");
    let mut dirs = vec![cli.to_owned(), cli.join("bin")];
    if let Ok(entries) = std::fs::read_dir(cli) {
        let mut leading: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_dir() && !p.ends_with("bin"))
            .collect();
        leading.sort();
        for dir in leading {
            dirs.push(dir.join("bin"));
            dirs.push(dir);
        }
    }
    dirs.iter()
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .with_context(|| {
            format!(
                "the release's CLI tarball ({}) has no program '{name}'",
                cli.display()
            )
        })
}

/// `path` relative to `root` (with `/`), or as given when it isn't under it.
fn relative(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}
