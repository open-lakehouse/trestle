//! The environment editor's `Planner`, native: olai-stack-topology's
//! [`projection::editor`], the same planner the browser's wasm planner wraps
//! (`stack-topology-wasm`), so the editor previews exactly what the runtime will run, planned
//! by the same version. A parity test there holds the two to the same output.
//!
//! What the host adds is the release: an environment on Neon plans from its release's
//! manifest, which the editor's context doesn't carry (trestle never serializes one). The
//! host finds the release the environment's draft pins, and the manifest it holds, else
//! fetches it ([`Host::with_releases`]).
//!
//! Inputs and outputs are the editor's JSON (`Selection`, `PlanContext`, `CatalogDto`,
//! `PlanResult`, `Bundle` in `@open-lakehouse/stack-wasm`'s types).
//!
//! [`projection::editor`]: olai_stack_topology::projection::editor

use std::collections::BTreeMap;

use olai_stack_topology::projection::editor::{self, EditorError};
use olai_stack_topology::{DistributionManifest, PlanCtx, Selection, baseline_catalog, on_neon};
use serde::Serialize;

use crate::release::ReleaseError;
use crate::{Host, Json};

/// Why planning failed: bad input, or the planner's own error (unknown, conflicting or cyclic
/// modules, …), whose message the editor shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, thiserror::Error)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PlanError {
    #[error("{message}")]
    Input { message: String },
    #[error("{message}")]
    Plan { message: String },
    /// The release an environment on Neon plans from couldn't be fetched.
    #[error("{message}")]
    Release { message: String },
}

impl From<EditorError> for PlanError {
    fn from(e: EditorError) -> Self {
        match e {
            EditorError::Input { message } => PlanError::Input { message },
            EditorError::Plan { message } => PlanError::Plan { message },
        }
    }
}

impl From<ReleaseError> for PlanError {
    fn from(e: ReleaseError) -> Self {
        PlanError::Release {
            message: e.to_string(),
        }
    }
}

type Result<T> = std::result::Result<T, PlanError>;

fn output(dto: &impl Serialize) -> Json {
    Json(serde_json::to_value(dto).expect("the planner's DTOs serialize"))
}

/// Give `ctx` the release `selection` plans from when it runs on Neon, as the store's plans
/// do: the release the environment's draft pins (found by the context's project and env
/// name, as the editor plans a workspace's member) and the manifest it holds, else the
/// context's own pin or the front end's default, fetched. The pin names its repository.
fn with_release(host: Option<&Host>, selection: &Selection, ctx: &mut PlanCtx) -> Result<()> {
    let Some(host) = host else { return Ok(()) };
    if ctx.release_manifest.is_some() || !on_neon(selection, &baseline_catalog()) {
        return Ok(());
    }
    let releases = host.releases();
    let defaults = releases.defaults();
    let (pin, held) = match host.draft_release(ctx.project_name.as_deref(), &ctx.env_name) {
        Some(found) => found,
        None => match ctx.neon_release.clone().or_else(|| defaults.pin()) {
            Some(pin) => (pin, None),
            // Nothing to plan from: the planner says what the environment needs.
            None => return Ok(()),
        },
    };
    let pin = defaults.resolve(&pin);
    let parsed = held
        .as_deref()
        .and_then(|t| DistributionManifest::from_json(t).ok())
        .filter(|m| m.version() == pin.version());
    let manifest = match parsed {
        Some(m) => m,
        None => {
            let text = releases.manifest(&pin)?;
            DistributionManifest::from_json(&text).map_err(|e| PlanError::Plan {
                message: e.to_string(),
            })?
        }
    };
    ctx.neon_release = Some(pin);
    ctx.release_manifest = Some(manifest);
    Ok(())
}

/// The selectable catalog (`CatalogDto`).
pub fn catalog() -> Json {
    output(&editor::catalog())
}

/// Plan `selection` (`PlanResult`) for deploy target `target` (Docker Compose when `None`) in
/// `context`, from its release when it runs on Neon (none without a host). Blocking when it
/// fetches the release.
pub fn plan(
    selection: Json,
    target: Option<&str>,
    context: Option<Json>,
    host: Option<&Host>,
) -> Result<Json> {
    let selection = editor::selection(selection.0)?;
    let mut ctx = editor::context(context.map(|c| c.0), target)?;
    with_release(host, &selection, &mut ctx)?;
    Ok(output(&editor::plan(&selection, &ctx)?))
}

/// The deployable bundle for `selection`, with `credentials` for its local services
/// (`Bundle`), from its release as [`plan`] plans.
pub fn bundle(
    selection: Json,
    target: Option<&str>,
    credentials: BTreeMap<String, String>,
    context: Option<Json>,
    host: Option<&Host>,
) -> Result<Json> {
    let selection = editor::selection(selection.0)?;
    let credentials = editor::credentials(credentials)?;
    let mut ctx = editor::context(context.map(|c| c.0), target)?;
    with_release(host, &selection, &mut ctx)?;
    Ok(output(&editor::bundle(&selection, ctx, &credentials)?))
}

/// The editor's planner, with this host's releases (see the [module docs](self)).
impl Host {
    /// [`plan`], from the release of an environment on Neon.
    pub fn plan(
        &self,
        selection: Json,
        target: Option<&str>,
        context: Option<Json>,
    ) -> Result<Json> {
        plan(selection, target, context, Some(self))
    }

    /// [`bundle`], from the release of an environment on Neon.
    pub fn bundle(
        &self,
        selection: Json,
        target: Option<&str>,
        credentials: BTreeMap<String, String>,
        context: Option<Json>,
    ) -> Result<Json> {
        bundle(selection, target, credentials, context, Some(self))
    }
}

#[cfg(test)]
mod tests;
