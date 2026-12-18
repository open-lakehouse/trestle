# Unity Catalog authorization policy: evaluated by OPA for every privilege check a Unity
# Catalog server asks about (`POST /v1/data/uc/authz`). Written next to `compose.yaml` on first
# render and never overwritten: this file is yours to edit. Delete it and re-render to restore
# the default.
#
# It allows everything. That's a placeholder so the catalog works out of the box: replace it
# with your rules before anyone else can reach the catalog. The server reads only
# `result.allow`. Each check asks whether one principal holds one privilege on one securable:
#
#   {"principal": {"id": "…", "email": "alice@example.com", "external_id": "…"},
#    "privilege": "SELECT",
#    "resource": {"id": "…", "type": "TABLE", "name": "orders",
#                 "parents": [{"type": "SCHEMA", "name": "reports", …},
#                             {"type": "CATALOG", "name": "analytics", …}]}}
#
# Check your changes with `opa test policies/`.
package uc.authz

import rego.v1

default allow := true
