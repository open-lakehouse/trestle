// Policies for the olai policy decision point, beside breakwater's built-in `Lakehouse`
// schema and baseline policies. Written once by `trestle env render`, then yours to edit.
//
// A caller asks only about its own Cedar namespace (`PDP_CALLERS`): Unity Catalog asks about
// `UnityCatalog::Action::"…"`. Add that namespace's schema (`*.cedarschema`, e.g. mangrove's
// `policy::CEDAR_SCHEMA_FRAGMENTS`) and its policies next to this file; until then every
// Unity Catalog request is denied. The server validates everything strictly at start.
