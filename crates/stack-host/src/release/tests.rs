use olai_stack_topology::manifest::EnvManifest;
use olai_stack_topology::{PlanCtx, baseline_catalog};

use super::*;
use crate::testing::{
    FIXTURE_RELEASE, FIXTURE_REPOSITORY, FIXTURE_WEB_ORIGIN, offline_releases, release_fixture,
};

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/release-v0.0.8")
}

fn default_pin() -> NeonRelease {
    release_fixture().defaults().pin().unwrap()
}

fn draft(selection: serde_json::Value) -> Draft {
    Draft::new(EnvManifest::new(
        serde_json::from_value(selection).unwrap(),
        PlanCtx::default(),
    ))
}

fn uc_on_neon() -> Draft {
    draft(serde_json::json!({
        "modules": ["unity-catalog-rs"],
        "hosted": { "unity-catalog-rs": { "vendor": "neon-function", "connection": { "kind": "function" } } }
    }))
}

#[test]
fn a_release_s_manifest_is_fetched_checked_and_kept() {
    let releases = release_fixture();
    let text = releases.manifest(&default_pin()).unwrap();
    assert_eq!(
        DistributionManifest::from_json(&text).unwrap().version(),
        FIXTURE_RELEASE
    );
    // `v0.0.8` names the same release.
    let v = NeonRelease {
        version: format!("v{FIXTURE_RELEASE}"),
        ..default_pin()
    };
    assert_eq!(releases.manifest(&v).unwrap(), text);
}

#[test]
fn a_directory_of_assets_is_a_release() {
    let releases = Releases::from_dir(
        ReleaseDefaults {
            repository: Some("o/n".into()),
            ..Default::default()
        },
        fixture_dir(),
    );
    let pin = NeonRelease {
        version: FIXTURE_RELEASE.into(),
        repository: None,
        web_origin: None,
    };
    assert!(releases.manifest(&pin).is_ok());
}

#[test]
fn a_manifest_that_doesn_t_match_its_sums_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let text = std::fs::read_to_string(fixture_dir().join("manifest.json")).unwrap();
    std::fs::write(
        dir.path().join("manifest.json"),
        text.replace("0.0.8", "0.0.9"),
    )
    .unwrap();
    std::fs::copy(
        fixture_dir().join("SHA256SUMS"),
        dir.path().join("SHA256SUMS"),
    )
    .unwrap();
    let err = Releases::from_dir(release_fixture().defaults().clone(), dir.path())
        .manifest(&default_pin())
        .unwrap_err();
    assert!(
        err.to_string().contains("doesn't match SHA256SUMS"),
        "{err}"
    );
}

#[test]
fn another_release_s_manifest_is_refused() {
    let pin = NeonRelease {
        version: "0.0.7".into(),
        ..default_pin()
    };
    let err = release_fixture().manifest(&pin).unwrap_err();
    assert_eq!(
        err,
        ReleaseError::WrongVersion {
            version: "0.0.7".into(),
            found: FIXTURE_RELEASE.into()
        }
    );
}

#[test]
fn a_release_that_can_t_be_fetched_says_which_from_where_and_what_to_do() {
    let err = offline_releases().manifest(&default_pin()).unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "couldn't fetch release v{FIXTURE_RELEASE}'s manifest from \
             github.com/{FIXTURE_REPOSITORY} (offline). An environment on Neon plans from its \
             release: check your connection, or choose another release"
        )
    );
}

#[test]
fn a_failed_fetch_is_remembered() {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = std::sync::Arc::clone(&calls);
    let releases = Releases::new(release_fixture().defaults().clone(), move |_, _| {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        anyhow::bail!("offline")
    });
    assert!(releases.manifest(&default_pin()).is_err());
    assert!(releases.manifest(&default_pin()).is_err());
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn a_pin_without_a_repository_needs_the_front_end_s() {
    let releases = Releases::new(ReleaseDefaults::default(), |_, _| unreachable!());
    let pin = NeonRelease {
        version: "1.2.3".into(),
        repository: None,
        web_origin: None,
    };
    let err = releases.manifest(&pin).unwrap_err();
    assert!(matches!(err, ReleaseError::NoRepository { .. }), "{err:?}");
    assert!(err.to_string().contains(RELEASE_REPOSITORY_VAR), "{err}");
}

#[test]
fn a_draft_on_neon_is_pinned_with_its_repository_and_holds_its_release() {
    let catalog = baseline_catalog();
    let mut d = uc_on_neon();
    let done = release_fixture().attach(&mut d, &catalog);
    assert!(done.changed && done.error.is_none(), "{done:?}");
    let pin = d.manifest.context.neon_release.clone().unwrap();
    assert_eq!(pin, default_pin());
    assert_eq!(pin.repository.as_deref(), Some(FIXTURE_REPOSITORY));
    assert!(d.parsed_release_manifest().unwrap().is_some());
    // Attaching again changes nothing.
    assert!(!release_fixture().attach(&mut d, &catalog).changed);
}

#[test]
fn without_a_default_version_nothing_is_pinned() {
    let mut d = uc_on_neon();
    let releases = Releases::new(ReleaseDefaults::from_env(), |_, _| unreachable!());
    let done = releases.attach(&mut d, &baseline_catalog());
    assert!(!done.changed && done.error.is_none());
    assert_eq!(d.manifest.context.neon_release, None);
}

#[test]
fn a_local_draft_gets_no_release() {
    let mut d = draft(serde_json::json!({ "modules": ["unity-catalog-rs"] }));
    let done = release_fixture().attach(&mut d, &baseline_catalog());
    assert!(!done.changed);
    assert_eq!(d.manifest.context.neon_release, None);
    assert_eq!(d.release_manifest, None);
}

#[test]
fn offline_a_draft_is_still_pinned_and_says_why_it_has_no_manifest() {
    let mut d = uc_on_neon();
    let done = offline_releases().attach(&mut d, &baseline_catalog());
    assert!(done.changed);
    assert!(done.error.is_some());
    assert_eq!(d.manifest.context.neon_release, Some(default_pin()));
    assert_eq!(d.release_manifest, None);
}

#[test]
fn another_release_s_manifest_a_draft_holds_is_left_for_the_plan_to_refuse() {
    let mut d = uc_on_neon();
    let text = std::fs::read_to_string(fixture_dir().join("manifest.json")).unwrap();
    d.release_manifest = Some(text.replace("\"0.0.8\"", "\"0.0.9\""));
    let held = d.release_manifest.clone();
    let done = release_fixture().attach(&mut d, &baseline_catalog());
    assert!(done.error.is_none());
    assert_eq!(d.release_manifest, held);
    // `set` replaces it.
    release_fixture().set(&mut d, default_pin()).unwrap();
    assert_eq!(
        d.parsed_release_manifest().unwrap().unwrap().version(),
        FIXTURE_RELEASE
    );
}

#[test]
fn setting_a_release_that_can_t_be_fetched_changes_nothing() {
    let mut d = uc_on_neon();
    let before = d.clone();
    let other = NeonRelease {
        version: "0.0.1".into(),
        ..default_pin()
    };
    assert!(offline_releases().set(&mut d, other).is_err());
    assert_eq!(d, before);
}

#[test]
fn the_cli_s_defaults_pin_nothing_and_resolve_the_repository() {
    let defaults = ReleaseDefaults {
        repository: Some("o/n".into()),
        ..Default::default()
    };
    assert_eq!(defaults.pin(), None);
    let pin = NeonRelease {
        version: "1".into(),
        repository: None,
        web_origin: None,
    };
    assert_eq!(defaults.resolve(&pin).repository.as_deref(), Some("o/n"));
    let own = NeonRelease {
        repository: Some("a/b".into()),
        ..pin
    };
    assert_eq!(defaults.repository_of(&own), Some("a/b"));
}

/// Unity Catalog and the policy decision point it needs in the fixture release, both on Neon.
fn uc_and_pdp_on_neon() -> Draft {
    draft(serde_json::json!({
        "modules": ["unity-catalog-rs", "olai-pdp"],
        "hosted": {
            "unity-catalog-rs": { "vendor": "neon-function", "connection": { "kind": "function" } },
            "olai-pdp": { "vendor": "neon-function", "connection": { "kind": "function" } }
        }
    }))
}

#[test]
fn the_defaults_name_the_web_origin_a_pin_without_one_takes() {
    let defaults = ReleaseDefaults {
        version: Some("1".into()),
        web_origin: Some("https://pages.example.com".into()),
        ..Default::default()
    };
    let pin = defaults.pin().unwrap();
    assert_eq!(pin.web_origin.as_deref(), Some("https://pages.example.com"));
    let bare = NeonRelease {
        web_origin: None,
        ..pin.clone()
    };
    assert_eq!(defaults.resolve(&bare), pin);
    // A pin's own wins.
    let own = NeonRelease {
        web_origin: Some("https://own.example.com".into()),
        ..pin
    };
    assert_eq!(defaults.resolve(&own), own);
    // Without one, there is none to resolve.
    assert_eq!(ReleaseDefaults::default().resolve(&bare).web_origin, None);
}

#[test]
fn an_auto_pinned_draft_plans_its_deploy_repository_with_the_default_web_origin() {
    let catalog = baseline_catalog();
    let mut d = uc_and_pdp_on_neon();
    let done = release_fixture().attach(&mut d, &catalog);
    assert!(done.changed && done.error.is_none(), "{done:?}");
    let plan = catalog
        .plan(&d.manifest.selection, &d.plan_ctx().unwrap())
        .unwrap();
    let deploy = plan.stack_facts.neon_deploy.expect("a deploy repository");
    assert_eq!(deploy.web_origin, FIXTURE_WEB_ORIGIN);
}

#[test]
fn a_pin_without_a_web_origin_takes_the_default_when_attached() {
    let catalog = baseline_catalog();
    let mut d = uc_and_pdp_on_neon();
    let done = release_fixture().attach(&mut d, &catalog);
    assert!(done.changed && done.error.is_none(), "{done:?}");
    d.manifest.context.neon_release.as_mut().unwrap().web_origin = None;
    let done = release_fixture().attach(&mut d, &catalog);
    assert!(done.changed && done.error.is_none(), "{done:?}");
    assert_eq!(
        d.manifest
            .context
            .neon_release
            .as_ref()
            .unwrap()
            .web_origin
            .as_deref(),
        Some(FIXTURE_WEB_ORIGIN)
    );
    // An own origin is kept.
    d.manifest.context.neon_release.as_mut().unwrap().web_origin =
        Some("https://own.example.com".into());
    assert!(!release_fixture().attach(&mut d, &catalog).changed);
    // Front ends without one leave the pin without one, and the plan says what's missing.
    d.manifest.context.neon_release.as_mut().unwrap().web_origin = None;
    let defaults = ReleaseDefaults {
        web_origin: None,
        ..release_fixture().defaults().clone()
    };
    let releases = Releases::new(defaults, |_, _| {
        Ok(Box::new(crate::testing::FixtureRelease))
    });
    assert!(!releases.attach(&mut d, &catalog).changed);
    let err = catalog
        .plan(&d.manifest.selection, &d.plan_ctx().unwrap())
        .unwrap_err();
    assert!(err.to_string().contains("no `web_origin`"), "{err}");
}
