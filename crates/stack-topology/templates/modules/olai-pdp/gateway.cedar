// The gateway's checks over Envoy ext_authz (the `GATEWAY` caller), in the request-level
// `Gateway` namespace (the image's /usr/share/pdp/gateway/Gateway.cedarschema). Written once by
// `trestle env render`, then yours to edit.
//
// It allows every request the gateway signed in. That's a placeholder so the stack works out of
// the box: replace it with your rules (the image's reference policies, gateway.cedar beside the
// schema, grant what `authz.grants` holds). A request with no identity is denied before any
// policy runs. Only `Gateway` actions are listed, so no other namespace is opened.
@id("placeholder-allow-gateway")
permit (
  principal,
  action in [
    Gateway::Action::"GET",
    Gateway::Action::"HEAD",
    Gateway::Action::"POST",
    Gateway::Action::"PUT",
    Gateway::Action::"PATCH",
    Gateway::Action::"DELETE",
    Gateway::Action::"OPTIONS"
  ],
  resource
);
