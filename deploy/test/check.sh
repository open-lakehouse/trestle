#!/bin/sh
# What two runs of the deploy action against the stub `neon` and the fixture
# release must have done: the release's step ran on each, over the branch's
# connection string; `neon deploy` ran on each; and the second changed nothing
# on Neon (the trusted domain and the function's OAuth resource were set once).
set -eu
calls="${NEON_STUB_DIR:?}/calls.log"
steps="${STEP_LOG:?}"
fail() { echo "check: $*" >&2; echo "--- neon calls" >&2; cat "$calls" >&2; echo "--- steps" >&2; cat "$steps" >&2; exit 1; }
[ "$(grep -c '^hello DATABASE_URL=set$' "$steps")" = 2 ] || fail "the migrate step didn't run once per deploy"
[ "$(grep -c '^deploy ' "$calls")" = 2 ] || fail "neon deploy didn't run once per deploy"
[ "$(grep -c '^neon-auth domain add ' "$calls")" = 1 ] || fail "the second deploy changed Neon Auth"
[ "$(grep -c '^neon-auth config oauth-server update --resources https://hello.example.com ' "$calls")" = 1 ] || fail "the function's OAuth resource wasn't set once"
! grep -q '^branches create' "$calls" || fail "main exists; no branch is created"
echo "check: ok"
