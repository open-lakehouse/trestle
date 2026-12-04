# Neon from trestle: what the CLI does

Status: spike for WP2 (open-lakehouse/trestle#272), run on 2026-11-02 against
`neon` 8.16.0 (Homebrew), in a throwaway project in the open-lakehouse org. It was
re-captured on 2026-12-01 against `neon` 9.9.2 for #486, which added `neon deploy`, a
function's env and Neon Auth. The captured output is in
`crates/stack-runtime/tests/fixtures/neon/9.9.2/`. On 2026-12-03 the whole run was
captured again against `neon` 9.11.2 (#498, then #509), into `…/neon/9.11.2/`, which
the tests replay. The first 9.11.2 run stopped at `neon-auth domain add`: the
project still trusted the domain from the 9.9.2 run (see [Neon Auth](#neon-auth)).
#509 added a stack gateway's OAuth client and a user's authorization code flow
(`oauth_flow.py`, which records the token responses' fields and the decoded claims,
never the tokens).
`scripts/neon-capture/capture.sh <project-id> <org-id>` re-captures it on the
project's default branch. It first removes what an earlier, failed run left behind,
and at the end puts the branch back as it found it. `scrub.py` strips
secrets and personal data. The `NeonControl` trait (#274) and its `FakeNeon` are built
on these fixtures. The tests replay them through a stub `neon`
(`crates/stack-runtime/tests/neon.rs`).

## Verbs and their output

| What | Command | Output with `--output json` |
|---|---|---|
| Who am I | `neon me` | JSON object |
| Orgs | `neon orgs list` | JSON array |
| Projects | `neon projects list --org-id <org>` | JSON. **Without `--org-id` it prompts for an org, even with `--output json`**, so a non-interactive caller hangs. |
| Branches | `neon branches list/get/create/reset/delete --project-id <p>` | JSON. `create` and `reset` help output was broken in 8.16.0 (it printed the top-level help); 9.9.2 prints it. |
| Create a branch | `branches create --name <n> --parent <branch> --expires-at <RFC 3339> [--no-secrets] [--annotation <json>]` | `{branch, endpoints, connection_uris}`. The connection URIs, with passwords, are included unless `--no-secrets`. |
| Reset | `branches reset <b> --parent [--preserve-under-name <n>]` | the branch, with `last_reset_at` |
| Expiry | `branches create --expires-at`, or `branches set-expiration <b> --expires-at` | `expires_at` and `ttl_interval_seconds` on the branch |
| Connection string | `neon connection-string <b> [--pooled]` | **a bare URL, not JSON** |
| Connection details | `neon connection-string <b> --extended` | JSON: `connection_string`, `host`, `role`, `password`, `database`, `options` |
| Functions | `neon functions list/get --branch <b>` | JSON, including `invocation_url` |
| Deploy a function | `neon functions deploy <slug> --src <dir> --branch <b>` | **text lines around a JSON object** |
| Buckets | `neon buckets list --branch <b>` | JSON array |
| Create a bucket | `neon buckets create <name> --branch <b>` | **a sentence, not JSON** |
| Storage credential | `neon credentials create --branch <b> --scope storage:read --scope storage:write` | **JSON followed by a `WARNING:` line**, with `token_id`, `api_token` and `s3_secret_access_key` |
| Storage endpoint | `neon api /projects/<p>/branches/<b>/storage` | `{enabled, s3_endpoint, region, force_path_style}` (no CLI verb) |
| Databases | `neon databases list/create --branch <b> [--owner-name <role>]` | JSON |
| Apply a `neon.ts` | `neon deploy --branch <b> --no-env-pull [--update-existing] [--allow-protected]`, run in the directory holding `neon.ts` | **JSON report** (`applied[]`, `conflicts`, `warnings`) on stdout, and a sentence on stderr even on success |
| A function's env | `neon functions get <slug> --list-env-variables` (`-E`) | the function, with `environment` (names only) on `active_deployment` and `current_deployment` |
| Set a function's env | `neon deploy --branch <b> --no-env-pull --update-existing --allow-protected` of a throwaway `neon.ts` declaring just the function, each value read from the CLI's environment (CLI 9.11.2; see below) | the `neon deploy` report, with `envSet` names |
| Neon Auth | `neon neon-auth status/enable --branch <b>` | JSON (`base_url`, `jwks_url`, …). **When it's off, `status` exits 0 and prints a sentence, even with `--output json`** |
| OAuth server | `neon neon-auth config oauth-server get/update` | JSON (`update` prints the new state) |
| Trusted domains | `neon neon-auth domain list/add <url>` | `list`: JSON; **`add`: a sentence** |
| OAuth clients | `neon neon-auth oauth-client list/create/update` | JSON (`create`, `update`: the client) |
| Sign-in providers | `neon neon-auth oauth-provider list` | JSON array of `{id, type}` |
| Any API route | `neon api <path>` | the API's JSON |

So `NeonCli` can't parse every verb as one JSON document. It must take the first
JSON value of the output (`serde_json::Deserializer::into_iter`) and treat the
text-only verbs (bare connection string, bucket create, domain add, Neon Auth's
status when off, and the lines around a function deploy) as text.

## Branches

- **Ownership marker.** The hidden `--annotation '{"trestle.owner":"trestle",…}'`
  on `branches create` is stored. `branches get` and `list` don't show it, but the
  API does: `GET /projects/<p>/branches` returns an `annotations` map keyed by
  branch id. `NeonControl` lists branches through `neon api`, so it only resets
  or deletes branches it owns.
- **Expiry** is native (`expires_at`), and trestle-created branches set it.
- **Reset to parent** restores the data, nothing else (see functions).

## Postgres

- The direct and pooled hosts differ only by `-pooler`
  (`ep-…-pooler.c-<n>.<region>.aws.neon.tech`; the cell `c-<n>` differs between
  projects, `c-8` in the 8.16.0 capture and `c-9` in the 9.9.2 one). `DATABASE_URL` is pooled and
  `DATABASE_URL_UNPOOLED` is direct.
- The URLs carry `sslmode=require&channel_binding=require`. libpq-based clients
  (psycopg, MLflow) accept that. JDBC clients (the Unity Catalog server) need
  checking in #281.
- `--extended` gives the parts for `PG*` (`PGHOST`, `PGUSER`, `PGPASSWORD`,
  `PGDATABASE`).
- **Defaults stop at one.** On a branch with a second database, `connection-string`
  without `--database-name` fails ("Multiple databases found"). With a second role,
  `databases create` without `--owner-name` fails ("More than one role found"). A
  branch that already runs other services has both, so `NeonCli` always names the
  database and gives a new one the main database's owner.
- **A new database may not be served yet.** luminescent-lakehouse saw a database's
  first connections fail right after `databases create` returned, and waited. In the
  9.9.2 capture the first connection succeeded at once. `create_database` connects to
  the new database before returning (30 tries, 2 s apart, each given up after
  10 s, by default:
  `NeonCli::with_database_probe`, or `NEON_DATABASE_WAIT=<seconds>` for the CLI
  `NeonCli::new()` finds, where `0` doesn't wait), and otherwise fails with
  `NeonError::DatabaseUnreachable`.

## Object storage

- A branch's storage is S3-compatible at
  `https://<branch-id>.storage.c-<n>.<region>.aws.neon.tech`, with **path-style
  addressing** (`force_path_style: true`) and region `eu-central-1`. The
  endpoint is only available through the API route above.
- **The credential's `token_id` is the S3 access key id**, and its secret is
  `s3_secret_access_key`. This is what `olai-vended-store/src/neon` already
  assumes. Verified with an `aws s3 cp` / `ls` round trip.
- The first bucket on a branch also creates a "Default object storage
  credential".
- **Children inherit everything.** A branch created from main gets main's
  buckets, their objects, and main's credentials, with the same token ids and
  `branch_id` still pointing at main. A credential minted on main works against
  the child's endpoint. So per-instance vending must mint credentials *on the
  child*, and revoke them on unbind. A credential minted on a parent leaks into
  every later branch.

## Functions

- Slugs are `[a-z0-9]{1,20}`, so they can't contain hyphens. A module names the
  slug it deploys under (`Provides::function`): `unity-catalog-rs` deploys as
  `unitycatalog`.
- `invocation_url` is `https://<branch-id>-<slug>.compute.c-<n>.<region>.aws.neon.tech/`.
- **A new branch copies its parent's functions when it is created.** It gets its
  own deployment and its own URL. Branches created before a deploy don't get the
  function, and resetting them to the parent doesn't add it either. So:
  - ad hoc branches from the app inherit the parent's functions, and no
    `neon deploy` is needed when the parent already has them (this answers the
    open item in luminescent-lakehouse#14);
  - a long-lived branch needs a redeploy after the parent's functions change.
    The bind check (#274: "a missing function is an error at bind time") catches
    a missing one.
- **A function's env is set by deploying it again.** No verb sets env alone:
  `functions deploy <slug> --src <dir> --no-bundle --env K=V` uploads `<dir>` as it is
  (it must hold `index.mjs` or `index.js`), but takes the values as arguments, which
  other processes on the machine can read (`ps`) while it runs. A second deploy's
  `--env` **adds to the env** rather than replacing it (`SPIKE_A`, then `SPIKE_B`,
  gives both). A child branch gets its parent's function env with the function.
- The API has no way around argv through the CLI either (checked with CLI 9.11.2,
  2026-12-03, #498). `PATCH …/functions/{slug}` takes only `name`.
  `POST …/functions/{slug}/deployments` without `zip` redeploys the latest bundle with a
  new `environment`, but it takes only multipart: `neon api -d -` (stdin) sends JSON,
  which it refuses ("unexpected Content-Type: application/json"), and the CLI
  JSON-encodes a body that doesn't parse as JSON, so a hand-written multipart body
  arrives as a string ("multipart: NextPart: EOF").
- So `NeonCli::set_function_env` writes a throwaway `neon.ts` declaring just the
  function (its current `name`, `source` the built directory, `bundler: "none"`) whose
  `env` reads each value from `process.env.TRESTLE_FUNCTION_ENV_<n>`, and runs
  `neon deploy` there with those variables in the CLI's environment. No value is on
  argv or in the file, and a value named like one the CLI reads (`NEON_API_KEY`)
  doesn't change the CLI's login. It needs no `@neon/config`: a plain object
  evaluates. It **adds to the env** like `--env` (`envUnset` stays empty) and leaves
  the branch's other functions alone.
- `functions get -E` lists names only, never values. For a function the branch
  doesn't have, it fails with "function not visible on branch", so
  `NeonControl::function_env` checks `functions list` first and returns `None`.
- **A function URL answered an anonymous request** (HTTP 200). Functions are
  public by default, so UC and lineage must check the caller's Neon Auth token
  themselves. A `functions:invoke` credential scope exists, but nothing enforces
  it on the default URL. Trestle runs them as functions only from a release
  whose manifest says how each one authenticates its callers.

## `neon deploy`

- It applies the `neon.ts` in its working directory (or `--config`). It evaluates the
  file with jiti, so a `neon.ts` that imports `@neon/config` needs it installed next to
  it; one that exports a plain object doesn't.
- Without `--update-existing` it asks before overriding branch settings that differ,
  and without `--allow-protected` it asks before touching a protected branch, so a
  non-interactive caller passes both. `--no-env-pull` skips writing a `.env` with the
  branch's credentials.
- Env that `neon.ts` doesn't declare is left alone, so secrets set with
  `functions deploy --env` survive a deploy.
- A `neon.ts` that doesn't evaluate fails with "Failed to evaluate <path>" on stderr.
  `NeonError::Failed` also falls back to stdout when stderr is empty.

## Neon Auth

- `neon-auth status` on a branch without it exits 0 and prints "Neon Auth is not
  configured for this branch", so `NeonControl::neon_auth` returns `None` then.
- `enable --database-name <db>` keeps the users in `<db>`'s `neon_auth` schema.
- **A child branch gets its parent's Neon Auth**, with its own `base_url` and
  `jwks_url` (another `ep-…` host).
- **The OAuth server's pages must be on a trusted domain.** `oauth-server update
  --enabled --login-page <url>` fails with `OAUTH_PROVIDER_PAGE_NOT_TRUSTED_ORIGIN`
  until `domain add <origin>` has run.
- **The OAuth server's settings, its trusted domains and its clients outlive
  `neon-auth disable`.** Re-enabled, the branch had all of them back.
- **Adding a domain the branch already trusts fails** with a bare `ERROR: request
  failed`, which doesn't say why. List the domains first and add only the missing
  ones (as luminescent-lakehouse's `auth-setup` does).
- **An enabled server whose pages' origin is no longer trusted refuses every
  change**: `oauth-client list` fails with `OAUTH_PROVIDER_NOT_ENABLED` and
  `oauth-server update` with `OAUTH_PROVIDER_PAGE_NOT_TRUSTED_ORIGIN`. Switch it off
  (`update --no-enabled`) before removing the pages' domain.
- **A stack gateway's origin is a trusted domain like any other**:
  `https://<env>.localhost:<port>` is accepted, and so is a redirect URI on it
  (`…/oauth2/callback`). `domain allow-localhost` was on in the project; it covers
  `http` loopback redirects.
- **A child branch gets its parent's trusted domains and OAuth clients** (the same
  client ids), so an environment's per-revision branch needs no setup of its own.
- `oauth-client create` requires `--redirect-uris` and `--resources` ("Missing
  required argument: resources"), and a list flag with no values is a usage error
  that prints the verb's help. `update`'s lists replace the stored ones and need at
  least one value. `NeonCli` and `FakeNeon` refuse an empty list (and an update
  that changes nothing) with `NeonError::InvalidRequest` before running anything;
  `OAuthClientUpdate` leaves out a field that is `None`.
- A new branch lists `google` as a sign-in provider of type `shared` (Neon's own
  OAuth app).

### Tokens (#509)

A user signed up by e-mail (not verified) authorized a confidential client with two
`resource`s through `/oauth2/authorize` (PKCE), and the code was exchanged at
`/oauth2/token`:

- **A confidential client authenticates with HTTP Basic only.** The `client_secret`
  in the form body (`client_secret_post`, Envoy's `oauth2` filter's default) is
  refused: "client registered for client_secret_basic cannot use client_secret_post".
- `--skip-consent` sends the browser straight back to the redirect URI with the code
  (and `iss`), without the consent page.
- **The access token is a JWT for every requested resource**: `typ: at+jwt`, `alg:
  EdDSA`, a `kid` from the branch's JWKS, `iss` equal to the branch's `base_url`, and
  `aud` an array of each `resource` plus the issuer's `/oauth2/userinfo`. It lasts an
  hour (`expires_in: 3600`), and a refresh keeps the audiences.
- **Its claims identify the user by `sub` only**: `sub`, `aud`, `client_id`, `azp`,
  `scope`, `sid`, `iss`, `iat`, `exp`, `jti`. No `email` or `name`, even with the
  `email` and `profile` scopes; the ID token has none either.

These shape the `neon-auth` identity provider, the gateway's sign-in for an
environment on Neon ([hosting.md](hosting.md#identity-on-neon)): HTTP Basic at the
token endpoint, every function's resource in one token, and `Remote-User` from
`sub`.

## What a branch supplies to an environment

The planner (#281) reads every Neon coordinate from a variable:

| Variable | From |
|---|---|
| `PGHOST`, `PGUSER`, `PGPASSWORD` | `connection-string --extended` (for `hosted-postgres` with vendor `neon`) |
| `NEON_S3_ENDPOINT`, `NEON_S3_REGION` | `neon api /projects/<p>/branches/<b>/storage` |
| `NEON_S3_ACCESS_KEY_ID`, `NEON_S3_SECRET_ACCESS_KEY` | a credential minted on the branch (`token_id`, `s3_secret_access_key`) |
| `<SLUG>_FUNCTION_URL` | `functions list` on the branch (`invocation_url` of the function with that slug) |
| `NEON_AI_GATEWAY_BASE_URL` | `neon api /projects/<p>/branches/<b>/ai_gateway` (`base_url`, when `enabled`) |
| `NEON_AI_GATEWAY_TOKEN` | a credential minted on the branch with scope `ai_gateway:invoke` (its `api_token`, `nt_live_…`, which doesn't expire) |
| `NEON_AUTH_BASE_URL`, `NEON_AUTH_JWKS_URL` | `neon-auth status` on the branch (`base_url`, the tokens' issuer, and `jwks_url`), when the plan signs users in with Neon Auth |

`Plan::neon_requirements()` lists the databases, buckets and functions (by
slug) one plan needs, plus these variables, so binding a branch can check it
before anything starts. `unity-catalog-rs` deploys as `unitycatalog`, `olai-pdp`
as `authz`, `headwaters` as `headwaters`. A function's entry also carries the
environment it is deployed with and the names of the secrets its deployment must
set: the release manifest's, when the environment pins a luminescent-lakehouse
release and has its manifest ([hosting.md](hosting.md#today)), else the module's
own. A store-backed environment keeps the manifest with each revision
([multi-env.md](multi-env.md)), so `trestle up --neon-branch` plans with the same
list as `env render`.
`ai_gateway` is set when a module requires `NEON_AI_GATEWAY_TOKEN` (MLflow's
`neon` upstream).
When the plan reads `NEON_AUTH_BASE_URL` or `NEON_AUTH_JWKS_URL`, binding checks
that Neon Auth is on and fails with `NeonError::NoNeonAuth` otherwise. It never
enables or configures Neon Auth: the branch's release deploy does.

The AI Gateway variables come from the branch, not from `neon env pull`, which
pulls them only for a `neon.ts` that declares `aiGateway`. Enabling the gateway is
a branch setting that needs a paid plan and prepaid AI Gateway credits, and
trestle never changes it. Checked 2026-11-17 on an enabled branch: its Anthropic
route (`/anthropic/v1/messages`) accepts the token as `x-api-key` (what MLflow's
anthropic provider sends) or as a bearer; it serves Responses at `/openai/v1` and
chat completions only at `/v1`.

## Running `neon` from the desktop app

- Homebrew links `neon` and `neonctl` into `/opt/homebrew/bin` (Apple silicon)
  or `/usr/local/bin` (Intel). A Finder-launched app inherits launchd's PATH
  (`/usr/bin:/bin:/usr/sbin:/sbin`), which has neither.
- The `neon` script runs Node by absolute path
  (`#!/opt/homebrew/opt/node/bin/node`), so the app only needs to find `neon`
  itself, not Node.
- The app should therefore look for an explicit setting first, then
  `/opt/homebrew/bin`, `/usr/local/bin`, `~/.npm-global/bin` and the user's login
  shell (`$SHELL -lc 'command -v neon'`), and fall back to `neonctl`.
  `locate_neon` does this (`NeonCli::new()` runs the CLI it finds), after
  `$NEON_CLI`.
- Authentication lives in `~/.config/neon` (`--config-dir`) and is shared with the
  terminal. `NEON_API_KEY` or `--api-key` work without a browser login, for CI.
