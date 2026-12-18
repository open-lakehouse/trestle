//! Shared helpers for the planner's integration tests.

// Each test binary uses its own subset of these.
#![allow(dead_code)]

use std::collections::BTreeMap;

use olai_stack_topology::distribution::{
    Asset, Callers, DistributionFunction, DistributionManifest,
};
use olai_stack_topology::{Catalog, HostedConnection, NeonRelease, PlanCtx, Role, Selection};

/// The release the tests pin.
pub const RELEASE: &str = "0.0.8";

/// `ctx` pinned to [`RELEASE`], with a release manifest that ships a function for every
/// function `selection` hosts (a hosted entry that connects as a function, of a module that
/// runs as one). Each function authenticates its callers with Neon Auth, and its env and
/// secrets are the module's own (`function_env`, `function_secrets`), so the plan's functions
/// look as they do without a release. Modules that can't run as functions are left to the
/// planner to refuse.
pub fn on_release(mut ctx: PlanCtx, selection: &Selection, catalog: &Catalog) -> PlanCtx {
    let mut functions = BTreeMap::new();
    for (id, resource) in &selection.hosted {
        if !matches!(resource.connection, HostedConnection::Function { .. }) {
            continue;
        }
        let Some(module) = catalog.get(id) else {
            continue;
        };
        let provides = module.provides();
        let Some(slug) = provides.function.clone() else {
            continue;
        };
        let database = module
            .needs()
            .iter()
            .find(|d| d.resource == Role::RELATIONAL_DB)
            .map_or_else(|| "neondb".to_owned(), |d| d.name.clone());
        functions.insert(
            slug.clone(),
            DistributionFunction {
                name: None,
                asset: Asset {
                    name: format!("{slug}-{RELEASE}-linux-arm64.zip"),
                    sha256: "ab".repeat(32),
                    size: 1,
                },
                env: provides.function_env.clone(),
                secrets: provides.function_secrets.clone(),
                optional_secrets: BTreeMap::new(),
                database,
                migrate: false,
                oauth_resource: Some(format!("https://{slug}.example.com")),
                triggers: BTreeMap::new(),
                requires: Vec::new(),
                schemas: Vec::new(),
                callers: Some(Callers::NeonAuth),
            },
        );
    }
    ctx.neon_release = Some(NeonRelease {
        version: RELEASE.into(),
        repository: None,
        web_origin: Some("https://auth.example.com".into()),
    });
    ctx.release_manifest = Some(DistributionManifest {
        schema: 1,
        version: RELEASE.into(),
        commit: None,
        upstreams: BTreeMap::new(),
        functions,
        buckets: BTreeMap::new(),
        cli: BTreeMap::new(),
        web: None,
        steps: Vec::new(),
        auth: None,
    });
    ctx
}

/// The baseline catalog with a forward-auth identity provider in `authelia`'s place: the same
/// id, service and port, and `ext_authz` path, but no OpenID Connect, so the gateway signs in
/// with forward-auth (`ext_authz`, the `Remote-*` headers). Its fragment renders nothing.
pub fn forward_auth_catalog() -> Catalog {
    use olai_stack_topology::{
        DataModule, EXT_AUTHZ_PATH_EXTRA, Endpoint, ModuleId, Placement, ProtocolOffer, Provides,
        Readiness, ReadyGate, RenderSpec, Rewrite, RouteIntent, RouteOptions, Scheme, ServiceSpec,
        protocol,
    };
    let mut provides = Provides::default();
    provides.extras.insert(
        EXT_AUTHZ_PATH_EXTRA.into(),
        "/authelia/api/authz/ext-authz/".into(),
    );
    provides.protocols = vec![ProtocolOffer::new(protocol::FORWARD_AUTH, "http")];
    provides.ready_gate = Some(ReadyGate {
        service: "authelia".into(),
        readiness: Readiness::Healthy,
    });
    let mut catalog = olai_stack_topology::baseline_catalog();
    catalog.insert(std::sync::Arc::new(DataModule {
        id: ModuleId::from("authelia"),
        model: Some("authelia".into()),
        display_name: Some("Forward-auth".into()),
        summary: None,
        category: Some("gateway".into()),
        provider_of: Some(Role::AUTH.into()),
        requires: vec![],
        conflicts_with: vec![],
        needs: vec![],
        service_specs: vec![ServiceSpec {
            name: "authelia".into(),
            role: Role::auth(),
            placement: Placement::Container {
                service: "authelia".into(),
            },
            endpoints: vec![Endpoint {
                id: "http".into(),
                scheme: Scheme::Http,
                internal_port: 9091,
                host_port: None,
                intent: RouteIntent::Internal,
                path: String::new(),
                mount_prefix: None,
                rewrite: Rewrite::Inherit,
                route: RouteOptions::default(),
                shared_host: None,
            }],
            depends_on: vec![],
            base_path: String::new(),
        }],
        provides,
        knobs: vec![],
        renders: RenderSpec {
            fragment: String::new(),
            files: vec![],
        }
        .for_compose(),
    }));
    catalog
}
