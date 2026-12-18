// Unity Catalog's privilege checks over OPA's decision API (`POST /v1/data/uc/authz`), in the
// privilege-level `UnityCatalogOpa` namespace (the image's
// /usr/share/pdp/unitycatalog-opa/UnityCatalogOpa.cedarschema). Written once by
// `trestle env render`, then yours to edit.
//
// It allows every privilege check. That's a placeholder so the catalog works out of the box:
// replace it with your rules before anyone else can reach the catalog. The image's reference
// policies (unitycatalog-opa.cedar beside the schema), which grant what `authz.grants` holds,
// apply too; delete this file to decide with them alone. Only `UnityCatalogOpa` actions are
// listed, so mangrove's `UnityCatalog` namespace stays deny-by-default.
@id("placeholder-allow-unity-catalog")
permit (
  principal,
  action in [
    UnityCatalogOpa::Action::"OWNER",
    UnityCatalogOpa::Action::"CREATE_CATALOG",
    UnityCatalogOpa::Action::"USE_CATALOG",
    UnityCatalogOpa::Action::"CREATE_SCHEMA",
    UnityCatalogOpa::Action::"USE_SCHEMA",
    UnityCatalogOpa::Action::"CREATE_TABLE",
    UnityCatalogOpa::Action::"SELECT",
    UnityCatalogOpa::Action::"MODIFY",
    UnityCatalogOpa::Action::"CREATE_FUNCTION",
    UnityCatalogOpa::Action::"EXECUTE",
    UnityCatalogOpa::Action::"CREATE_VOLUME",
    UnityCatalogOpa::Action::"READ_VOLUME",
    UnityCatalogOpa::Action::"WRITE_VOLUME",
    UnityCatalogOpa::Action::"CREATE_MODEL",
    UnityCatalogOpa::Action::"CREATE_MODEL_VERSION",
    UnityCatalogOpa::Action::"CREATE_EXTERNAL_LOCATION",
    UnityCatalogOpa::Action::"READ_FILES",
    UnityCatalogOpa::Action::"WRITE_FILES",
    UnityCatalogOpa::Action::"CREATE_EXTERNAL_TABLE",
    UnityCatalogOpa::Action::"CREATE_EXTERNAL_VOLUME",
    UnityCatalogOpa::Action::"CREATE_MANAGED_STORAGE",
    UnityCatalogOpa::Action::"CREATE_STORAGE_CREDENTIAL",
    UnityCatalogOpa::Action::"BROWSE",
    UnityCatalogOpa::Action::"MANAGE",
    UnityCatalogOpa::Action::"READ_METADATA",
    UnityCatalogOpa::Action::"ALL_PRIVILEGES"
  ],
  resource
);
