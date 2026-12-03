#!/usr/bin/env bash
# Capture what the Neon CLI prints for the verbs olai-stack-runtime's `NeonControl` drives, as
# test fixtures (#272 spike, extended for #486). Run against a THROWAWAY project: it creates,
# resets and deletes branches, a database and a role, a bucket, credentials, functions (also
# through `neon deploy`), and enables Neon Auth with an OAuth server, domains and clients, and
# signs a user up to run a stack gateway's authorization code flow (`oauth_flow.py`).
#
#   scripts/neon-capture/capture.sh <project-id> <org-id>
#
# Raw output goes to a private temp dir (it holds passwords and keys), then scrub.py writes the
# committable copy to crates/stack-runtime/tests/fixtures/neon/<neon version>/. Needs `neon`,
# `npm` (for `neon deploy`'s @neon/config) and `psql` or `docker` (to time a new database's first
# connection). The AI Gateway verbs need a paid plan; without one their files hold the error.
set -euo pipefail

P=${1:?usage: capture.sh <project-id> <org-id>}
ORG=${2:?usage: capture.sh <project-id> <org-id>}
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
version=$(neon --version | tail -1)
raw=$(mktemp -d)
chmod 700 "$raw"
out="$root/crates/stack-runtime/tests/fixtures/neon/$version"
fn=$(mktemp -d)
# The raw output is kept when a step fails (see the message below), removed on success.
trap 'rm -rf "$fn"' EXIT
trap 'echo "failed; raw output (with secrets) kept in $raw" >&2' ERR

n() { neon "$@" --project-id "$P" --output json; }
expires() { python3 -c "import datetime;print((datetime.datetime.now(datetime.UTC)+datetime.timedelta(hours=3)).strftime('%Y-%m-%dT%H:%M:%SZ'))"; }
cd "$raw"

# Account and projects. Without --org-id, `projects list` stops at an interactive org picker.
neon me --output json >me.json
# Only the project's org: the others the account belongs to are nobody else's business.
neon orgs list --output json | ORG="$ORG" python3 -c "import json,os,sys;print(json.dumps([o for o in json.load(sys.stdin) if o['id']==os.environ['ORG']],indent=2))" >orgs-list.json
neon projects list --org-id "$ORG" --output json >projects-list.json

# Branches: create with a parent, an expiry and an annotation (the ownership marker), get,
# list (the CLI drops annotations; the API keeps them), connection strings, reset, delete.
n branches list >branches-list.json
# The project's default branch (`main` in a new project), which everything below works on.
def=$(python3 -c "import json;print([b['name'] for b in json.load(open('branches-list.json')) if b.get('default')][0])")
# What this script creates, removed: a run that failed half-way leaves it behind, and a second
# run then trips over it (a second database makes database-less verbs ambiguous). Run before the
# captures and again at the end, so the script can run again.
leftovers() {
  local o=(--project-id "$P" --branch "$def")
  for b in spike-a spike-b; do n branches delete "$b" >/dev/null 2>&1 || true; done
  for f in spikefn deployfn; do neon functions delete "$f" "${o[@]}" --yes >/dev/null 2>&1 || true; done
  neon buckets delete mlflow-artifacts "${o[@]}" >/dev/null 2>&1 || true
  neon databases delete unitycatalog "${o[@]}" >/dev/null 2>&1 || true
  neon roles delete authz_reader "${o[@]}" >/dev/null 2>&1 || true
  # Each file is JSON followed by a WARNING line.
  for id in $(neon credentials list "${o[@]}" --output json 2>/dev/null | python3 -c "
import json, sys
c, _ = json.JSONDecoder().raw_decode(sys.stdin.read().lstrip())
print(' '.join(x['token_id'] for x in c if x['name'].startswith('trestle-spike')))"); do
    neon credentials revoke "$id" "${o[@]}" >/dev/null
  done
}
leftovers
n branches create --name spike-a --parent "$def" --expires-at "$(expires)" \
  --annotation '{"trestle.owner":"trestle","trestle.instance":"spike"}' >branches-create.json
spike_a=$(python3 -c "import json;print(json.load(open('branches-create.json'))['branch']['id'])")
n branches get spike-a >branches-get.json
neon api "/projects/$P/branches/$spike_a" --output json >api-branch.json
neon api "/projects/$P/branches?search=spike" --output json >api-branches.json
neon connection-string spike-a --project-id "$P" --output json >cs-direct.json
neon connection-string spike-a --project-id "$P" --pooled --output json >cs-pooled.json
neon connection-string spike-a --project-id "$P" --extended --output json >cs-extended.json
n branches reset spike-a --parent >branches-reset.json

# Object storage: a bucket, a scoped credential (its token id is the S3 access key id) and the
# branch's endpoint (API only), then an S3 round trip with them.
main=$(python3 -c "import json;print([b['id'] for b in json.load(open('branches-list.json')) if b.get('default')][0])")
n functions list --branch "$def" >functions-list-empty.json
n buckets list --branch "$def" >buckets-list-empty.json
n credentials list --branch "$def" >credentials-list-empty.json
n buckets create mlflow-artifacts --branch "$def" >buckets-create.json
n buckets list --branch "$def" >buckets-list.json
n credentials create --branch "$def" --name trestle-spike-s3 \
  --scope storage:read --scope storage:write >credentials-create.json
neon api "/projects/$P/branches/$main/storage" --output json >api-storage.json

# Databases: a second database and a second role, as on a branch that already runs other
# services; the CLI then picks no default database or owner.
n databases list --branch "$def" >databases-list-one.json
n roles create --name authz_reader --branch "$def" >/dev/null
n databases create --name unitycatalog --owner-name neondb_owner --branch "$def" >databases-create.json
# How long until the compute serves it (NeonCli::create_database waits for this).
url=$(neon connection-string "$def" --project-id "$P" --database-name unitycatalog)
if command -v psql >/dev/null; then pg() { psql "$1" -c 'select 1'; }
else docker pull -q postgres:18-alpine >/dev/null; pg() { docker run --rm postgres:18-alpine psql "$1" -c 'select 1'; }; fi
start=$(date +%s)
for _ in $(seq 1 60); do pg "$url" >/dev/null 2>&1 && break; sleep 1; done
echo "first connection after $(($(date +%s) - start)) s" >databases-create-latency.txt
n databases list --branch "$def" >databases-list.json
n databases create --name mlflow --branch "$def" >databases-create-no-owner.out 2>databases-create-no-owner.err || true
neon connection-string "$def" --project-id "$P" --extended --output json \
  >cs-no-database.out 2>cs-no-database.err || true

# The AI Gateway (paid plans only).
neon api "/projects/$P/branches/$main/ai_gateway" --output json >api-ai-gateway.json 2>&1 || true
n credentials create --branch "$def" --name trestle-spike-ai --scope ai_gateway:invoke \
  >credentials-create-ai-gateway.json 2>&1 || true

# Functions: deploy one to main, then see which branches get it.
(cd "$fn" && neon functions new basic --slug spikefn --yes --dir ./spikefn --project-id "$P" >/dev/null)
n functions templates list >functions-templates.json
(cd "$fn" && neon functions deploy spikefn --src ./spikefn --project-id "$P" --branch "$def" \
  --output json) >functions-deploy.out
n functions list --branch "$def" >functions-list.json
n functions get spikefn --branch "$def" >functions-get.json
n functions get spikefn --branch "$def" --list-env-variables >functions-get-env-none.json
# A function's env, set by deploying it again (there is no verb that sets env alone): does a
# second --env replace the first, or add to it?
(cd "$fn" && neon functions deploy spikefn --src ./spikefn --project-id "$P" --branch "$def" \
  --env SPIKE_A=one --output json) >functions-deploy-env.out
n functions get spikefn --branch "$def" --list-env-variables >functions-get-env.json
(cd "$fn" && neon functions deploy spikefn --src ./spikefn --project-id "$P" --branch "$def" \
  --env SPIKE_B=two --output json) >functions-deploy-env-2.out
n functions get spikefn --branch "$def" --list-env-variables >functions-get-env-2.json
n functions get nosuchfn --branch "$def" --list-env-variables >functions-get-missing.out \
  2>functions-get-missing.err || true

# A function's env through the API, the body on stdin so no value reaches argv (#498):
# `POST …/functions/{slug}/deployments` without `zip` redeploys the latest bundle with the new
# `environment` (a JSON-encoded string map). The endpoint is multipart; first a JSON body as
# `neon api -d -` sends it, then the same as multipart/form-data. After each, the env names:
# does it replace the env, or add to it as `--env` does?
fnapi="/projects/$P/branches/$main/functions/spikefn"
neon api "$fnapi/deployments" --describe >api-deployments-describe.txt 2>&1 || true
printf '%s' '{"environment":"{\"SPIKE_C\":\"three\"}"}' |
  neon api "$fnapi/deployments" -X POST -d - -i >api-deployments-json.out \
  2>api-deployments-json.err || true
sleep 5
n functions get spikefn --branch "$def" >functions-get-after-json.json
n functions get spikefn --branch "$def" --list-env-variables >functions-get-env-after-json.json
boundary=trestle-capture-boundary
printf -- '--%s\r\nContent-Disposition: form-data; name="environment"\r\n\r\n%s\r\n--%s--\r\n' \
  "$boundary" '{"SPIKE_D":"four"}' "$boundary" |
  neon api "$fnapi/deployments" -X POST -d - -i \
    -H "Content-Type:multipart/form-data; boundary=$boundary" >api-deployments-multipart.out \
  2>api-deployments-multipart.err || true
sleep 5
n functions get spikefn --branch "$def" >functions-get-after-multipart.json
n functions get spikefn --branch "$def" --list-env-variables \
  >functions-get-env-after-multipart.json
# Neither works: `neon api -d` always sends JSON (it JSON-encodes a body that doesn't parse),
# and the endpoint takes only multipart. So `NeonCli::set_function_env` deploys a `neon.ts`
# declaring just the function, its values read from the CLI's process environment (under
# names of its own, so a value never reaches argv and a secret named like one the CLI reads,
# NEON_API_KEY, doesn't change the CLI's login). Like `--env`, it adds to the env.
envdeploy=$(mktemp -d)
trap 'rm -rf "$fn" "$envdeploy"' EXIT
mkdir "$envdeploy/spikefn"
printf 'export default { fetch() { return new Response("ok"); } };\n' >"$envdeploy/spikefn/index.mjs"
cat >"$envdeploy/neon.ts" <<'TS'
export default {
  functions: {
    "spikefn": {
      name: "spikefn",
      source: "./spikefn",
      bundler: "none",
      env: { "SPIKE_E": process.env["TRESTLE_FUNCTION_ENV_0"]! },
    },
  },
};
TS
n functions get spikefn --branch "$def" >functions-get-before-env-deploy.json
(cd "$envdeploy" && TRESTLE_FUNCTION_ENV_0=five neon deploy --project-id "$P" --branch "$def" \
  --no-env-pull --update-existing --allow-protected --output json) >deploy-function-env.out \
  2>deploy-function-env.err
n functions get spikefn --branch "$def" --list-env-variables >functions-get-env-after-deploy.json

# `neon deploy`: a neon.ts declaring a second function (with env), applied to main.
deploy=$(mktemp -d)
trap 'rm -rf "$fn" "$deploy"' EXIT
cp -R "$fn/spikefn" "$deploy/deployfn"
cat >"$deploy/neon.ts" <<'TS'
import { defineConfig } from "@neon/config/v1";

export default defineConfig({
  functions: {
    deployfn: { name: "deploy spike", source: "./deployfn", env: { SPIKE_MODE: "neon.ts" } },
  },
});
TS
(cd "$deploy" && npm init -y >/dev/null && npm install --no-audit --no-fund @neon/config >/dev/null)
(cd "$deploy" && neon deploy --project-id "$P" --branch "$def" --no-env-pull --update-existing \
  --output json) >deploy.out 2>deploy.err
n functions get deployfn --branch "$def" --list-env-variables >functions-get-env-deployed.json
# A neon.ts that doesn't evaluate.
echo 'export default 1 +' >"$deploy/neon.ts"
(cd "$deploy" && neon deploy --project-id "$P" --branch "$def" --no-env-pull --update-existing \
  --output json) >deploy-broken.out 2>deploy-broken.err || true

# Neon Auth: off, enabled, its OAuth server, a trusted domain, a public client, providers.
na() { neon neon-auth "$@" --project-id "$P" --branch "$def" --output json; }
# `neon-auth disable` keeps the trusted domains, the OAuth server's settings and its clients, so
# a branch an earlier run used still has them, and adding a domain it already trusts fails with
# a bare `ERROR: request failed` (the 2026-12-03 run stopped there). Once it is enabled, start
# from none of them. The order matters: an enabled server whose pages' origin is no longer
# trusted refuses every change and lists no clients (OAUTH_PROVIDER_NOT_ENABLED), so trust the
# pages' origin, delete the clients, switch the server off, and only then drop the domains.
json_list() { python3 -c "
import json, sys
try:
    v, _ = json.JSONDecoder().raw_decode(sys.stdin.read().lstrip())
except ValueError:
    v = []
print(' '.join(x['$1'] for x in v))"; }
neon_auth_reset() {
  na domain list | json_list domain | grep -qw https://web.example.com ||
    na domain add https://web.example.com >/dev/null 2>&1 || true
  for c in $(na oauth-client list 2>/dev/null | json_list client_id); do
    na oauth-client delete "$c" >/dev/null
  done
  na config oauth-server update --no-enabled >/dev/null 2>&1 || true
  for d in $(na domain list | json_list domain); do
    na domain delete "$d" >/dev/null
  done
}
neon neon-auth disable --project-id "$P" --branch "$def" >/dev/null 2>&1 || true
na status >neon-auth-status-off.out 2>neon-auth-status-off.err || echo "exit $?" >>neon-auth-status-off.err
na enable --database-name neondb >neon-auth-enable.out
neon_auth_reset
na status >neon-auth-status.json
na config oauth-server get >oauth-server-get-initial.json
na config oauth-server update --resources https://spike.example.com >oauth-server-update.out
# The pages' origin must be a trusted domain before the server may send users there.
na config oauth-server update --enabled --login-page https://web.example.com/login \
  --consent-page https://web.example.com/consent \
  >oauth-server-enable-untrusted.out 2>oauth-server-enable-untrusted.err || true
na domain list >domain-list-empty.json
na domain add https://web.example.com >domain-add.out
# Adding it again: the CLI's error doesn't say why.
na domain add https://web.example.com >domain-add-existing.out 2>domain-add-existing.err || true
# A stack gateway's origin (`https://<env>.localhost:<port>`): a trusted domain like any other?
na domain add https://spike.localhost:8443 >domain-add-localhost.out
na domain list >domain-list.json
na domain allow-localhost get >domain-allow-localhost.json
na config oauth-server update --enabled --login-page https://web.example.com/login \
  --consent-page https://web.example.com/consent >oauth-server-enable.out
na config oauth-server get >oauth-server-get.json
na oauth-client create --name spike --type public \
  --redirect-uris http://127.0.0.1:8765/callback --resources https://spike.example.com \
  >oauth-client-create.out
na oauth-client list >oauth-client-list.json
client=$(python3 -c "import json;print(json.load(open('oauth-client-list.json'))[0]['client_id'])")
na oauth-client update "$client" --redirect-uris http://127.0.0.1:8766/callback >oauth-client-update.out
na oauth-client create --name empty --type public --redirect-uris \
  >oauth-client-create-empty.out 2>oauth-client-create-empty.err || true
na oauth-provider list >oauth-provider-list.json
# A stack gateway's client (#509): confidential, its redirect on the gateway's `*.localhost`
# origin, two resources, no consent. Then a user's authorization code flow with both resources
# (oauth_flow.py): the token response and the access token's claims, never the tokens.
na config oauth-server update --resources https://spike.example.com https://spike-2.example.com \
  >oauth-server-update-two.out
na oauth-client create --name spike-gateway --type confidential --skip-consent \
  --redirect-uris https://spike.localhost:8443/oauth2/callback \
  --resources https://spike.example.com https://spike-2.example.com \
  >oauth-client-create-confidential.out 2>oauth-client-create-confidential.err
python3 -I "$here/oauth_flow.py" neon-auth-status.json oauth-client-create-confidential.out \
  https://web.example.com https://spike.example.com https://spike-2.example.com >oauth-flow.json
n branches create --name spike-b --parent "$def" --expires-at "$(expires)" --no-secrets >branches-create-b.json
sleep 5
n functions list --branch spike-b >functions-list-child.json
n functions list --branch spike-a >functions-list-older.json
n branches reset spike-a --parent >branches-reset-2.json
n functions list --branch spike-a >functions-list-after-reset.json
spike_b=$(python3 -c "import json;print(json.load(open('branches-create-b.json'))['branch']['id'])")
n buckets list --branch spike-b >buckets-list-child.json
n credentials list --branch spike-b >credentials-list-child.json
neon api "/projects/$P/branches/$spike_b/storage" --output json >api-storage-child.json
# Does a child branch get its parent's Neon Auth?
neon neon-auth status --project-id "$P" --branch spike-b --output json >neon-auth-status-child.out 2>&1 || true
# And its trusted domains and OAuth clients (a stack's per-revision branch needs its gateway's)?
neon neon-auth domain list --project-id "$P" --branch spike-b --output json >domain-list-child.out 2>&1 || true
neon neon-auth oauth-client list --project-id "$P" --branch spike-b --output json \
  >oauth-client-list-child.out 2>&1 || true
n functions get spikefn --branch spike-b --list-env-variables >functions-get-env-child.json
n branches delete spike-b >branches-delete.json
n branches delete spike-a >/dev/null

# Leave the default branch as it was, so the script can run again. Neon Auth's domains, clients
# and the probe user outlive `neon-auth disable`: remove them first.
o=(--project-id "$P" --branch "$def")
neon_auth_reset
neon neon-auth user delete "$(python3 -c "import json;print(json.load(open('oauth-flow.json'))['user_id'])")" \
  "${o[@]}" >/dev/null
neon neon-auth disable "${o[@]}" >/dev/null
leftovers

python3 -I "$here/scrub.py" "$raw" "$out"
rm -rf "$raw"
echo "Review $out before committing; then delete the project: neon projects delete $P"
