# Environment `uc-pdp-authelia` — gateway https://uc-pdp-authelia.localhost:9080

## Gateway routes

| Listener | Prefix | Service (cluster) | Upstream | Rewrite |
| --- | --- | --- | --- | --- |
| shared :9080 | `/api/2.1/unity-catalog` | `unitycatalog` | unitycatalog:8080 | — |
| shared :9080 | `/unity-catalog` | `unitycatalog` | unitycatalog:8080 | — |
| dedicated :9100 | `/` | `rustfs` | rustfs:9000 | — |

## Services

| Module | Service | Role | Placement | Endpoints |
| --- | --- | --- | --- | --- |
| `authelia` | `authelia` | `auth` | container `authelia` | http:9091 |
| `envoy` | `envoy` | `gateway` | container `envoy` | http:10000 |
| `olai-pdp` | `olai-pdp` | `policy` | container `olai-pdp` | http:8080, opa:8181, grpc:9191 |
| `postgres` | `db` | `relational_db` | container `db` | sql:5432 |
| `rustfs` | `rustfs` | `object_store` | container `rustfs` | s3:9000 |
| `unity-catalog-oss` | `unitycatalog` | `data_catalog` | container `unitycatalog` | rest:8080, rest_alias:8080 |
