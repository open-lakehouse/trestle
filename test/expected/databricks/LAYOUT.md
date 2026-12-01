# Environment `databricks` — gateway http://localhost:9080

## Gateway routes

| Listener | Prefix | Service (cluster) | Upstream | Rewrite |
| --- | --- | --- | --- | --- |
| shared :9080 | `/api/2.0/mlflow` | `mlflow` | mlflow:5000 | /mlflow/api/2.0/mlflow |
| shared :9080 | `/api/3.0/mlflow` | `mlflow` | mlflow:5000 | /mlflow/api/3.0/mlflow |
| shared :9080 | `/api/4.0/mlflow` | `mlflow` | mlflow:5000 | /mlflow/api/4.0/mlflow |
| shared :9080 | `/api/2.0/otel` | `mlflow` | mlflow:5000 | /mlflow |
| shared :9080 | `/ai-gateway` | `mlflow` | mlflow:5000 | /mlflow/gateway |
| shared :9080 | `/mlflow` | `mlflow` | mlflow:5000 | — |
| dedicated :9100 | `/` | `rustfs` | rustfs:9000 | — |

## Services

| Module | Service | Role | Placement | Endpoints |
| --- | --- | --- | --- | --- |
| `databricks-unity-catalog` | `unitycatalog` | `data_catalog` | external `https://example.cloud.databricks.com` | rest:8080 |
| `envoy` | `envoy` | `gateway` | container `envoy` | http:10000 |
| `factory-server` | `factory-server` | `factory` | external `https://factory-server-0000.aws.databricksapps.com` | api:8000 |
| `lakebase` | `db` | `relational_db` | external `tcp://ep-example.database.example.cloud.databricks.com:5432` | sql:5432 |
| `mlflow` | `mlflow` | `experiment_tracking` | container `mlflow` | tracking:5000, tracking_v3:5000, tracking_v4:5000, otel:5000, ai_gateway:5000, ui:5000 |
| `rustfs` | `rustfs` | `object_store` | container `rustfs` | s3:9000 |

## Hosted resources

Provided outside the stack: README.md walks through creating the listed resources
and setting the secrets before the stack starts.

| Module | Vendor | Cloud | Reached at | Must exist | Secrets |
| --- | --- | --- | --- | --- | --- |
| `databricks-unity-catalog` | Databricks workspace | databricks | `https://example.cloud.databricks.com` | — | `DATABRICKS_HOST` |
| `factory-server` | Databricks App | databricks | `https://factory-server-0000.aws.databricksapps.com` | — | `FACTORY_SERVER_APP_URL` |
| `lakebase` | Lakebase | databricks | `tcp://ep-example.database.example.cloud.databricks.com:5432` | `factory`, `mlflow` | `LAKEBASE_HOST`, `LAKEBASE_PASSWORD`, `LAKEBASE_USER` |
