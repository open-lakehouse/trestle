//! The deploy engine against `FakeNeon`, an in-memory release and recording steps.
//!
//! The release is built here, with generic functions:
//!
//! - `api`: in the main database, an OAuth resource, and an env that refers to `jobs`' URL;
//! - `pdp`: in the main database; its schema step creates what `jobs` reads;
//! - `jobs`: in a database of its own, with an OAuth resource and a secret, and requiring
//!   `pdp` (it reads `pdp`'s schema).

use std::collections::BTreeMap;
use std::io::{Cursor, Write};
use std::sync::{Arc, Mutex};

use olai_stack_runtime::neon::{CreateBranch, FakeNeon, NeonCall};
use olai_stack_topology::DistributionManifest;
use olai_stack_topology::distribution::{
    Asset, AuthPages, Callers, CliClient, DISTRIBUTION_FILE, DISTRIBUTION_SCHEMA,
    DistributionFunction, ReleaseAuth, Step,
};

use super::release::{HOST_TARGET, SUMS_FILE, parse_sums, sha256_hex, unpack_tar_gz, verify};
use super::*;

// ---------------------------------------------------------------------------------------------
// Fixtures

/// An in-memory release; records what was asked of it.
#[derive(Default)]
struct MemRelease {
    assets: BTreeMap<String, Vec<u8>>,
    gets: Mutex<Vec<String>>,
}

#[async_trait]
impl ReleaseSource for MemRelease {
    async fn get(&self, name: &str) -> anyhow::Result<Vec<u8>> {
        self.gets.lock().unwrap().push(name.to_owned());
        self.assets
            .get(name)
            .cloned()
            .with_context(|| format!("no asset {name}"))
    }
    fn describe(&self) -> String {
        "memory".into()
    }
}

impl MemRelease {
    fn gets(&self) -> Vec<String> {
        std::mem::take(&mut self.gets.lock().unwrap())
    }

    /// Replace `name`'s bytes, keeping `SHA256SUMS` and the manifest's sums as they were.
    fn tamper(&mut self, name: &str) {
        let bytes = self.assets.get_mut(name).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
    }
}

fn function_zip(slug: &str) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut w = zip::ZipWriter::new(&mut buf);
        let opts: zip::write::SimpleFileOptions = Default::default();
        w.add_directory("lib/", opts).unwrap();
        w.start_file(format!("lib/{slug}.js"), opts).unwrap();
        w.write_all(b"export {};\n").unwrap();
        w.start_file("index.mjs", opts).unwrap();
        w.write_all(format!("// {slug}\n").as_bytes()).unwrap();
        w.finish().unwrap();
    }
    buf.into_inner()
}

/// A `.tar.gz` of `files` (path, contents, mode).
fn tar_gz(files: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    for (path, contents, mode) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(contents.len() as u64);
        header.set_mode(*mode);
        header.set_cksum();
        builder.append_data(&mut header, path, *contents).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// The release's CLI tarball: `migrate` and `admin` under a leading directory, as release
/// pipelines lay them out.
fn cli_tarball(version: &str) -> Vec<u8> {
    let dir = format!("example-{version}-{HOST_TARGET}");
    tar_gz(&[
        (&format!("{dir}/migrate"), b"#!/bin/sh\n", 0o755),
        (&format!("{dir}/admin"), b"#!/bin/sh\n", 0o755),
        (&format!("{dir}/README.md"), b"the CLI\n", 0o644),
    ])
}

fn asset(name: String, bytes: &[u8]) -> Asset {
    Asset {
        name,
        sha256: sha256_hex(bytes),
        size: bytes.len() as u64,
    }
}

fn step(phase: StepPhase, function: &str, argv: &[&str]) -> Step {
    Step {
        phase,
        function: function.into(),
        argv: argv.iter().map(|a| (*a).to_owned()).collect(),
        env: BTreeMap::from([("DATABASE_URL".into(), StepEnv::DirectUrl)]),
        schemas: Vec::new(),
    }
}

/// The release `version`: `api`, `pdp` and `jobs`, their steps, a CLI tarball for this host,
/// sign-in pages and a CLI client.
fn release(version: &str) -> MemRelease {
    let mut assets = BTreeMap::new();
    let mut functions = BTreeMap::new();
    for slug in ["api", "pdp", "jobs"] {
        let zip = function_zip(slug);
        let name = format!("{slug}-{version}.zip");
        let mut f = DistributionFunction {
            name: None,
            asset: asset(name.clone(), &zip),
            env: BTreeMap::new(),
            secrets: Vec::new(),
            optional_secrets: BTreeMap::new(),
            database: "neondb".into(),
            migrate: true,
            oauth_resource: None,
            triggers: BTreeMap::new(),
            requires: Vec::new(),
            schemas: Vec::new(),
            callers: Some(Callers::NeonAuth),
        };
        match slug {
            "pdp" => {
                // Its callers present their own tokens.
                f.callers = Some(Callers::Token);
                f.secrets = vec!["PDP_TOKEN_API".into()];
            }
            "api" => {
                f.oauth_resource = Some("https://api.example.com".into());
                f.env
                    .insert("JOBS_URL".into(), "${JOBS_FUNCTION_URL}".into());
                f.requires = vec!["jobs".into()];
            }
            "jobs" => {
                f.oauth_resource = Some("https://jobs.example.com".into());
                f.database = "jobs".into();
                f.secrets = vec!["JOBS_KEY".into()];
                f.requires = vec!["pdp".into()];
            }
            _ => {}
        }
        functions.insert(slug.to_owned(), f);
        assets.insert(name, zip);
    }
    let cli = cli_tarball(version);
    let cli_name = format!("example-{version}-{HOST_TARGET}.tar.gz");
    let manifest = DistributionManifest {
        schema: DISTRIBUTION_SCHEMA,
        version: version.into(),
        commit: Some("0123456789abcdef".into()),
        upstreams: BTreeMap::new(),
        functions,
        buckets: BTreeMap::new(),
        cli: BTreeMap::from([(HOST_TARGET.to_owned(), asset(cli_name.clone(), &cli))]),
        web: None,
        steps: vec![
            // The schema the others' grants live in, first.
            step(StepPhase::Migrate, "pdp", &["migrate", "pdp"]),
            step(StepPhase::Migrate, "api", &["migrate", "api"]),
            step(StepPhase::Migrate, "jobs", &["migrate", "jobs"]),
            step(StepPhase::PostApply, "api", &["admin", "seed"]),
        ],
        auth: Some(ReleaseAuth {
            pages: Some(AuthPages {
                login: "/a/{auth}/sign-in".into(),
                consent: "/a/{auth}/consent".into(),
            }),
            cli_client: Some(CliClient {
                name: "example CLI".into(),
                redirect_uris: vec!["http://127.0.0.1:8765/callback".into()],
            }),
        }),
    };
    assets.insert(
        DISTRIBUTION_FILE.into(),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    );
    assets.insert(cli_name, cli);
    let sums: String = assets
        .iter()
        .map(|(n, b)| format!("{}  {n}\n", sha256_hex(b)))
        .collect();
    assets.insert(SUMS_FILE.into(), sums.into_bytes());
    MemRelease {
        assets,
        ..Default::default()
    }
}

const CONFIG: &str = r#"
schema = 1
functions = ["api", "jobs", "pdp"]
[release]
version = "1.2.3"
repository = "example/release"
[web]
origin = "https://pages.example.com"
[[branches]]
match = "@default"
protected = true
[[branches]]
match = "preview/*"
parent = "staging"
ttl = "7d"
"#;

fn config() -> DeployConfig {
    DeployConfig::parse(CONFIG).unwrap()
}

/// A config without branch rules.
fn plain_config() -> DeployConfig {
    DeployConfig::parse(
        "schema = 1\nfunctions = [\"api\", \"jobs\", \"pdp\"]\n[release]\nversion = \"1.2.3\"\n[web]\norigin = \
         \"https://pages.example.com\"\n",
    )
    .unwrap()
}

fn repo() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("neon.ts"), "export default {};\n").unwrap();
    root
}

/// The steps run: their `argv`, with the env names and what they were given.
#[derive(Default)]
struct Steps(Mutex<Vec<String>>);

#[async_trait]
impl StepRunner for Steps {
    async fn run(
        &self,
        program: &Path,
        step: &Step,
        env: &[(String, SecretValue)],
    ) -> anyhow::Result<()> {
        assert!(program.is_file(), "{}", program.display());
        assert!(program.ends_with(&step.argv[0]), "{}", program.display());
        for (name, value) in env {
            let url = value.expose();
            assert_eq!(name, "DATABASE_URL");
            assert!(!url.contains("-pooler"), "a direct URL: {url}");
            assert!(url.contains("/neondb?"), "the main database: {url}");
        }
        self.0.lock().unwrap().push(step.argv.join(" "));
        Ok(())
    }
}

impl Steps {
    fn ran(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

#[derive(Default)]
struct Probes(Mutex<Vec<String>>);

#[async_trait]
impl Prober for Probes {
    async fn healthy(&self, slug: &str, _url: &str) -> anyhow::Result<()> {
        self.0.lock().unwrap().push(slug.to_owned());
        Ok(())
    }
}

/// Everything a test deploy drives, and what it logged.
struct Harness {
    neon: Arc<FakeNeon>,
    release: MemRelease,
    steps: Steps,
    probes: Probes,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Harness {
    fn new(release: MemRelease) -> Self {
        Self::on(FakeNeon::new("p"), release)
    }

    /// The harness on `neon`.
    fn on(neon: FakeNeon, release: MemRelease) -> Self {
        let neon = Arc::new(neon);
        neon.on_deploy(&[("api", &[]), ("jobs", &[]), ("pdp", &["PDP_TOKEN_API"])]);
        Harness {
            neon,
            release,
            steps: Steps::default(),
            probes: Probes::default(),
            lines: Arc::default(),
        }
    }

    async fn deploy(
        &self,
        root: &Path,
        branch: &str,
        config: &DeployConfig,
        options: &Options<'_>,
    ) -> anyhow::Result<Vec<Event>> {
        let lines = self.lines.clone();
        let log = move |l: &str| lines.lock().unwrap().push(l.to_owned());
        let deps = Deps {
            neon: self.neon.as_ref(),
            release: &self.release,
            steps: &self.steps,
            prober: &self.probes,
            log: &log,
        };
        super::deploy(&deps, root, "p", branch, config, options).await
    }

    async fn create_branch(&self, name: &str) {
        self.neon
            .create_branch(
                "p",
                &CreateBranch {
                    name: name.into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
}

fn ran(phase: StepPhase, argv: &str) -> Event {
    Event::Ran {
        phase,
        argv: argv.split(' ').map(str::to_owned).collect(),
    }
}

// ---------------------------------------------------------------------------------------------
// deploy

#[tokio::test]
async fn runs_the_steps_in_order_and_a_second_run_changes_nothing() {
    let root = repo();
    let h = Harness::new(release("1.2.3"));
    h.create_branch("staging").await;
    let config = config();

    let events = h
        .deploy(root.path(), "preview/pr-7", &config, &Options::default())
        .await
        .unwrap();
    assert_eq!(
        events,
        [
            Event::Fetched,
            Event::CreatedBranch {
                parent: Some("staging".into())
            },
            Event::EnabledAuth,
            Event::CreatedDatabase {
                name: "jobs".into()
            },
            // `api` requires `jobs`, which requires `pdp`: each runs its own step, in
            // manifest order.
            ran(StepPhase::Migrate, "migrate pdp"),
            ran(StepPhase::Migrate, "migrate api"),
            ran(StepPhase::Migrate, "migrate jobs"),
            Event::Deployed {
                allow_protected: false
            },
            // A new branch: jobs' URL is only known after the first.
            Event::Redeployed {
                resolved: vec!["api.JOBS_URL".into()]
            },
            ran(StepPhase::PostApply, "admin seed"),
            // Resources, the domain, the server, the client.
            Event::AuthSetup { changes: 4 },
            // The fake deploys with no env: jobs' key.
            Event::SecretsMissing { count: 1 },
            Event::Healthy {
                function: "api".into()
            },
            Event::Healthy {
                function: "jobs".into()
            },
            Event::Healthy {
                function: "pdp".into()
            },
        ]
    );
    assert_eq!(
        h.steps.ran(),
        ["migrate pdp", "migrate api", "migrate jobs", "admin seed"]
    );
    assert!(
        root.path().join(".trestle/v1.2.3/dist/pdp").is_dir(),
        "jobs requires pdp, so it ships"
    );

    let preview = neon::find_branch(h.neon.as_ref(), "p", "preview/pr-7")
        .await
        .unwrap();
    assert!(preview.is_owned());
    assert!(preview.expires_at.is_some(), "the rule's ttl");
    let ts = std::fs::read_to_string(root.path().join(RELEASE_TS)).unwrap();
    assert!(
        ts.contains(&format!(
            r#""JOBS_URL": "https://{}-jobs.compute.fake.neon.tech""#,
            preview.id
        )),
        "{ts}"
    );
    let created: Vec<_> = h
        .neon
        .calls()
        .into_iter()
        .filter(|c| {
            matches!(
                c,
                NeonCall::CreateDatabase(..)
                    | NeonCall::CreateBranch(_)
                    | NeonCall::EnableNeonAuth(..)
            )
        })
        .collect();
    assert_eq!(
        created,
        [
            NeonCall::CreateBranch("staging".into()),
            NeonCall::CreateBranch("preview/pr-7".into()),
            NeonCall::EnableNeonAuth(preview.id.clone(), "neondb".into()),
            NeonCall::CreateDatabase(preview.id.clone(), "jobs".into()),
        ]
    );
    let server = h.neon.oauth_server("p", "preview/pr-7").await.unwrap();
    assert!(server.enabled);
    assert!(
        server
            .login_page
            .as_deref()
            .is_some_and(|p| p.starts_with("https://pages.example.com/a/ep-")
                && p.ends_with("/auth/sign-in")),
        "{server:?}"
    );
    let lines = h.lines.lock().unwrap().join("\n");
    assert!(lines.contains("missing: jobs needs JOBS_KEY"), "{lines}");

    // Again: no branch, database or Neon Auth change, no redeploy, the same release.ts. The
    // steps run again (they are idempotent), and so does the one deploy.
    let changes = || -> Vec<NeonCall> {
        h.neon
            .calls()
            .into_iter()
            .filter(|c| !matches!(c, NeonCall::Deploy(..)))
            .collect()
    };
    let before = changes().len();
    h.release.gets();
    let events = h
        .deploy(root.path(), "preview/pr-7", &config, &Options::default())
        .await
        .unwrap();
    assert_eq!(
        events,
        [
            Event::Fetched,
            ran(StepPhase::Migrate, "migrate pdp"),
            ran(StepPhase::Migrate, "migrate api"),
            ran(StepPhase::Migrate, "migrate jobs"),
            Event::Deployed {
                allow_protected: false
            },
            ran(StepPhase::PostApply, "admin seed"),
            Event::AuthSetup { changes: 0 },
            Event::SecretsMissing { count: 1 },
            Event::Healthy {
                function: "api".into()
            },
            Event::Healthy {
                function: "jobs".into()
            },
            Event::Healthy {
                function: "pdp".into()
            },
        ]
    );
    assert_eq!(changes().len(), before, "{:?}", &changes()[before..]);
    assert_eq!(
        h.neon
            .calls()
            .iter()
            .filter(|c| matches!(c, NeonCall::Deploy(..)))
            .count(),
        3
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join(RELEASE_TS)).unwrap(),
        ts
    );
    assert_eq!(
        h.release.gets(),
        [SUMS_FILE, DISTRIBUTION_FILE],
        "nothing but the manifest and sums is fetched again"
    );
}

#[tokio::test]
async fn a_deployment_without_steps_needs_no_cli() {
    let root = repo();
    let mut rel = release("1.2.3");
    let mut manifest: DistributionManifest =
        serde_json::from_slice(&rel.assets[DISTRIBUTION_FILE]).unwrap();
    manifest.steps.clear();
    manifest.cli.clear();
    let bytes = serde_json::to_vec(&manifest).unwrap();
    let sums = String::from_utf8(rel.assets[SUMS_FILE].clone()).unwrap();
    let sums: String = sums
        .lines()
        .map(|l| {
            if l.ends_with(DISTRIBUTION_FILE) {
                format!("{}  {DISTRIBUTION_FILE}\n", sha256_hex(&bytes))
            } else {
                format!("{l}\n")
            }
        })
        .collect();
    rel.assets.insert(DISTRIBUTION_FILE.into(), bytes);
    rel.assets.insert(SUMS_FILE.into(), sums.into_bytes());
    let h = Harness::new(rel);
    let events = h
        .deploy(root.path(), "main", &plain_config(), &Options::default())
        .await
        .unwrap();
    assert!(!events.iter().any(|e| matches!(e, Event::Ran { .. })));
    assert!(h.steps.ran().is_empty());
    assert!(!h.release.gets().iter().any(|g| g.ends_with(".tar.gz")));
}

#[tokio::test]
async fn the_default_branch_is_protected_by_its_rule() {
    let root = repo();
    let h = Harness::new(release("1.2.3"));
    let events = h
        .deploy(root.path(), "main", &config(), &Options::default())
        .await
        .unwrap();
    assert!(
        events.contains(&Event::Deployed {
            allow_protected: true
        }),
        "{events:?}"
    );
}

#[tokio::test]
async fn at_default_is_the_project_s_default_branch_whatever_its_name() {
    for name in ["main", "production"] {
        let root = repo();
        let h = Harness::on(FakeNeon::with_default_branch("p", name), release("1.2.3"));
        let events = h
            .deploy(root.path(), "@default", &config(), &Options::default())
            .await
            .unwrap();
        // The branch exists: nothing is created, and its `@default` rule protects it.
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::CreatedBranch { .. })),
            "{events:?}"
        );
        assert!(
            events.contains(&Event::Deployed {
                allow_protected: true
            }),
            "{events:?}"
        );
        let id = format!("br-{name}");
        let calls = h.neon.calls();
        assert!(
            calls
                .iter()
                .any(|c| matches!(c, NeonCall::Deploy(b, _) if *b == id)),
            "{calls:?}"
        );
        assert!(
            !calls.iter().any(|c| matches!(c, NeonCall::CreateBranch(_))),
            "{calls:?}"
        );
        assert_eq!(h.neon.branches("p").await.unwrap().len(), 1);
        let lines = h.lines.lock().unwrap().clone();
        assert!(
            lines.contains(&format!("→ @default is {name}")),
            "{lines:?}"
        );
        assert_eq!(
            branch::resolve(h.neon.as_ref(), "p", "@default")
                .await
                .unwrap(),
            name
        );
        // `--allow-protected` is accepted on it, as on the default branch by name.
        let allow = Options {
            allow_protected: true,
            ..Options::default()
        };
        h.deploy(root.path(), "@default", &plain_config(), &allow)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn another_at_name_is_refused_before_anything_changes() {
    let root = repo();
    let h = Harness::new(release("1.2.3"));
    let e = h
        .deploy(root.path(), "@main", &config(), &Options::default())
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains("the only `@` name is `@default`"),
        "{e}"
    );
    assert!(h.neon.calls().is_empty(), "{:?}", h.neon.calls());
    assert!(!root.path().join(".trestle").exists());
    // Any other name is itself, whether or not the branch exists.
    assert_eq!(
        branch::resolve(h.neon.as_ref(), "p", "preview/pr-1")
            .await
            .unwrap(),
        "preview/pr-1"
    );
}

#[tokio::test]
async fn allow_protected_is_for_the_default_branch_only() {
    let root = repo();
    let h = Harness::new(release("1.2.3"));
    let config = plain_config();
    let allow = Options {
        allow_protected: true,
        ..Options::default()
    };

    // The default branch, with no rule: only with the flag.
    for (options, expected) in [(Options::default(), false), (allow.clone(), true)] {
        let events = h
            .deploy(root.path(), "main", &config, &options)
            .await
            .unwrap();
        assert!(
            events.contains(&Event::Deployed {
                allow_protected: expected
            }),
            "{events:?}"
        );
    }

    // Another branch, existing or not: refused before anything changes.
    h.create_branch("dev").await;
    let before = h.neon.calls().len();
    for branch in ["dev", "preview/pr-1"] {
        let e = h
            .deploy(root.path(), branch, &config, &allow)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("default branch only"), "{e}");
        assert!(e.to_string().contains(branch), "{e}");
    }
    assert_eq!(
        h.neon.calls().len(),
        before,
        "{:?}",
        &h.neon.calls()[before..]
    );
    assert!(
        neon::find_branch(h.neon.as_ref(), "p", "preview/pr-1")
            .await
            .is_err()
    );

    // A rule that says so protects any branch it matches, without the flag.
    let mut protected = config.clone();
    protected.branches = DeployConfig::parse(&format!(
        "{}\n[[branches]]\nmatch = \"dev\"\nprotected = true\n",
        "schema = 1\n[release]\nversion = \"1.2.3\"\n[web]\norigin = \"https://pages.example.com\""
    ))
    .unwrap()
    .branches;
    let events = h
        .deploy(root.path(), "dev", &protected, &Options::default())
        .await
        .unwrap();
    assert!(events.contains(&Event::Deployed {
        allow_protected: true
    }));
}

#[tokio::test]
async fn a_deployment_must_ship_what_its_functions_require() {
    let root = repo();
    let h = Harness::new(release("1.2.3"));
    let mut config = config();
    // `jobs` reads `pdp`'s schema: without `pdp`, its step wouldn't run.
    config.functions = Some(vec!["api".into(), "jobs".into()]);
    let e = h
        .deploy(root.path(), "main", &config, &Options::default())
        .await
        .unwrap_err();
    assert!(e.to_string().contains("jobs requires pdp"), "{e}");
    assert!(h.neon.calls().is_empty(), "{:?}", h.neon.calls());
    assert!(h.steps.ran().is_empty());
}

/// The release with `edit` applied to its manifest, its sums kept right.
fn edited(edit: impl FnOnce(&mut DistributionManifest)) -> MemRelease {
    let mut rel = release("1.2.3");
    let mut manifest: DistributionManifest =
        serde_json::from_slice(&rel.assets[DISTRIBUTION_FILE]).unwrap();
    edit(&mut manifest);
    let bytes = serde_json::to_vec(&manifest).unwrap();
    let sums: String = String::from_utf8(rel.assets[SUMS_FILE].clone())
        .unwrap()
        .lines()
        .map(|l| {
            if l.ends_with(DISTRIBUTION_FILE) {
                format!("{}  {DISTRIBUTION_FILE}\n", sha256_hex(&bytes))
            } else {
                format!("{l}\n")
            }
        })
        .collect();
    rel.assets.insert(DISTRIBUTION_FILE.into(), bytes);
    rel.assets.insert(SUMS_FILE.into(), sums.into_bytes());
    rel
}

#[tokio::test]
async fn a_function_that_doesnt_authenticate_its_callers_is_never_deployed() {
    let root = repo();
    let h = Harness::new(edited(|m| {
        m.functions.get_mut("api").unwrap().callers = None;
        m.functions.get_mut("jobs").unwrap().oauth_resource = None;
    }));
    let e = h
        .deploy(root.path(), "main", &config(), &Options::default())
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("reachable from the internet"), "{e}");
    assert!(e.contains("`api` doesn't say how it authenticates"), "{e}");
    assert!(
        e.contains("`jobs` authenticates its callers with Neon Auth, but has no OAuth resource"),
        "{e}"
    );
    assert!(!e.contains("`pdp`"), "pdp's callers bring tokens: {e}");
    assert!(h.neon.calls().is_empty(), "{:?}", h.neon.calls());
    assert!(h.steps.ran().is_empty());

    // deploy.toml may name the resource.
    let h = Harness::new(edited(|m| {
        m.functions.get_mut("jobs").unwrap().oauth_resource = None;
    }));
    let mut config = config();
    config.function.insert(
        "jobs".into(),
        olai_stack_topology::deploy_config::FunctionSettings {
            oauth_resource: Some("https://work.example.com".into()),
            ..Default::default()
        },
    );
    h.deploy(root.path(), "main", &config, &Options::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn needs_a_neon_ts() {
    let root = tempfile::tempdir().unwrap();
    let h = Harness::new(release("1.2.3"));
    let e = h
        .deploy(root.path(), "main", &config(), &Options::default())
        .await
        .unwrap_err();
    assert!(e.to_string().contains("no neon.ts"), "{e}");
    assert!(h.release.gets().is_empty());
}

#[tokio::test]
async fn a_failing_step_stops_the_deploy() {
    struct Failing;
    #[async_trait]
    impl StepRunner for Failing {
        async fn run(
            &self,
            _: &Path,
            step: &Step,
            _: &[(String, SecretValue)],
        ) -> anyhow::Result<()> {
            bail!("{} failed", step.argv.join(" "))
        }
    }
    let root = repo();
    let h = Harness::new(release("1.2.3"));
    let lines = h.lines.clone();
    let log = move |l: &str| lines.lock().unwrap().push(l.to_owned());
    let deps = Deps {
        neon: h.neon.as_ref(),
        release: &h.release,
        steps: &Failing,
        prober: &h.probes,
        log: &log,
    };
    let e = super::deploy(
        &deps,
        root.path(),
        "p",
        "main",
        &config(),
        &Options::default(),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("migrate pdp failed"), "{e}");
    assert!(
        !h.neon
            .calls()
            .iter()
            .any(|c| matches!(c, NeonCall::Deploy(..))),
        "nothing is deployed over a failed migration"
    );
}

#[tokio::test]
async fn a_release_without_this_host_s_cli_cannot_run_its_steps() {
    let root = repo();
    let mut rel = release("1.2.3");
    let mut manifest: DistributionManifest =
        serde_json::from_slice(&rel.assets[DISTRIBUTION_FILE]).unwrap();
    let cli = manifest.cli.remove(HOST_TARGET).unwrap();
    manifest
        .cli
        .insert("riscv64gc-unknown-none-elf".into(), cli);
    let bytes = serde_json::to_vec(&manifest).unwrap();
    let sums = format!(
        "{}{}  {DISTRIBUTION_FILE}\n",
        String::from_utf8(rel.assets[SUMS_FILE].clone())
            .unwrap()
            .lines()
            .filter(|l| !l.ends_with(DISTRIBUTION_FILE))
            .map(|l| format!("{l}\n"))
            .collect::<String>(),
        sha256_hex(&bytes)
    );
    rel.assets.insert(DISTRIBUTION_FILE.into(), bytes);
    rel.assets.insert(SUMS_FILE.into(), sums.into_bytes());
    let h = Harness::new(rel);
    let e = h
        .deploy(root.path(), "main", &config(), &Options::default())
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains(&format!("no CLI for {HOST_TARGET}")),
        "{e}"
    );
    assert!(e.to_string().contains("riscv64gc-unknown-none-elf"), "{e}");
}

// ---------------------------------------------------------------------------------------------
// release

#[test]
fn rejects_bad_sums() {
    assert!(parse_sums("nothex  a.zip\n").is_err());
    assert!(parse_sums(&format!("{}  ../a.zip\n", "0".repeat(64))).is_err());
    assert!(parse_sums(&format!("{0}  a\n{0}  a\n", "0".repeat(64))).is_err());
    let sums = parse_sums(&format!("{}  a.zip\n", sha256_hex(b"a"))).unwrap();
    assert_eq!(
        parse_sums(&format!("{} *a.zip\n", sha256_hex(b"a"))).unwrap(),
        sums,
        "binary mode"
    );
    verify("a.zip", b"a", &sums, None).unwrap();
    let e = verify("a.zip", b"b", &sums, None).unwrap_err();
    assert!(e.to_string().contains("doesn't match SHA256SUMS"), "{e}");
    let e = verify("b.zip", b"b", &sums, None).unwrap_err();
    assert!(
        e.to_string().contains("not in the release's SHA256SUMS"),
        "{e}"
    );
    let e = verify("a.zip", b"a", &sums, Some(&sha256_hex(b"x"))).unwrap_err();
    assert!(e.to_string().contains("doesn't match manifest.json"), "{e}");
}

#[tokio::test]
async fn fetches_unpacks_and_caches() {
    let root = tempfile::tempdir().unwrap();
    let rel = release("1.2.3");
    let mut config = config();
    config.functions = None;
    let (fetched, got) = fetch(root.path(), &config, &rel).await.unwrap();
    assert!(got.values().all(|g| *g == Got::Downloaded), "{got:?}");
    assert_eq!(got.len(), 3);
    assert_eq!(fetched.sources["pdp"], ".trestle/v1.2.3/dist/pdp");
    let dist = root.path().join(".trestle/v1.2.3/dist/api");
    assert!(dist.join("index.mjs").is_file());
    assert!(dist.join("lib/api.js").is_file());
    assert_eq!(
        std::fs::read_to_string(root.path().join(".trestle/.gitignore")).unwrap(),
        "*\n"
    );
    let ts = std::fs::read_to_string(root.path().join(RELEASE_TS)).unwrap();
    assert!(ts.contains("\".trestle/v1.2.3/dist/api\""), "{ts}");

    // The CLI tarball only when asked, then cached too.
    let cli = fetched.cli(&rel).await.unwrap();
    assert!(release::find_program(&cli, "migrate").unwrap().is_file());
    rel.gets();
    fetched.cli(&rel).await.unwrap();
    let (_, got) = fetch(root.path(), &config, &rel).await.unwrap();
    assert!(got.values().all(|g| *g == Got::Cached), "{got:?}");
    assert_eq!(rel.gets(), [SUMS_FILE, DISTRIBUTION_FILE]);
}

#[tokio::test]
async fn refuses_tampered_assets() {
    let root = tempfile::tempdir().unwrap();
    let mut rel = release("1.2.3");
    rel.tamper("api-1.2.3.zip");
    let e = fetch(root.path(), &config(), &rel).await.unwrap_err();
    assert!(e.to_string().contains("doesn't match SHA256SUMS"), "{e}");
    assert!(!root.path().join(".trestle/v1.2.3/dist/api").exists());

    let mut rel = release("1.2.3");
    rel.tamper(DISTRIBUTION_FILE);
    let e = fetch(root.path(), &config(), &rel).await.unwrap_err();
    assert!(e.to_string().contains("manifest.json"), "{e}");

    // A CLI tarball the sums vouch for, but not the manifest.
    let mut rel = release("1.2.3");
    let name = format!("example-1.2.3-{HOST_TARGET}.tar.gz");
    let other = cli_tarball("9.9.9");
    let sums = String::from_utf8(rel.assets[SUMS_FILE].clone())
        .unwrap()
        .lines()
        .map(|l| {
            if l.ends_with(&name) {
                format!("{}  {name}\n", sha256_hex(&other))
            } else {
                format!("{l}\n")
            }
        })
        .collect::<String>();
    rel.assets.insert(name.clone(), other);
    rel.assets.insert(SUMS_FILE.into(), sums.into_bytes());
    let (fetched, _) = fetch(root.path(), &config(), &rel).await.unwrap();
    let e = fetched.cli(&rel).await.unwrap_err();
    assert!(
        e.to_string().contains("manifest.json") || e.to_string().contains("bytes"),
        "{e}"
    );
}

#[tokio::test]
async fn refuses_another_version() {
    let root = tempfile::tempdir().unwrap();
    let rel = release("1.2.4");
    let e = fetch(root.path(), &config(), &rel).await.unwrap_err();
    assert!(e.to_string().contains("pins 1.2.3"), "{e}");
}

#[test]
fn unpack_zip_refuses_escapes_and_a_missing_entry() {
    let dir = tempfile::tempdir().unwrap();
    let mut buf = Cursor::new(Vec::new());
    {
        let mut w = zip::ZipWriter::new(&mut buf);
        w.start_file("../evil", zip::write::SimpleFileOptions::default())
            .unwrap();
        w.finish().unwrap();
    }
    let e = release::unpack_zip(buf.get_ref(), &dir.path().join("x")).unwrap_err();
    assert!(e.to_string().contains("leaves the directory"), "{e}");
    assert!(!dir.path().join("evil").exists());
    let mut buf = Cursor::new(Vec::new());
    {
        let mut w = zip::ZipWriter::new(&mut buf);
        w.start_file("other.js", zip::write::SimpleFileOptions::default())
            .unwrap();
        w.finish().unwrap();
    }
    let e = release::unpack_zip(buf.get_ref(), &dir.path().join("x")).unwrap_err();
    assert!(e.to_string().contains("index.mjs"), "{e}");
    assert!(!dir.path().join("x").exists());
}

/// A `.tar.gz` with one entry whose header is written by hand, so it can say what
/// `tar::Builder` refuses to.
fn raw_tar_gz(path: &str, kind: tar::EntryType, link: Option<&str>) -> Vec<u8> {
    let mut header = tar::Header::new_old();
    {
        let old = header.as_old_mut();
        old.name[..path.len()].copy_from_slice(path.as_bytes());
        if let Some(link) = link {
            old.linkname[..link.len()].copy_from_slice(link.as_bytes());
        }
    }
    header.set_entry_type(kind);
    header.set_size(0);
    header.set_mode(0o644);
    header.set_cksum();
    let mut data = header.as_bytes().to_vec();
    data.extend([0u8; 1024]);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&data).unwrap();
    gz.finish().unwrap()
}

#[test]
fn unpack_tar_refuses_escapes_and_outside_links() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("cli");
    for (tarball, what) in [
        (
            raw_tar_gz("../evil", tar::EntryType::Regular, None),
            "leaves",
        ),
        (
            raw_tar_gz("/etc/evil", tar::EntryType::Regular, None),
            "leaves",
        ),
        (
            raw_tar_gz("x/link", tar::EntryType::Symlink, Some("../../etc/passwd")),
            "points out",
        ),
        (
            raw_tar_gz("link", tar::EntryType::Symlink, Some("/etc/passwd")),
            "points out",
        ),
        (
            raw_tar_gz("link", tar::EntryType::Link, Some("../outside")),
            "points out",
        ),
    ] {
        let e = unpack_tar_gz(&tarball, &dest).unwrap_err();
        assert!(e.to_string().contains(what), "{what}: {e}");
        assert!(!dest.exists());
        assert!(!dir.path().join("evil").exists());
    }
    // A link that stays inside is fine.
    let inside = raw_tar_gz("bin/link", tar::EntryType::Symlink, Some("../migrate"));
    unpack_tar_gz(&inside, &dest).unwrap();
    assert!(dest.join("bin/link").symlink_metadata().is_ok());
}

#[test]
fn finds_a_program_at_the_root_in_bin_or_under_a_leading_dir() {
    let dir = tempfile::tempdir().unwrap();
    let cli = dir.path();
    std::fs::create_dir_all(cli.join("bin")).unwrap();
    std::fs::create_dir_all(cli.join("pkg-1.0/bin")).unwrap();
    std::fs::write(cli.join("top"), "").unwrap();
    std::fs::write(cli.join("bin/inbin"), "").unwrap();
    std::fs::write(cli.join("pkg-1.0/lead"), "").unwrap();
    std::fs::write(cli.join("pkg-1.0/bin/leadbin"), "").unwrap();
    for name in ["top", "inbin", "lead", "leadbin"] {
        assert!(release::find_program(cli, name).unwrap().ends_with(name));
    }
    let e = release::find_program(cli, "nope").unwrap_err();
    assert!(e.to_string().contains("no program 'nope'"), "{e}");
    assert!(release::find_program(cli, "../top").is_err());
}

#[test]
fn a_source_needs_a_repository_or_assets() {
    let mut config = config();
    assert!(
        release_source(&config, Some(Path::new("/assets")))
            .unwrap()
            .describe()
            .contains("/assets")
    );
    assert!(
        release_source(&config, None)
            .unwrap()
            .describe()
            .contains("example/release/releases/download/v1.2.3")
    );
    config.release.repository = None;
    let e = release_source(&config, None).err().unwrap();
    assert!(e.to_string().contains("release.repository"), "{e}");
}

// ---------------------------------------------------------------------------------------------
// render

fn manifest() -> DistributionManifest {
    serde_json::from_slice(&release("1.2.3").assets[DISTRIBUTION_FILE]).unwrap()
}

fn sources(slugs: &[&str]) -> BTreeMap<String, String> {
    slugs
        .iter()
        .map(|s| (s.to_string(), format!(".trestle/v1.2.3/dist/{s}")))
        .collect()
}

#[test]
fn renders_functions_triggers_buckets_and_the_branch_policy() {
    let mut manifest = manifest();
    manifest
        .buckets
        .insert("files".into(), serde_json::json!({}));
    manifest
        .functions
        .get_mut("jobs")
        .unwrap()
        .triggers
        .insert("nightly".into(), serde_json::json!({ "cron": "0 3 * * *" }));
    let mut config = config();
    config.function.insert(
        "jobs".into(),
        olai_stack_topology::deploy_config::FunctionSettings {
            env: BTreeMap::from([("EXTRA".into(), "from deploy.toml".into())]),
            ..Default::default()
        },
    );
    let out = render::release_ts(
        &manifest,
        &config,
        &sources(&["api", "jobs", "pdp"]),
        &BTreeMap::new(),
    )
    .unwrap()
    .ts;
    assert!(out.starts_with(
        "// Generated by `trestle deploy` from release v1.2.3 (commit 0123456789ab)."
    ));
    assert!(out.contains("\"pdp\": {"), "jobs requires pdp: {out}");
    assert!(out.contains("from deploy.toml"), "{out}");
    assert!(out.contains("\"nightly\""), "{out}");
    assert!(
        out.contains("export const buckets = {\n  \"files\": {}\n};"),
        "{out}"
    );
    assert!(out.contains(r#""pattern": "^preview\\/.*$""#), "{out}");
    assert!(out.contains("export default { functions, triggers, buckets, branch };"));
    assert!(
        !out.contains("${"),
        "unresolved references are left out: {out}"
    );
}

#[test]
fn resolves_references_from_the_branch() {
    let manifest = manifest();
    let srcs = sources(&["api", "jobs", "pdp"]);
    let first = render::release_ts(&manifest, &config(), &srcs, &BTreeMap::new()).unwrap();
    assert_eq!(first.pending, ["api.JOBS_URL"]);
    let urls = BTreeMap::from([(
        "jobs".to_owned(),
        "https://jobs.example.neon.tech/".to_owned(),
    )]);
    let second = render::release_ts(&manifest, &config(), &srcs, &urls).unwrap();
    assert!(second.pending.is_empty());
    assert!(
        second
            .ts
            .contains(r#""JOBS_URL": "https://jobs.example.neon.tech""#),
        "{}",
        second.ts
    );
}

#[test]
fn a_reference_needs_a_deployed_function_and_a_function_a_source() {
    let mut manifest = manifest();
    manifest.functions.get_mut("api").unwrap().requires.clear();
    let mut config = config();
    config.functions = Some(vec!["api".into()]);
    let e =
        render::release_ts(&manifest, &config, &sources(&["api"]), &BTreeMap::new()).unwrap_err();
    assert!(e.to_string().contains("doesn't ship"), "{e:#}");
    config.functions = Some(vec!["pdp".into()]);
    let e =
        render::release_ts(&manifest, &config, &sources(&["api"]), &BTreeMap::new()).unwrap_err();
    assert!(
        e.to_string().contains("no source for function 'pdp'"),
        "{e:#}"
    );
}

// ---------------------------------------------------------------------------------------------
// auth_setup

/// A project with a `dev` branch that has Neon Auth, trusting `localhost`.
async fn dev_with_auth() -> FakeNeon {
    let neon = FakeNeon::new("p");
    neon.create_branch(
        "p",
        &CreateBranch {
            name: "dev".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    neon.enable_neon_auth("p", "dev", "neondb").await.unwrap();
    neon.add_auth_domain("p", "dev", "http://localhost:4322")
        .await
        .unwrap();
    neon
}

fn quiet(_: &str) {}

#[test]
fn checks_the_auth_url() {
    auth_setup::check_auth_url("https://ep-x.neonauth.example.com/neondb/auth/").unwrap();
    for bad in [
        "http://ep-x.neon.tech/neondb/auth",
        "https://ep-x.neon.tech:8443/neondb/auth",
        "https://ep-x.neon.tech/neondb",
        "https://ep-x.neon.tech/a/b/auth",
        "nope",
    ] {
        assert!(auth_setup::check_auth_url(bad).is_err(), "{bad}");
    }
}

#[test]
fn resources_follow_the_deployment_and_take_overrides() {
    let manifest = manifest();
    let mut config = config();
    config.function.insert(
        "jobs".into(),
        olai_stack_topology::deploy_config::FunctionSettings {
            oauth_resource: Some("https://work.example.com".into()),
            ..Default::default()
        },
    );
    let want =
        auth_setup::desired(&config, &manifest, "https://ep-x.neon.tech/neondb/auth").unwrap();
    assert_eq!(
        want.resources,
        ["https://api.example.com", "https://work.example.com"]
    );
    assert_eq!(want.trusted_domains, ["https://pages.example.com"]);
    assert_eq!(
        want.pages,
        Some((
            "https://pages.example.com/a/ep-x.neon.tech/neondb/auth/sign-in".into(),
            "https://pages.example.com/a/ep-x.neon.tech/neondb/auth/consent".into(),
        ))
    );
    assert_eq!(want.cli_client.as_ref().unwrap().name, "example CLI");

    // deploy.toml's client wins over the release's.
    config.auth.cli_client = Some(olai_stack_topology::deploy_config::CliClient {
        name: "my CLI".into(),
        redirect_uris: vec!["http://127.0.0.1:9000/cb".into()],
    });
    let want =
        auth_setup::desired(&config, &manifest, "https://ep-x.neon.tech/neondb/auth").unwrap();
    assert_eq!(want.cli_client.unwrap().name, "my CLI");
}

#[tokio::test]
async fn a_second_auth_setup_changes_nothing() {
    let manifest = manifest();
    let neon = dev_with_auth().await;
    let setup = neon.calls().len();
    let first = auth_setup(&neon, "p", "dev", false, &config(), &manifest, &quiet)
        .await
        .unwrap();
    let calls = neon.calls()[setup..].to_vec();
    assert_eq!(first, 4, "{calls:?}");
    assert!(
        matches!(calls[0], NeonCall::UpdateOAuthServer(_)),
        "{calls:?}"
    );
    assert!(
        matches!(&calls[1], NeonCall::AddAuthDomain(_, d) if d == "https://pages.example.com"),
        "{calls:?}"
    );
    assert!(
        matches!(calls[2], NeonCall::UpdateOAuthServer(_)),
        "{calls:?}"
    );
    assert!(
        matches!(&calls[3], NeonCall::CreateOAuthClient(_, n) if n == "example CLI"),
        "{calls:?}"
    );

    let second = auth_setup(&neon, "p", "dev", false, &config(), &manifest, &quiet)
        .await
        .unwrap();
    assert_eq!(second, 0);
    assert_eq!(neon.calls().len(), setup + 4);

    // Another deployment: the resources and the client follow.
    let mut fewer = config();
    fewer.functions = Some(vec!["jobs".into(), "pdp".into()]);
    let third = auth_setup(&neon, "p", "dev", false, &fewer, &manifest, &quiet)
        .await
        .unwrap();
    assert_eq!(third, 2);
    let client = &neon.oauth_clients("p", "dev").await.unwrap()[0];
    assert_eq!(client.resources, ["https://jobs.example.com"]);
}

#[tokio::test]
async fn a_release_without_pages_leaves_the_server_off() {
    let mut manifest = manifest();
    manifest.auth = None;
    let neon = dev_with_auth().await;
    let lines = Mutex::new(Vec::new());
    let log = |l: &str| lines.lock().unwrap().push(l.to_owned());
    let changes = auth_setup(&neon, "p", "dev", false, &config(), &manifest, &log)
        .await
        .unwrap();
    // The resources and the domain only.
    assert_eq!(changes, 2);
    assert!(!neon.oauth_server("p", "dev").await.unwrap().enabled);
    assert!(neon.oauth_clients("p", "dev").await.unwrap().is_empty());

    // A client deploy.toml asks for waits on the server.
    let mut config = config();
    config.auth.cli_client = Some(olai_stack_topology::deploy_config::CliClient {
        name: "my CLI".into(),
        redirect_uris: vec!["http://127.0.0.1:9000/cb".into()],
    });
    let changes = auth_setup(&neon, "p", "dev", false, &config, &manifest, &log)
        .await
        .unwrap();
    assert_eq!(changes, 0);
    let lines = lines.lock().unwrap().join("\n");
    assert!(
        lines.contains("OAuth client 'my CLI' isn't set up"),
        "{lines}"
    );
}

#[tokio::test]
async fn refuses_ambiguous_clients() {
    let manifest = manifest();
    let neon = dev_with_auth().await;
    auth_setup(&neon, "p", "dev", false, &config(), &manifest, &quiet)
        .await
        .unwrap();
    neon.create_oauth_client(
        "p",
        "dev",
        &olai_stack_runtime::neon::NewOAuthClient {
            name: "example CLI".into(),
            redirect_uris: vec!["http://127.0.0.1/callback".into()],
            resources: vec!["https://x.example.com".into()],
        },
    )
    .await
    .unwrap();
    let e = auth_setup(&neon, "p", "dev", false, &config(), &manifest, &quiet)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("more than one"), "{e}");
}

#[test]
fn refuses_a_confidential_client_and_updates_a_stale_one() {
    use auth_setup::{ClientChange, client_change};
    let want = olai_stack_topology::deploy_config::CliClient {
        name: "example CLI".into(),
        redirect_uris: vec!["http://127.0.0.1:8765/callback".into()],
    };
    let resources = vec!["https://api.example.com".to_owned()];
    let client = |kind: &str, resources: &[String]| olai_stack_runtime::neon::OAuthClient {
        client_id: "a".into(),
        name: want.name.clone(),
        kind: kind.into(),
        redirect_uris: want.redirect_uris.clone(),
        resources: resources.to_vec(),
    };
    let e = client_change(&[client("confidential", &resources)], &want, &resources).unwrap_err();
    assert!(e.to_string().contains("not public"), "{e}");
    assert_eq!(
        client_change(&[client("public", &resources)], &want, &resources).unwrap(),
        ClientChange::None
    );
    assert_eq!(
        client_change(&[client("public", &[])], &want, &resources).unwrap(),
        ClientChange::Update("a".into())
    );
    assert_eq!(
        client_change(&[], &want, &resources).unwrap(),
        ClientChange::Create
    );
}

#[tokio::test]
async fn warns_about_the_default_branch_s_sign_in_providers() {
    let manifest = manifest();
    let neon = FakeNeon::new("p");
    neon.enable_neon_auth("p", "main", "neondb").await.unwrap();
    let lines = Mutex::new(Vec::new());
    let log = |l: &str| lines.lock().unwrap().push(l.to_owned());
    auth_setup(&neon, "p", "main", true, &config(), &manifest, &log)
        .await
        .unwrap();
    let lines = lines.lock().unwrap().join("\n");
    assert!(
        lines.contains("no sign-in provider with your own OAuth app"),
        "{lines}"
    );
    assert!(!lines.contains("github"), "{lines}");
}

// ---------------------------------------------------------------------------------------------
// secrets

#[tokio::test]
async fn catches_a_missing_secret() {
    let manifest = manifest();
    let mut config = config();
    config.functions = Some(vec!["jobs".into(), "pdp".into()]);
    let mut pdp = manifest.clone();
    pdp.functions.get_mut("pdp").unwrap().secrets = vec!["PDP_TOKEN".into()];
    config.function.insert(
        "pdp".into(),
        olai_stack_topology::deploy_config::FunctionSettings {
            optional_secrets: vec!["PDP_TOKEN".into()],
            ..Default::default()
        },
    );
    let neon = FakeNeon::new("p");

    // Not deployed: everything they need is missing.
    let missing = secrets::check(&neon, "p", "main", &config, &pdp)
        .await
        .unwrap();
    assert_eq!(missing.len(), 2);
    assert!(missing.iter().all(|m| m.undeployed));

    neon.on_deploy(&[("jobs", &["OTHER"]), ("pdp", &[])]);
    neon.deploy(
        "p",
        "main",
        &olai_stack_runtime::neon::DeployOptions::default(),
    )
    .await
    .unwrap();
    let missing = secrets::check(&neon, "p", "main", &config, &pdp)
        .await
        .unwrap();
    assert_eq!(
        missing,
        [
            secrets::Missing {
                function: "jobs".into(),
                secret: "JOBS_KEY".into(),
                optional: false,
                why: None,
                undeployed: false,
            },
            secrets::Missing {
                function: "pdp".into(),
                secret: "PDP_TOKEN".into(),
                optional: true,
                why: None,
                undeployed: false,
            },
        ]
    );
    assert_eq!(
        secrets::set_command(
            &missing[0],
            "p",
            "preview/pr 1",
            Path::new(".trestle/v1.2.3/dist/jobs")
        ),
        "neon functions deploy jobs --project-id p --branch 'preview/pr 1' --src \
         .trestle/v1.2.3/dist/jobs --no-bundle --env JOBS_KEY=<value>"
    );
    assert!(secrets::report(&missing, "p", "dev", |s| s.into(), &quiet));
    assert!(!secrets::report(
        &missing[1..],
        "p",
        "dev",
        |s| s.into(),
        &quiet
    ));
}

#[tokio::test]
async fn a_secret_the_release_marks_optional_is_noted_with_what_needs_it() {
    let mut manifest = manifest();
    let api = manifest.functions.get_mut("api").unwrap();
    api.secrets = vec!["API_KEK".into(), "VENDING_KEY".into()];
    api.optional_secrets = BTreeMap::from([("VENDING_KEY".into(), "credential vending".into())]);
    let config = config();
    let neon = FakeNeon::new("p");
    neon.on_deploy(&[
        ("api", &[]),
        ("jobs", &["JOBS_KEY"]),
        ("pdp", &["PDP_TOKEN_API"]),
    ]);
    neon.deploy(
        "p",
        "main",
        &olai_stack_runtime::neon::DeployOptions::default(),
    )
    .await
    .unwrap();
    let missing = secrets::check(&neon, "p", "main", &config, &manifest)
        .await
        .unwrap();
    let vending = secrets::Missing {
        function: "api".into(),
        secret: "VENDING_KEY".into(),
        optional: true,
        why: Some("credential vending".into()),
        undeployed: false,
    };
    assert_eq!(
        missing,
        [
            secrets::Missing {
                function: "api".into(),
                secret: "API_KEK".into(),
                optional: false,
                why: None,
                undeployed: false,
            },
            vending.clone(),
        ]
    );

    let lines = Mutex::new(Vec::new());
    let log = |l: &str| lines.lock().unwrap().push(l.to_owned());
    // Only the optional one left: nothing required is missing.
    assert!(!secrets::report(
        &[vending],
        "p",
        "main",
        |s| s.into(),
        &log
    ));
    let lines = lines.into_inner().unwrap();
    assert_eq!(
        lines[0],
        "  optional: api can use VENDING_KEY (only credential vending needs it)"
    );
    assert!(
        lines[1].contains("--env VENDING_KEY=<value>"),
        "the command that turns it on: {lines:?}"
    );
    assert_eq!(lines[2], "→ secrets on main: none missing");
}

// ---------------------------------------------------------------------------------------------
// steps

#[cfg(unix)]
#[tokio::test]
async fn exec_runs_the_program_with_its_args_and_env() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    let program = dir.path().join("migrate");
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\necho \"$* $DATABASE_URL\" > '{}'\n[ \"$1\" != fail ]\n",
            out.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut s = step(StepPhase::Migrate, "pdp", &["migrate", "pdp", "--yes"]);
    let env = [(
        "DATABASE_URL".to_owned(),
        SecretValue::new("postgresql://x/neondb"),
    )];
    ExecRunner.run(&program, &s, &env).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "pdp --yes postgresql://x/neondb\n"
    );
    s.argv = vec!["migrate".into(), "fail".into()];
    let e = ExecRunner.run(&program, &s, &env).await.unwrap_err();
    assert!(
        e.to_string().contains("`migrate fail` of pdp failed"),
        "{e}"
    );
}
