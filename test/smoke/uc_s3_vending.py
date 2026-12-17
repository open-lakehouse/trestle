# /// script
# requires-python = ">=3.11"
# dependencies = ["unitycatalog-client==0.6.0", "obstore==0.11.1"]
# ///
"""Check that Unity Catalog vends working, path-scoped S3 credentials from RustFS.

Runs against a rendered stack with unity-catalog + rustfs (e.g. the `lakehouse`
scenario), or + minio-aistor (the `aistor` scenario, with `AISTOR_LICENSE` set),
which vends from AIStor's own STS the same way. By default RustFS is an S3-compatible store: UC vends sessions from its
own STS along with the store's one endpoint (`s3.<env>.localhost:<port>`), which
this host-side client uses as vended. With `emulate_aws = true`, UC reaches the
emulated AWS STS/S3 hostnames through the gateway's TLS listener, and this client
reaches RustFS at `AWS_ENDPOINT_URL` on the gateway's dedicated listener.

    just env-render lakehouse && just env-up lakehouse
    just env-smoke-s3
"""

import asyncio
import json
import os
import urllib.request

import obstore
from obstore.exceptions import PermissionDeniedError
from obstore.store import S3Store, from_url
from unitycatalog.client import (
    ApiClient,
    CatalogsApi,
    Configuration,
    CreateCatalog,
    CreateSchema,
    CreateVolumeRequestContent,
    GenerateTemporaryVolumeCredential,
    SchemasApi,
    TemporaryCredentialsApi,
    VolumeOperation,
    VolumesApi,
    VolumeType,
)
from unitycatalog.client.exceptions import NotFoundException

# `unity` is the bucket the unity-catalog module provisions.
BUCKET = "s3://unity"
LOCATION = f"{BUCKET}/smoke/policies"


def base_url() -> str:
    return os.environ.get("UC_BASE_URL", "http://localhost:9080/api/2.1/unity-catalog")


async def vend(
    api: ApiClient, volume_id: str, op: VolumeOperation
) -> tuple[S3Store, S3Store]:
    """Stores for the vended URL and, with the same credentials, the bucket root."""
    # Raw, not through the client: it predates UC 0.8's `external_location_settings`.
    del api
    request = urllib.request.Request(
        base_url() + "/temporary-volume-credentials",
        method="POST",
        data=json.dumps({"volume_id": volume_id, "operation": op.value}).encode(),
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(request) as response:
        creds = json.load(response)
    aws = creds.get("aws_temp_credentials")
    assert aws and aws.get("session_token"), creds
    keys = {
        "access_key_id": aws["access_key_id"],
        "secret_access_key": aws["secret_access_key"],
        "session_token": aws["session_token"],
        "region": "us-east-1",
    }
    # An S3-compatible store: use the endpoint UC vends, path-style, as any client must.
    # Otherwise the store answers the AWS hostnames, and the endpoint comes from
    # `AWS_ENDPOINT_URL` / `AWS_ALLOW_HTTP`.
    compatible = (creds.get("external_location_settings") or {}).get("s3_compatible")
    extra: dict = {}
    if compatible:
        keys |= {
            "endpoint": compatible["endpoint"],
            "virtual_hosted_style_request": not compatible.get("path_style_access", False),
        }
        extra["client_options"] = {"allow_http": compatible["endpoint"].startswith("http://")}
    store = from_url(creds["url"], **keys, **extra)
    root = from_url(BUCKET, **keys, **extra)
    assert isinstance(store, S3Store) and isinstance(root, S3Store)
    return store, root


async def main() -> None:
    config = Configuration(host=base_url())
    async with ApiClient(config) as api:
        try:
            await CatalogsApi(api).delete_catalog(name="smoke", force=True)
        except NotFoundException:
            pass
        await CatalogsApi(api).create_catalog(CreateCatalog(name="smoke"))
        await SchemasApi(api).create_schema(
            CreateSchema(name="knowledge", catalog_name="smoke")
        )
        volume = await VolumesApi(api).create_volume(
            CreateVolumeRequestContent(
                catalog_name="smoke",
                schema_name="knowledge",
                name="policies",
                volume_type=VolumeType.EXTERNAL,
                storage_location=LOCATION,
            )
        )

        writer, writer_root = await vend(
            api, volume.volume_id, VolumeOperation.WRITE_VOLUME
        )
        obstore.put(writer, "returns.md", b"Items can be returned within 30 days.\n")

        reader, _ = await vend(api, volume.volume_id, VolumeOperation.READ_VOLUME)
        listed = [m["path"] for m in obstore.list(reader).collect()]
        assert listed == ["returns.md"], listed
        body = bytes(obstore.get(reader, "returns.md").bytes())
        assert body == b"Items can be returned within 30 days.\n", body

        try:
            obstore.put(reader, "returns.md", b"overwrite")
        except PermissionDeniedError:
            pass
        else:
            raise AssertionError("READ_VOLUME credentials were allowed to write")

        # Write credentials, a key outside the volume: the session policy must deny it.
        try:
            obstore.put(writer_root, "smoke/other.md", b"x")
        except PermissionDeniedError:
            pass
        else:
            raise AssertionError("vended credentials escaped the volume prefix")

        await CatalogsApi(api).delete_catalog(name="smoke", force=True)
    print("UC S3 credential vending smoke: OK")


if __name__ == "__main__":
    asyncio.run(main())
