//! Fakes for tests of code that drives the host's tools, its Neon binding or its runner (feature
//! `testing`).

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::toolchain::{CommandOutput, System};

/// A machine with the Databricks CLI (and nothing else), answering from canned output keyed
/// by the joined arguments; it records the calls. An unanswered call fails the way the CLI
/// does.
#[derive(Default)]
pub struct FakeCli {
    /// Whether `databricks` is on the `PATH`.
    pub installed: bool,
    /// The answers, by joined arguments (`auth token -p work -o json`).
    pub answers: Mutex<HashMap<String, io::Result<CommandOutput>>>,
    /// The calls so far, as joined arguments.
    pub calls: Mutex<Vec<String>>,
}

impl FakeCli {
    /// An installed CLI with no answers yet.
    pub fn new() -> Self {
        FakeCli {
            installed: true,
            ..Default::default()
        }
    }

    /// Answer `args` (joined by spaces) with `out`.
    pub fn answer(&self, args: &str, out: io::Result<CommandOutput>) {
        self.answers.lock().unwrap().insert(args.to_owned(), out);
    }

    /// Answer `databricks auth token -p <profile>` with `token`, expiring at `expiry`
    /// (RFC 3339).
    pub fn token(&self, profile: &str, token: &str, expiry: &str) {
        self.answer(
            &format!("auth token -p {profile} -o json"),
            ok(&format!(
                r#"{{"access_token":"{token}","token_type":"Bearer","expiry":"{expiry}","expires_in":86400}}"#
            )),
        );
    }
}

impl System for FakeCli {
    fn which(&self, name: &str) -> Option<PathBuf> {
        (self.installed && name == "databricks").then(|| "/opt/homebrew/bin/databricks".into())
    }

    fn locate_neon(&self) -> Option<PathBuf> {
        None
    }

    fn run(&self, _program: &Path, args: &[&str]) -> io::Result<CommandOutput> {
        let key = args.join(" ");
        self.calls.lock().unwrap().push(key.clone());
        match self.answers.lock().unwrap().get(&key) {
            Some(Ok(out)) => Ok(out.clone()),
            Some(Err(e)) => Err(io::Error::new(e.kind(), e.to_string())),
            None => Ok(failed(&format!("Error: no canned answer for {key}"))),
        }
    }
}

/// A command that succeeded and printed `stdout`.
pub fn ok(stdout: &str) -> io::Result<CommandOutput> {
    Ok(CommandOutput {
        success: true,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    })
}

/// A command that failed and printed `stderr`.
pub fn failed(stderr: &str) -> CommandOutput {
    CommandOutput {
        success: false,
        stdout: String::new(),
        stderr: stderr.to_owned(),
    }
}

/// A keychain in memory, for tests of the Neon binding: what it holds, by key. With
/// `refuse` set, every write fails.
#[derive(Default)]
pub struct MemorySecrets {
    /// The secrets, by key.
    pub values: Mutex<std::collections::BTreeMap<String, String>>,
    /// Fail every [`set`](crate::neon::SecretSink::set).
    pub refuse: std::sync::atomic::AtomicBool,
}

impl crate::neon::SecretSink for MemorySecrets {
    fn provider(&self) -> &str {
        "keychain"
    }

    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        if self.refuse.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(format!("refused to store {key}"));
        }
        self.values.lock().unwrap().insert(key.into(), value.into());
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<(), String> {
        self.values.lock().unwrap().remove(key);
        Ok(())
    }
}

/// What a [`MemorySecrets`] holds, as olai-stack-runtime's `keychain` provider: the
/// secrets the host mints into it resolve through this, as they resolve through the OS
/// keychain for the CLI.
#[derive(Clone, Default)]
pub struct MemoryProvider(pub std::sync::Arc<MemorySecrets>);

impl olai_stack_runtime::SecretProvider for MemoryProvider {
    fn name(&self) -> &str {
        "keychain"
    }

    fn get(
        &self,
        key: &str,
    ) -> Result<olai_stack_runtime::SecretValue, olai_stack_runtime::SecretError> {
        self.0
            .values
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .map(olai_stack_runtime::SecretValue::new)
            .ok_or_else(|| olai_stack_runtime::SecretError::Missing {
                provider: "keychain".into(),
                key: key.into(),
            })
    }
}

/// The version of the release [`release_fixture`] serves.
pub const FIXTURE_RELEASE: &str = "0.0.8";

/// The repository [`release_fixture`] pins to.
pub const FIXTURE_REPOSITORY: &str = "example/distribution";

/// The Neon Auth web origin [`release_fixture`]'s pins name.
pub const FIXTURE_WEB_ORIGIN: &str = "https://auth.example.com";

/// A tagged release's `manifest.json` and `SHA256SUMS` (`tests/fixtures/release-v0.0.8`), in
/// memory.
pub struct FixtureRelease;

#[async_trait::async_trait]
impl crate::release::ReleaseSource for FixtureRelease {
    async fn get(&self, name: &str) -> anyhow::Result<Vec<u8>> {
        Ok(match name {
            "manifest.json" => {
                include_bytes!("../tests/fixtures/release-v0.0.8/manifest.json").to_vec()
            }
            "SHA256SUMS" => include_bytes!("../tests/fixtures/release-v0.0.8/SHA256SUMS").to_vec(),
            other => anyhow::bail!("the fixture release has no {other}"),
        })
    }

    fn describe(&self) -> String {
        format!("the fixture release v{FIXTURE_RELEASE}")
    }
}

/// Releases that serve the fixture release, v[`FIXTURE_RELEASE`], whatever is asked for (so
/// another version is the wrong release), pinning new environments on Neon to it, of
/// [`FIXTURE_REPOSITORY`], with [`FIXTURE_WEB_ORIGIN`]. No test reaches the network.
pub fn release_fixture() -> crate::release::Releases {
    crate::release::Releases::new(fixture_defaults(), |_, _| Ok(Box::new(FixtureRelease)))
}

/// Releases that can't be fetched (offline), with [`release_fixture`]'s defaults.
pub fn offline_releases() -> crate::release::Releases {
    crate::release::Releases::new(fixture_defaults(), |_, _| anyhow::bail!("offline"))
}

fn fixture_defaults() -> crate::release::ReleaseDefaults {
    crate::release::ReleaseDefaults {
        version: Some(FIXTURE_RELEASE.into()),
        repository: Some(FIXTURE_REPOSITORY.into()),
        web_origin: Some(FIXTURE_WEB_ORIGIN.into()),
        hint: Some("choose another release".into()),
    }
}
