//! The gateway `neon-hybrid` renders under Neon Auth (#509), run in Docker: it accepts a Neon
//! Auth token for one of its audiences and forwards it with the identity it asserts, and refuses
//! a missing, foreign, expired or forged one.
//!
//! Needs Docker (`--features emulator-it`). The rendered `envoy.yaml` is used as is, but for two
//! things: the JWKS is the test's own key (inline, in place of the branch's URL), and only the
//! listener's plain-HTTP chain is kept (the TLS one needs the minted certificate). The upstream
//! MLflow is an echo server that returns the request it saw.

#![cfg(feature = "emulator-it")]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signer, SigningKey};
use olai_stack_topology::{
    DistributionManifest, EnvManifest, RELEASE_MANIFEST_FILE, Secrets, baseline_catalog,
};
use serde_json::{Value, json};

/// An upstream that echoes the request (headers included) as JSON.
const ECHO_IMAGE: &str = "mendhak/http-https-echo:39";
const ISSUER: &str = "https://ep-example-123456.neonauth.eu-central-1.aws.neon.tech/neondb/auth";
const AUDIENCE: &str = "https://unitycatalog.luminescent-lakehouse.dev";
const KID: &str = "test-key";
/// The gateway's host as a browser addresses it.
const AUTHORITY: &str = "neon-hybrid.localhost:9080";

fn scenario_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/scenarios/neon-hybrid")
}

/// The scenario's rendered `envoy.yaml` and the image its compose fragment runs.
fn rendered_gateway() -> (String, String) {
    let dir = scenario_dir();
    let mut manifest =
        EnvManifest::from_toml(&std::fs::read_to_string(dir.join("env.toml")).unwrap()).unwrap();
    let secrets: Secrets = std::fs::read_to_string(dir.join("secrets.env"))
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .collect();
    manifest.context.secrets = Some(secrets);
    let release = std::fs::read_to_string(dir.join(RELEASE_MANIFEST_FILE)).unwrap();
    manifest.context.release_manifest = Some(DistributionManifest::from_json(&release).unwrap());
    let out = manifest
        .plan(&baseline_catalog())
        .unwrap()
        .materialize()
        .unwrap();
    let file = |path: &str| {
        out.files
            .iter()
            .find(|f| f.path == path)
            .unwrap_or_else(|| panic!("no {path}"))
            .contents
            .clone()
    };
    let compose: serde_yaml::Value =
        serde_yaml::from_str(&file("modules/envoy/compose.yaml")).unwrap();
    let image = compose["services"]["envoy"]["image"]
        .as_str()
        .unwrap()
        .to_string();
    (file("modules/envoy/envoy.yaml"), image)
}

fn signing_key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn jwks(key: &SigningKey) -> String {
    json!({"keys": [{
        "kty": "OKP",
        "crv": "Ed25519",
        "alg": "EdDSA",
        "use": "sig",
        "kid": KID,
        "x": URL_SAFE_NO_PAD.encode(key.verifying_key().as_bytes()),
    }]})
    .to_string()
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// A Neon Auth access token's shape (see docs/neon.md), with `claims` merged over it.
fn token(key: &SigningKey, claims: Value) -> String {
    let mut body = json!({
        "sub": "69f6d410-5b64-48da-b0c9-13268d06499d",
        "aud": [AUDIENCE, format!("{ISSUER}/oauth2/userinfo")],
        "iss": ISSUER,
        "scope": "openid profile email offline_access",
        "iat": now(),
        "exp": now() + 600,
    });
    for (k, v) in claims.as_object().unwrap() {
        body[k] = v.clone();
    }
    let header = json!({"alg": "EdDSA", "kid": KID, "typ": "at+jwt"});
    let signed = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(body.to_string())
    );
    let signature = key.sign(signed.as_bytes());
    format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature.to_bytes()))
}

/// The rendered bootstrap with the test's JWKS and only the plain-HTTP chain.
fn test_bootstrap(rendered: &str, jwks: &str) -> String {
    let mut doc: serde_yaml::Value = serde_yaml::from_str(rendered).unwrap();
    let listener = &mut doc["static_resources"]["listeners"][0];
    let chains = listener["filter_chains"].as_sequence().unwrap().clone();
    let plain = chains
        .into_iter()
        .find(|c| c.get("filter_chain_match").is_none())
        .expect("a plain-HTTP chain");
    listener["filter_chains"] = serde_yaml::Value::Sequence(vec![plain]);
    listener
        .as_mapping_mut()
        .unwrap()
        .remove("listener_filters");
    let filters = listener["filter_chains"][0]["filters"][0]["typed_config"]["http_filters"]
        .as_sequence_mut()
        .unwrap();
    let jwt = filters
        .iter_mut()
        .find(|f| f["name"] == "envoy.filters.http.jwt_authn")
        .expect("jwt_authn");
    let provider = jwt["typed_config"]["providers"]["oidc"]
        .as_mapping_mut()
        .unwrap();
    assert!(provider.remove("remote_jwks").is_some());
    provider.insert(
        "local_jwks".into(),
        serde_yaml::to_value(json!({ "inline_string": jwks })).unwrap(),
    );
    serde_yaml::to_string(&doc).unwrap()
}

fn docker(args: &[&str]) -> String {
    let out = Command::new("docker").args(args).output().expect("docker");
    assert!(
        out.status.success(),
        "docker {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// The containers and network of one run, removed when dropped.
struct Run {
    name: String,
    dir: PathBuf,
}

impl Drop for Run {
    fn drop(&mut self) {
        for c in ["envoy", "mlflow"] {
            let _ = Command::new("docker")
                .args(["rm", "-f", &format!("{}-{c}", self.name)])
                .output();
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &self.name])
            .output();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The headers the echo upstream received.
    fn upstream_headers(&self) -> Value {
        let start = self.body.find('{').expect("a JSON body");
        let end = self.body.rfind('}').unwrap();
        serde_json::from_str::<Value>(&self.body[start..=end]).unwrap()["headers"].clone()
    }
}

fn get(port: u16, path: &str, headers: &[(&str, &str)]) -> Response {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut request = format!("GET {path} HTTP/1.1\r\nHost: {AUTHORITY}\r\nConnection: close\r\n");
    for (k, v) in headers {
        request.push_str(&format!("{k}: {v}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let mut lines = head.lines();
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    Response {
        status,
        headers,
        body: body.to_string(),
    }
}

fn host_port(container: &str, port: u16) -> u16 {
    let mapped = docker(&["port", container, &format!("{port}/tcp")]);
    mapped
        .lines()
        .next()
        .unwrap()
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

fn start(bootstrap: &str, image: &str) -> (Run, u16) {
    let name = format!("trestle-neon-auth-{}", std::process::id());
    let dir = std::env::temp_dir().join(&name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("envoy.yaml"), bootstrap).unwrap();
    let run = Run {
        name: name.clone(),
        dir: dir.clone(),
    };
    docker(&["network", "create", &name]);
    // MLflow's cluster is `mlflow:5000`.
    docker(&[
        "run",
        "-d",
        "--name",
        &format!("{name}-mlflow"),
        "--network",
        &name,
        "--network-alias",
        "mlflow",
        "-e",
        "HTTP_PORT=5000",
        ECHO_IMAGE,
    ]);
    let envoy = format!("{name}-envoy");
    // Created, given its bootstrap, then started: no bind mount, which a remote Docker host
    // (or a VM that doesn't share the temp dir) can't see.
    docker(&[
        "create",
        "--name",
        &envoy,
        "--network",
        &name,
        "-p",
        "127.0.0.1::10000",
        "-p",
        "127.0.0.1::9901",
        "-e",
        "NEON_AUTH_CLIENT_SECRET=test-client-secret",
        "-e",
        "NEON_AUTH_COOKIE_KEY=test-cookie-key",
        image,
        "-c",
        "/etc/envoy/envoy.yaml",
        "--log-level",
        "warn",
    ]);
    docker(&[
        "cp",
        &dir.join("envoy.yaml").display().to_string(),
        &format!("{envoy}:/etc/envoy/envoy.yaml"),
    ]);
    docker(&["start", &envoy]);
    std::thread::sleep(Duration::from_secs(1));
    if docker(&["inspect", "-f", "{{.State.Running}}", &envoy]) != "true" {
        let logs = Command::new("docker")
            .args(["logs", &envoy])
            .output()
            .unwrap();
        panic!(
            "the gateway exited: {}",
            String::from_utf8_lossy(&logs.stderr)
        );
    }
    let (gateway, admin) = (host_port(&envoy, 10000), host_port(&envoy, 9901));
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let ready = TcpStream::connect(("127.0.0.1", admin)).is_ok()
            && std::panic::catch_unwind(|| get(admin, "/ready", &[]).status == 200)
                .unwrap_or(false);
        // And the upstream answering through it.
        if ready && get(gateway, "/mlflow/", &[("Accept", "application/json")]).status == 401 {
            break;
        }
        if Instant::now() > deadline {
            let logs = Command::new("docker")
                .args(["logs", &envoy])
                .output()
                .unwrap();
            panic!(
                "the gateway never came up: {}",
                String::from_utf8_lossy(&logs.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    (run, gateway)
}

#[test]
fn the_rendered_gateway_accepts_neon_auth_tokens_and_refuses_others() {
    let (rendered, image) = rendered_gateway();
    let key = signing_key(7);
    let (_run, port) = start(&test_bootstrap(&rendered, &jwks(&key)), &image);
    let bearer = |t: &str| format!("Bearer {t}");

    // A valid token: forwarded, and the identity it asserts replaces a forged one.
    let valid = token(&key, json!({}));
    let ok = get(
        port,
        "/mlflow/",
        &[
            ("Authorization", &bearer(&valid)),
            ("Remote-User", "mallory"),
            ("Remote-Email", "mallory@example.com"),
        ],
    );
    assert_eq!(ok.status, 200, "{}", ok.body);
    let seen = ok.upstream_headers();
    assert_eq!(seen["authorization"], bearer(&valid));
    assert_eq!(seen["remote-user"], "69f6d410-5b64-48da-b0c9-13268d06499d");
    assert!(seen.get("remote-email").is_none(), "{seen}");

    // No token: an API caller is refused, a browser sent to sign in at Neon Auth.
    let api = get(port, "/mlflow/", &[("Accept", "application/json")]);
    assert_eq!(api.status, 401);
    let browser = get(port, "/mlflow/", &[("Accept", "text/html")]);
    assert_eq!(browser.status, 302);
    let location = browser.header("location").unwrap();
    assert!(
        location.starts_with(&format!("{ISSUER}/oauth2/authorize?")),
        "{location}"
    );
    for part in [
        "client_id=placeholder-client-id",
        "redirect_uri=https%3A%2F%2Fneon-hybrid.localhost%3A9080%2Foauth2%2Fcallback",
        "resource=https%3A%2F%2Funitycatalog.luminescent-lakehouse.dev",
        "code_challenge_method=S256",
    ] {
        assert!(location.contains(part), "{part} not in {location}");
    }

    // Foreign, expired or forged tokens: refused (401; a valid token for another audience 403).
    let other_key = signing_key(9);
    for (why, bad, status) in [
        (
            "another issuer",
            token(
                &key,
                json!({"iss": "https://ep-other.neonauth.example/neondb/auth"}),
            ),
            401,
        ),
        (
            "another audience",
            token(&key, json!({"aud": "https://other.example.com"})),
            403,
        ),
        (
            "expired",
            token(&key, json!({"exp": now() - 3600, "iat": now() - 7200})),
            401,
        ),
        ("another key", token(&other_key, json!({})), 401),
        ("not a JWT", "not-a-token".into(), 401),
    ] {
        let refused = get(
            port,
            "/mlflow/",
            &[
                ("Authorization", &bearer(&bad)),
                ("Accept", "application/json"),
            ],
        );
        assert_eq!(refused.status, status, "{why}: {}", refused.body);
    }
}
