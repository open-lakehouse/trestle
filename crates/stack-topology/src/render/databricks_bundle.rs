//! The Databricks asset bundle's files (see [`databricks_bundle`](crate::databricks_bundle)):
//! `databricks.yml`, each app's `app.yaml` in its source directory, and a `.gitignore` for the
//! files the user drops in. Pure, like the rest of rendering.

use minijinja::{Environment, Value, context};

use crate::databricks_bundle::{BundleApp, DatabricksBundle};
use crate::render::output::OutputFile;

const DATABRICKS_YML: &str = include_str!("../../templates/hosted/databricks/databricks.yml.jinja");
const APP_YAML: &str = include_str!("../../templates/hosted/databricks/app.yaml.jinja");

/// A YAML scalar for any value: its JSON form, which YAML reads as the same value (a string is
/// double-quoted, escaped as JSON escapes it).
fn yaml(value: Value) -> Result<String, minijinja::Error> {
    serde_json::to_string(&value)
        .map_err(|e| minijinja::Error::new(minijinja::ErrorKind::InvalidOperation, e.to_string()))
}

fn environment() -> Environment<'static> {
    let mut env = Environment::new();
    env.set_keep_trailing_newline(true);
    env.add_filter("yaml", yaml);
    env
}

/// The files of `bundle`, under its [`dir`](DatabricksBundle::dir), for the environment
/// `env_name`.
pub fn databricks_bundle_files(bundle: &DatabricksBundle, env_name: &str) -> Vec<OutputFile> {
    let env = environment();
    let at = |path: &str| format!("{}/{path}", bundle.dir);
    let volumes: Vec<_> = bundle.apps.iter().flat_map(|a| &a.spec.volumes).collect();
    let render = |source: &str, ctx: Value| {
        env.render_str(source, ctx)
            .expect("the bundle's templates render any bundle")
    };
    let mut files = vec![OutputFile::plain(
        at("databricks.yml"),
        render(
            DATABRICKS_YML,
            context! {
                b => bundle,
                env_name,
                volumes,
                uses_lakebase => bundle.uses_lakebase(),
                uses_secrets => bundle.uses_secrets(),
            },
        ),
    )];
    for app in &bundle.apps {
        files.push(OutputFile::plain(
            at(&format!("apps/{}/app.yaml", app.spec.name)),
            render(APP_YAML, app_context(app)),
        ));
    }
    files.push(OutputFile::plain(at(".gitignore"), gitignore(bundle)));
    files
}

fn app_context(app: &BundleApp) -> Value {
    let volume_envs: Vec<_> = app
        .spec
        .volumes
        .iter()
        .filter(|v| v.env.is_some())
        .collect();
    context! { app, volume_envs }
}

/// What the bundle's `.gitignore` keeps out of version control: the CLI's state, and the files
/// each app's directory gets before a deploy (a build artifact).
fn gitignore(bundle: &DatabricksBundle) -> String {
    let mut out = String::from("# The Databricks CLI's deployment state.\n.databricks/\n");
    let files: Vec<String> = bundle
        .apps
        .iter()
        .flat_map(|a| {
            a.spec
                .files
                .iter()
                .map(move |f| format!("apps/{}/{}", a.spec.name, f.path.trim_end_matches('/')))
        })
        .collect();
    if !files.is_empty() {
        out.push_str("# What the apps' directories get before a deploy (see README.md).\n");
        for file in files {
            out.push_str(&file);
            out.push('\n');
        }
    }
    out
}
