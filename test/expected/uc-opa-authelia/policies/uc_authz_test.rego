# Tests for the Unity Catalog authorization policy: `opa test policies/`.
package uc.authz_test

import rego.v1

import data.uc.authz

test_the_placeholder_allows_every_check if {
	authz.allow with input as {
		"principal": {"id": "11111111-1111-1111-1111-111111111111", "email": "alice@example.com"},
		"privilege": "SELECT",
		"resource": {
			"id": "22222222-2222-2222-2222-222222222222",
			"type": "TABLE",
			"name": "orders",
			"parents": [
				{"id": "33333333-3333-3333-3333-333333333333", "type": "SCHEMA", "name": "reports"},
				{"id": "44444444-4444-4444-4444-444444444444", "type": "CATALOG", "name": "analytics"},
			],
		},
	}
}
