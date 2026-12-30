//! Shared utilities for the olai-codegen crate
//!
//! This module contains common functions used across different parts of the code generation
//! pipeline to reduce duplication and improve maintainability.
use convert_case::{Case, Casing};

/// Extract the last dot-separated segment of a fully-qualified protobuf type name.
///
/// For example, `".example.catalog.v1.Catalog"` returns `"Catalog"`.
/// If the name contains no dots, the original string is returned unchanged.
pub fn extract_simple_type_name(name: &str) -> String {
    last_segment(name).to_string()
}

/// The last dot-separated segment of `name` (all of `name` when it has no dot).
pub(crate) fn last_segment(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

/// Derive the **emitted** type name for a (possibly nested) protobuf type from its fully-qualified
/// name, disambiguating nested types by their parent message.
///
/// Package and version segments are lowercase; type segments are PascalCase. This joins the trailing
/// run of type segments (everything from the first PascalCase segment onward), so a top-level type is
/// unchanged while a nested type is prefixed by its enclosing message(s):
///
/// - `".pkg.v1.Catalog"` → `"Catalog"`
/// - `".pkg.v1.GenerateTemporaryTableCredentialsRequest.Operation"` →
///   `"GenerateTemporaryTableCredentialsRequestOperation"`
///
/// This keeps emitted names collision-free when the same nested name (e.g. `Operation`) appears in
/// multiple messages, and must be used consistently for both type *definitions* and *references*.
pub fn extract_qualified_type_name(name: &str) -> String {
    let segments: Vec<&str> = name.split('.').filter(|s| !s.is_empty()).collect();
    // A type segment starts with an ASCII uppercase letter (PascalCase); package/version segments
    // do not. Find the first such segment and join from there to the end.
    let start = segments
        .iter()
        .position(|s| s.starts_with(|c: char| c.is_ascii_uppercase()));
    match start {
        Some(i) => segments[i..].concat(),
        // No PascalCase segment (shouldn't happen for a real type) — fall back to the last segment.
        None => extract_simple_type_name(name),
    }
}

/// `name` with the leading `.` that the [`CodeGenMetadata`](crate::parsing::CodeGenMetadata)
/// tables are keyed by (field types carry it without).
pub(crate) fn metadata_key(name: &str) -> String {
    if name.starts_with('.') {
        name.to_string()
    } else {
        format!(".{name}")
    }
}

/// String manipulation utilities
pub mod strings {
    use super::*;

    /// A field name as buffa's `idiomatic_field_names` writes it: the boundaries of
    /// [`snake_field`], but an acronym before a lowercase letter loses its last capital to the
    /// next word (`podIPs` → `pod_i_ps`), as heck and prost have it.
    pub fn idiomatic_field(name: &str) -> String {
        let chars: Vec<char> = name.chars().collect();
        let mut out = String::with_capacity(name.len() + 4);
        // The last letter of the current word; digits are transparent, `_` starts a new word.
        let mut last_cased: Option<char> = None;
        for (i, &c) in chars.iter().enumerate() {
            if c == '_' {
                last_cased = None;
                out.push('_');
                continue;
            }
            if c.is_uppercase() && i > 0 {
                let boundary = match last_cased {
                    Some(p) if p.is_lowercase() => true,
                    Some(p) if p.is_uppercase() => {
                        chars.get(i + 1).is_some_and(|next| next.is_lowercase())
                    }
                    _ => false,
                };
                if boundary {
                    out.push('_');
                }
            }
            out.extend(c.to_lowercase());
            if c.is_lowercase() || c.is_uppercase() {
                last_cased = Some(c);
            }
        }
        out
    }

    /// A proto field name in snake case: `errorIfMissing` → `error_if_missing`, `volumeID` →
    /// `volume_id`, `podIPs` → `pod_ips`. A name without capitals is returned as it is.
    pub fn snake_field(name: &str) -> String {
        let chars: Vec<char> = name.chars().collect();
        let mut out = String::with_capacity(name.len() + 4);
        for (i, &ch) in chars.iter().enumerate() {
            if !ch.is_ascii_uppercase() {
                out.push(ch);
                continue;
            }
            let prev = i.checked_sub(1).map(|p| chars[p]);
            let next = chars.get(i + 1).copied();
            let after_word = prev.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit());
            // The last capital of an acronym starts the next word (`HTTPServer`), unless only a
            // plural `s` follows (`podIPs`).
            let plural = next == Some('s')
                && chars
                    .get(i + 2)
                    .is_none_or(|c| !c.is_ascii_lowercase() && !c.is_ascii_digit());
            let ends_acronym = prev.is_some_and(|p| p.is_ascii_uppercase())
                && next.is_some_and(|n| n.is_ascii_lowercase())
                && !plural;
            if (after_word || ends_acronym) && !out.ends_with('_') {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        }
        out
    }

    /// The proto3 JSON name of a proto field name: `storage_root` → `storageRoot`.
    pub fn lower_camel(name: &str) -> String {
        let mut out = String::with_capacity(name.len());
        let mut upper_next = false;
        for ch in name.chars() {
            if ch == '_' {
                upper_next = true;
            } else if upper_next {
                out.push(ch.to_ascii_uppercase());
                upper_next = false;
            } else {
                out.push(ch);
            }
        }
        out
    }

    /// Convert service name to handler trait name
    /// e.g., "CatalogsService" -> "CatalogHandler", "TagPoliciesService" -> "TagPolicyHandler"
    pub fn service_to_handler_name(service_name: &str) -> String {
        if let Some(base) = service_name.strip_suffix("Service") {
            format!("{}Handler", singularize(base))
        } else {
            format!("{service_name}Handler")
        }
    }

    /// Naive singularization of a PascalCase plural noun.
    ///
    /// Handles the common `-ies -> -y` rule (e.g. `TagPolicies` -> `TagPolicy`) before
    /// falling back to trimming a trailing `s` (e.g. `Catalogs` -> `Catalog`).
    fn singularize(word: &str) -> String {
        if let Some(stem) = word.strip_suffix("ies") {
            format!("{stem}y")
        } else {
            word.trim_end_matches('s').to_string()
        }
    }

    /// Convert operation ID to handler method name
    /// e.g., "ListCatalogs" -> "list_catalogs"
    pub fn operation_to_method_name(operation_id: &str) -> String {
        operation_id.to_case(Case::Snake)
    }

    /// Extract base path from service name
    /// e.g., "CatalogsService" -> "catalogs"
    pub fn service_to_base_path(service_name: &str) -> String {
        if let Some(base) = service_name.strip_suffix("Service") {
            base.to_case(Case::Snake)
        } else {
            service_name.to_case(Case::Snake)
        }
    }
}

/// The argument of a generated function that takes the value of a proto field: the field name in
/// snake case (`errorIfMissing` → `error_if_missing`).
pub(crate) fn arg_ident(name: &str) -> proc_macro2::Ident {
    field_ident(&strings::snake_field(name))
}

/// The builder setter of a proto field: `with_<field in snake case>`.
pub(crate) fn setter_ident(name: &str) -> proc_macro2::Ident {
    quote::format_ident!("with_{}", strings::snake_field(name))
}

thread_local! {
    /// Whether the models name their fields in snake case; see [`IdiomaticFieldNames`].
    static IDIOMATIC_FIELD_NAMES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// For as long as it lives, [`field_ident`] names a model field as buffa's
/// `idiomatic_field_names` does (`errorIfMissing` → `error_if_missing`): the setting of one
/// generation run, on the thread that runs it.
pub(crate) struct IdiomaticFieldNames(bool);

impl IdiomaticFieldNames {
    pub(crate) fn scope(enabled: bool) -> Self {
        Self(IDIOMATIC_FIELD_NAMES.replace(enabled))
    }
}

impl Drop for IdiomaticFieldNames {
    fn drop(&mut self) {
        IDIOMATIC_FIELD_NAMES.set(self.0);
    }
}

/// The Rust identifier of a proto field, as buffa and prost name it: raw (`r#type`) for a keyword,
/// and suffixed with `_` (`self_`) for the path keywords that can't be raw identifiers. In snake
/// case inside an [`IdiomaticFieldNames`] scope.
pub(crate) fn field_ident(name: &str) -> proc_macro2::Ident {
    let idiomatic = (IDIOMATIC_FIELD_NAMES.get()).then(|| strings::idiomatic_field(name));
    let name = idiomatic.as_deref().unwrap_or(name);
    if matches!(name, "self" | "Self" | "super" | "crate") {
        return proc_macro2::Ident::new(&format!("{name}_"), proc_macro2::Span::call_site());
    }
    const KEYWORDS: &[&str] = &[
        "abstract", "as", "async", "await", "become", "box", "break", "const", "continue", "do",
        "dyn", "else", "enum", "extern", "false", "final", "fn", "for", "gen", "if", "impl", "in",
        "let", "loop", "macro", "match", "mod", "move", "mut", "override", "priv", "pub", "ref",
        "return", "static", "struct", "trait", "true", "try", "type", "typeof", "unsafe",
        "unsized", "use", "virtual", "where", "while", "yield",
    ];
    if KEYWORDS.contains(&name) {
        proc_macro2::Ident::new_raw(name, proc_macro2::Span::call_site())
    } else {
        proc_macro2::Ident::new(name, proc_macro2::Span::call_site())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod string_tests {
        use super::*;

        #[test]
        fn snake_field_splits_words_and_keeps_acronyms_whole() {
            for (name, snake) in [
                ("errorIfMissing", "error_if_missing"),
                ("volumeID", "volume_id"),
                ("podIPs", "pod_ips"),
                ("HTTPServer", "http_server"),
                ("setHostnameAsFQDN", "set_hostname_as_fqdn"),
                ("from_message_id", "from_message_id"),
                ("v1beta1", "v1beta1"),
            ] {
                assert_eq!(strings::snake_field(name), snake, "{name}");
            }
        }

        #[test]
        fn field_ident_is_snake_case_in_an_idiomatic_scope() {
            for (name, idiomatic) in [
                ("errorIfMissing", "error_if_missing"),
                ("volumeID", "volume_id"),
                ("podIPs", "pod_i_ps"),
                ("from_message_id", "from_message_id"),
                ("type", "r#type"),
            ] {
                let scope = IdiomaticFieldNames::scope(true);
                assert_eq!(field_ident(name).to_string(), idiomatic, "{name}");
                drop(scope);
            }
            assert_eq!(field_ident("errorIfMissing").to_string(), "errorIfMissing");
        }

        #[test]
        fn test_service_to_handler_name() {
            assert_eq!(
                strings::service_to_handler_name("CatalogsService"),
                "CatalogHandler"
            );
            assert_eq!(
                strings::service_to_handler_name("RecipientsService"),
                "RecipientHandler"
            );
            assert_eq!(
                strings::service_to_handler_name("SchemasService"),
                "SchemaHandler"
            );
            assert_eq!(
                strings::service_to_handler_name("TagPoliciesService"),
                "TagPolicyHandler"
            );
        }

        #[test]
        fn test_operation_to_method_name() {
            assert_eq!(
                strings::operation_to_method_name("ListCatalogs"),
                "list_catalogs"
            );
            assert_eq!(
                strings::operation_to_method_name("CreateCatalog"),
                "create_catalog"
            );
            assert_eq!(
                strings::operation_to_method_name("GetCatalog"),
                "get_catalog"
            );
        }

        #[test]
        fn test_service_to_base_path() {
            assert_eq!(strings::service_to_base_path("CatalogsService"), "catalogs");
            assert_eq!(
                strings::service_to_base_path("RecipientsService"),
                "recipients"
            );
        }
    }

    mod qualified_type_name {
        use super::*;

        #[test]
        fn top_level_type_is_unchanged() {
            assert_eq!(
                extract_qualified_type_name(".unitycatalog.catalog.v1.Catalog"),
                "Catalog"
            );
            assert_eq!(extract_qualified_type_name(".pkg.v1.UpdateX"), "UpdateX");
        }

        #[test]
        fn nested_type_is_prefixed_by_parent() {
            assert_eq!(
                extract_qualified_type_name(
                    ".unitycatalog.temporary_credentials.v1.GenerateTemporaryTableCredentialsRequest.Operation"
                ),
                "GenerateTemporaryTableCredentialsRequestOperation"
            );
        }

        #[test]
        fn distinct_parents_yield_distinct_names() {
            let a = extract_qualified_type_name(".pkg.v1.GenerateTableCredsRequest.Operation");
            let b = extract_qualified_type_name(".pkg.v1.GenerateVolumeCredsRequest.Operation");
            assert_ne!(a, b);
        }

        #[test]
        fn no_leading_dot_or_package() {
            // A bare PascalCase name is returned as-is.
            assert_eq!(extract_qualified_type_name("Catalog"), "Catalog");
        }
    }
}
