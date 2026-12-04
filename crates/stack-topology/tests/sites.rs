//! Sites: hosted modules and resources carry the site they're on (a Neon branch, a cloud
//! account), the graph groups them per site, and each site lists what it must supply.

mod support;

use olai_stack_topology::projection::graph_dto;
use olai_stack_topology::{
    EnvManifest, HostedConnection, HostedResource, HostedVendor, ModuleId, Placement, Plan,
    PlanCtx, Selection, SiteId, SiteRequirements, baseline_catalog, graph_mermaid,
};

fn function(site: Option<&str>) -> HostedResource {
    HostedResource {
        cloud: None,
        site: site.map(Into::into),
        vendor: Some(HostedVendor::NeonFunction),
        connection: HostedConnection::Function { url: None },
    }
}

fn neon_postgres(site: Option<&str>) -> HostedResource {
    HostedResource {
        cloud: None,
        site: site.map(Into::into),
        vendor: Some(HostedVendor::Neon),
        connection: HostedConnection::Postgres {
            host: "${PGHOST}".into(),
            port: 5432,
            database: "{name}".into(),
            username: "${PGUSER}".into(),
            password: "${PGPASSWORD}".into(),
            ssl_mode: None,
        },
    }
}

/// MLflow locally on a Neon branch's Postgres, with Headwaters as a function: on one branch
/// when `functions_on` is `None`, on the branch it names otherwise.
fn selection(functions_on: Option<&str>) -> Selection {
    let mut selection = Selection::modules(["mlflow", "headwaters", "hosted-postgres"]);
    selection
        .hosted
        .insert(ModuleId::from("headwaters"), function(functions_on));
    selection
        .hosted
        .insert(ModuleId::from("hosted-postgres"), neon_postgres(None));
    selection
}

/// Plans `selection` on the release the tests pin: the functions deploy from it.
fn plan(selection: &Selection) -> Plan {
    let catalog = baseline_catalog();
    let ctx = support::on_release(PlanCtx::default(), selection, &catalog);
    catalog.plan(selection, &ctx).unwrap()
}

#[test]
fn hosted_resources_are_on_their_clouds_unnamed_site() {
    let plan = plan(&selection(None));
    assert_eq!(plan.sites(), [SiteId::of("neon")]);
    assert_eq!(
        plan.hosted[&ModuleId::from("headwaters")].site_id(),
        SiteId::of("neon")
    );
    // A hosted service's placement names its site.
    let svc = plan.service(&ModuleId::from("hosted-postgres")).unwrap();
    assert!(matches!(
        &svc.spec().placement,
        Placement::External { site: Some(site), .. } if *site == SiteId::of("neon")
    ));
}

#[test]
fn the_neon_case_of_site_requirements_is_neon_requirements() {
    let plan = plan(&selection(None));
    let Some(SiteRequirements::Neon(req)) = plan.site_requirements(&SiteId::of("neon")) else {
        panic!("the branch has requirements");
    };
    assert_eq!(req, plan.neon_requirements());
    assert_eq!(req.functions.len(), 1);
    assert!(!req.databases.is_empty());
    // A site the plan has nothing on supplies nothing.
    assert_eq!(plan.site_requirements(&SiteId::of("aws")), None);
}

#[test]
fn two_sites_of_one_cloud_split_their_requirements_and_their_groups() {
    let plan = plan(&selection(Some("staging")));
    let staging = SiteId::named("neon", "staging");
    assert_eq!(plan.sites(), [SiteId::of("neon"), staging.clone()]);

    let Some(SiteRequirements::Neon(main)) = plan.site_requirements(&SiteId::of("neon")) else {
        panic!("the main branch has requirements");
    };
    let Some(SiteRequirements::Neon(other)) = plan.site_requirements(&staging) else {
        panic!("the staging branch has requirements");
    };
    assert!(main.functions.is_empty() && !main.databases.is_empty());
    assert_eq!(other.functions.len(), 1);
    assert!(other.databases.is_empty());
    // Across every Neon site, as before.
    let all = plan.neon_requirements();
    assert_eq!(all.functions, other.functions);
    assert_eq!(all.databases, main.databases);

    // One group per site, the named one titled with its name.
    let graph = graph_dto(&plan);
    let node = |id: &str| graph.nodes.iter().find(|n| n.id == id).unwrap();
    assert_eq!(
        node("headwaters").group_key().as_deref(),
        Some("neon:staging")
    );
    assert_eq!(
        node("headwaters").cloud_name.as_deref(),
        Some("Neon (staging)")
    );
    assert_eq!(node("hosted-postgres").group_key().as_deref(), Some("neon"));
    let mermaid = graph_mermaid(&graph);
    // Sites in order of their first node: Headwaters comes before the database.
    assert!(
        mermaid.contains("subgraph cloud0[\"Neon (staging)\"]"),
        "{mermaid}"
    );
    assert!(mermaid.contains("subgraph cloud1[\"Neon\"]"), "{mermaid}");
}

#[test]
fn a_function_uses_its_own_sites_database() {
    use olai_stack_topology::projection::TopologyEdgeDto;
    let uses = |plan: &Plan| {
        graph_dto(plan).edges.iter().any(|e| {
            matches!(e, TopologyEdgeDto::Uses { from, to, .. }
                if from == "headwaters" && to == "hosted-postgres")
        })
    };
    assert!(uses(&plan(&selection(None))));
    // On another branch, the stack's Postgres isn't the one it is deployed with.
    assert!(!uses(&plan(&selection(Some("staging")))));
}

#[test]
fn a_site_round_trips_through_env_toml() {
    let text = r#"
version = 7

[selection]
modules = ["headwaters"]

[selection.hosted.headwaters]
vendor = "neon-function"
site = "staging"
connection = { kind = "function" }
"#;
    let manifest = EnvManifest::from_toml(text).unwrap();
    let resource = &manifest.selection.hosted[&ModuleId::from("headwaters")];
    assert_eq!(resource.site.as_deref(), Some("staging"));
    let again = EnvManifest::from_toml(&manifest.to_toml().unwrap()).unwrap();
    assert_eq!(again.selection.hosted, manifest.selection.hosted);
}
