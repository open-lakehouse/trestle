//! `.trestle/release.ts`: the release's functions, triggers and buckets, and the
//! `[[branches]]` policy, as `@neon/config` takes them. The deploy repository's neon.ts
//! spreads it (`defineConfig({ auth: true, ...release })`) and keeps anything of its own;
//! upgrading is a pin bump.
//!
//! `@neon/config` loads neon.ts with jiti, which resolves this gitignored local import like any
//! other. The file is erasable TypeScript with no imports, and its values are JSON literals in
//! a fixed order (functions in deploy order, env sorted), so the same inputs render the same
//! file.
//!
//! An env value may refer to another function's URL as `${<SLUG>_FUNCTION_URL}` (the slug in
//! capitals). Neon gives a function its URL when it is first deployed on a branch, so the URLs
//! come from the branch, and a variable whose function isn't there yet is left out and
//! reported as pending until a second `neon deploy`.

use std::collections::BTreeMap;

use anyhow::{Context, bail, ensure};
use olai_stack_topology::deploy_check::function_refs;
use olai_stack_topology::{DeployConfig, DistributionManifest};
use serde_json::{Map, Value, json};

use super::branch;

/// Where it is written, under the deploy repository.
pub const RELEASE_TS: &str = ".trestle/release.ts";

/// The variable that refers to the function `slug`'s URL in env values: `pdp` →
/// `PDP_FUNCTION_URL`.
pub fn function_url_var(slug: &str) -> String {
    format!("{}_FUNCTION_URL", slug.to_ascii_uppercase())
}

/// `value` with its references replaced by the URLs in `urls` (slug → URL, without a trailing
/// `/`), or `None` while one of them is unknown.
fn resolve(value: &str, urls: &BTreeMap<String, String>) -> anyhow::Result<Option<String>> {
    let mut out = value.to_owned();
    for slug in function_refs(value).map_err(anyhow::Error::msg)? {
        let Some(url) = urls.get(&slug) else {
            return Ok(None);
        };
        out = out.replace(
            &format!("${{{}}}", function_url_var(&slug)),
            url.trim_end_matches('/'),
        );
    }
    Ok(Some(out))
}

/// A rendered `release.ts`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rendered {
    /// The file.
    pub ts: String,
    /// The env left out because a function it refers to has no URL yet, as `<slug>.<VAR>`.
    pub pending: Vec<String>,
}

/// Render `release.ts` for the functions `config` deploys from `manifest`. `sources` maps each
/// to its `source` directory, relative to the deploy repository (where neon.ts is); `urls`, the
/// branch's function URLs by slug, resolves the env's `${<SLUG>_FUNCTION_URL}` references.
pub fn release_ts(
    manifest: &DistributionManifest,
    config: &DeployConfig,
    sources: &BTreeMap<String, String>,
    urls: &BTreeMap<String, String>,
) -> anyhow::Result<Rendered> {
    let mut functions = Map::new();
    let mut triggers = Map::new();
    let mut pending = Vec::new();
    let deployed = config.deployed(manifest)?;
    for &slug in &deployed {
        let function = &manifest.functions[slug];
        let Some(source) = sources.get(slug) else {
            bail!("no source for function '{slug}'");
        };
        let mut env = function.env.clone();
        env.extend(config.settings(slug).env);
        let mut resolved = BTreeMap::new();
        for (name, value) in env {
            let at = || format!("function '{slug}', env {name}");
            for target in function_refs(&value)
                .map_err(anyhow::Error::msg)
                .with_context(at)?
            {
                ensure!(
                    deployed.contains(&target.as_str()),
                    "{}: `${{{}}}` refers to '{target}', which this deployment doesn't ship",
                    at(),
                    function_url_var(&target)
                );
            }
            match resolve(&value, urls)? {
                Some(value) => {
                    resolved.insert(name, value);
                }
                None => pending.push(format!("{slug}.{name}")),
            }
        }
        let mut entry = Map::new();
        if let Some(name) = &function.name {
            entry.insert("name".into(), name.clone().into());
        }
        entry.insert("source".into(), source.clone().into());
        // The zips are prebuilt: deployed as they are.
        entry.insert("bundler".into(), "none".into());
        entry.insert("env".into(), json!(resolved));
        functions.insert(slug.to_owned(), Value::Object(entry));
        for (name, trigger) in &function.triggers {
            ensure!(
                triggers.insert(name.clone(), trigger.clone()).is_none(),
                "two functions have a trigger named '{name}'"
            );
        }
    }
    let rules: Vec<Value> = config
        .branches
        .iter()
        .map(
            |rule| json!({ "pattern": branch::regex_source(rule), "policy": branch::policy(rule) }),
        )
        .collect();

    let commit = manifest
        .commit
        .as_deref()
        .map(|c| format!(" (commit {})", &c[..c.len().min(12)]))
        .unwrap_or_default();
    let pretty = |v: &Value| serde_json::to_string_pretty(v).expect("JSON values serialize");
    let ts = format!(
        r#"// Generated by `trestle deploy` from release v{version}{commit}.
// Don't edit it: change deploy.toml (or the release pin) and deploy again.
// neon.ts spreads it:
//
//   export default defineConfig({{ auth: true, ...release }});

/** The release these functions come from. */
export const release = {release};

/** The release's functions, as `neon deploy` ships them. */
export const functions = {functions};

/** The release's triggers, for the functions above. */
export const triggers = {triggers};

/** The buckets the release's functions need. */
export const buckets = {buckets};

/** deploy.toml's `[[branches]]`, first match wins (`pattern: null`: the default branch). */
const rules = {rules};

/** neon.ts's `branch` hook: the policy of the first rule matching the branch. */
export function branch(b: {{ name: string; isDefault: boolean }}) {{
  for (const r of rules) {{
    if (r.pattern === null ? b.isDefault : new RegExp(r.pattern).test(b.name)) return r.policy;
  }}
  return {{}};
}}

export default {{ functions, triggers, buckets, branch }};
"#,
        version = manifest.version(),
        release = Value::from(manifest.version().to_owned()),
        functions = pretty(&Value::Object(functions)),
        triggers = pretty(&Value::Object(triggers)),
        buckets = pretty(&json!(manifest.buckets)),
        rules = pretty(&Value::Array(rules)),
    );
    Ok(Rendered { ts, pending })
}
