//! Type conversion utilities for code generation
//!
//! This module provides utilities for converting between protobuf types and Rust types
//! during code generation.

use convert_case::{Case, Casing};
use proc_macro2::TokenStream;
use quote::quote;

use crate::codegen::Runtime;
use crate::utils::{extract_simple_type_name, last_segment};

/// Context for rendering types in different situations
#[derive(Debug, Clone, Copy)]
pub enum RenderContext {
    /// A constructor (new method) in Rust
    Constructor,
    /// when extracting from a request inside implementations of FromRequest or FromRequestParts
    /// (path params: renders enum as i32 for direct axum::extract::Path deserialization)
    Extractor,
    /// when building the QueryParams serde struct for query string deserialization
    /// (renders enum as its actual Rust type so serde can deserialize from string variant names)
    QueryExtractor,
    /// Regular parameter type
    Parameter,
    /// Return type
    ReturnType,
    /// Field type in a struct
    FieldType,
    /// Builder method parameter
    BuilderMethod,
    /// Python parameter type (Rust FFI signatures for PyO3 bindings)
    PythonParameter,
    /// NAPI parameter type (Rust NAPI function signatures for Node.js bindings)
    NapiParameter,
}

/// Convert a unified type to a Rust type string.
///
/// The `runtime` only selects the crate of the free-form JSON types ([`JsonType::rust_path`]).
/// Otherwise the type is runtime-independent: under both prost and buffa, generated
/// builder/constructor params and the query-deserialization struct use the bare enum type `E`
/// (serde deserializes the variant-name string into it), and the runtime-specific wrapping
/// (`as i32` / `EnumValue::Known`) is applied by [`field_assignment`].
pub fn unified_to_rust(
    unified_type: &UnifiedType,
    context: RenderContext,
    runtime: Runtime,
) -> String {
    let base_type_str = match &unified_type.base_type {
        BaseType::String => {
            // A repeated string stays a plain `Vec<String>`.
            if matches!(context, RenderContext::Constructor)
                && !unified_type.is_optional
                && !unified_type.is_repeated
            {
                "impl Into<String>".to_string()
            } else {
                "String".to_string()
            }
        }
        BaseType::Int32 => "i32".to_string(),
        BaseType::Int64 => "i64".to_string(),
        BaseType::UInt32 => "u32".to_string(),
        BaseType::UInt64 => "u64".to_string(),
        BaseType::Bool => "bool".to_string(),
        BaseType::Float64 => "f64".to_string(),
        BaseType::Float32 => "f32".to_string(),
        BaseType::Bytes => "Vec<u8>".to_string(),
        BaseType::Unit => "()".to_string(),
        BaseType::Message(name) => match JsonType::of(name) {
            Some(json) => json.rust_path(runtime).to_string(),
            None => message_rust_path(name),
        },
        BaseType::Enum(name) => {
            if matches!(
                context,
                RenderContext::Extractor | RenderContext::NapiParameter
            ) {
                "i32".to_string()
            } else {
                convert_protobuf_enum_to_rust_type(name)
            }
        }
        BaseType::OneOf(name) => extract_simple_type_name(name),
        BaseType::Map(key_type, value_type) => {
            if matches!(context, RenderContext::Constructor) && !unified_type.is_optional {
                let value = match value_type.base_type {
                    BaseType::String => "impl Into<String>".to_string(),
                    _ => unified_to_rust(value_type, RenderContext::Parameter, runtime),
                };
                format!("impl IntoIterator<Item = (impl Into<String>, {value})>")
            } else {
                let key_str = unified_to_rust(key_type, context, runtime);
                let value_str = unified_to_rust(value_type, context, runtime);
                format!("HashMap<{key_str}, {value_str}>")
            }
        }
    };

    let mut result = base_type_str;

    // In builder methods we require the inner type only.
    if unified_type.is_repeated && !matches!(context, RenderContext::BuilderMethod) {
        result = format!("Vec<{result}>");
    }

    if should_wrap_in_option(context, unified_type) {
        result = format!("Option<{result}>");
    }

    result
}

/// Return `true` when the Rust representation of `ty` in `ctx` should be wrapped in `Option<T>`.
///
/// Two independent conditions trigger wrapping:
///
/// 1. **Optional field outside a builder method** — builder methods use `impl Into<Option<T>>`
///    for their parameter type and leave the inner `Option<T>` implicit, so wrapping is skipped
///    in that context.
///
/// 2. **FFI boundaries (Python / NAPI) with maps or repeated fields** — at FFI boundaries we
///    distinguish "field absent" from "field is an empty collection" by wrapping maps and
///    repeated fields in `Option<T>`, even when the field is not marked optional in proto.
fn should_wrap_in_option(ctx: RenderContext, ty: &UnifiedType) -> bool {
    let is_optional_non_builder = ty.is_optional && !matches!(ctx, RenderContext::BuilderMethod);
    let is_ffi = matches!(
        ctx,
        RenderContext::PythonParameter | RenderContext::NapiParameter
    );
    // At FFI boundaries, collections (maps, repeated) are wrapped in `Option` so callers can
    // distinguish "absent" from "empty". Message/oneof optionality is carried by `ty.is_optional`
    // (set during analysis from the field's `REQUIRED` behavior), so a required message body
    // renders as a bare `T` required param while an optional one renders as `Option<T>`.
    let is_ffi_collection =
        is_ffi && (matches!(ty.base_type, BaseType::Map(_, _)) || ty.is_repeated);
    is_optional_non_builder || is_ffi_collection
}

/// Generate field assignment code.
///
/// Wraps a constructor/builder parameter so it can be stored into the request struct field.
/// `runtime` selects the ABI of the protobuf library the generated code consumes:
///
/// - [`Runtime::Prost`]: open enums are `i32` (`#field as i32`); singular message/oneof
///   fields are `Option<Box<T>>` (`Some(#field)`).
/// - [`Runtime::Buffa`]: open enums are `EnumValue<E>` (`buffa::EnumValue::Known(#field)`);
///   singular message/oneof fields are `MessageField<T>` (`buffa::MessageField::some(#field)`).
pub fn field_assignment(
    unified_type: &UnifiedType,
    field_ident: &proc_macro2::Ident,
    ctx: &RenderContext,
    runtime: Runtime,
) -> TokenStream {
    if matches!(ctx, RenderContext::BuilderMethod) {
        return flexible_optional_field_assignment(unified_type, field_ident, runtime);
    }
    match &unified_type.base_type {
        // A single string is an `impl Into<String>`; a repeated one is already `Vec<String>`.
        BaseType::String if !unified_type.is_optional && !unified_type.is_repeated => {
            quote! { #field_ident.into() }
        }
        BaseType::Enum(_) => match runtime {
            Runtime::Prost if unified_type.is_repeated => {
                quote! { #field_ident.into_iter().map(|v| v as i32).collect() }
            }
            Runtime::Prost => quote! { #field_ident as i32 },
            Runtime::Buffa if unified_type.is_repeated => {
                quote! { #field_ident.into_iter().map(buffa::EnumValue::Known).collect() }
            }
            Runtime::Buffa => quote! { buffa::EnumValue::Known(#field_ident) },
        },
        // Only string map values go through `.into()`; others already have the field's type.
        BaseType::Map(_, value)
            if matches!(ctx, RenderContext::Constructor)
                && !matches!(value.base_type, BaseType::String) =>
        {
            quote! { #field_ident.into_iter().map(|(k, v)| (k.into(), v)).collect() }
        }
        BaseType::Map(_, _) => quote! {
            #field_ident.into_iter().map(|(k, v)| (k.into(), v.into())).collect()
        },
        // Singular message/oneof fields wrap the bare `T` constructor param into the request
        // struct's optional-message representation. (Repeated messages are `Vec<T>`, not
        // optional, so they fall through unchanged.) Oneof fields are `Option<Oneof>` under both
        // runtimes, so they always take the `Some(..)` form regardless of `runtime`.
        BaseType::OneOf(_) if !unified_type.is_repeated => {
            quote! { Some(#field_ident) }
        }
        BaseType::Message(_) if !unified_type.is_repeated => match runtime {
            // prost: `Option<Box<T>>`
            Runtime::Prost => quote! { Some(#field_ident) },
            // buffa: `MessageField<T>`
            Runtime::Buffa => quote! { buffa::MessageField::some(#field_ident) },
        },
        _ => quote! { #field_ident },
    }
}

/// Convert a unified type to a Rust NAPI parameter type string.
///
/// NAPI requires concrete types (no `impl Into<>`). Optional fields
/// become `Option<T>`, maps become `Option<HashMap<K, V>>`.
pub fn unified_to_napi(unified_type: &UnifiedType) -> String {
    let base_type_str = match &unified_type.base_type {
        BaseType::String => "String".to_string(),
        BaseType::Int32 => "i32".to_string(),
        BaseType::Int64 => "i64".to_string(),
        BaseType::UInt32 => "u32".to_string(),
        BaseType::UInt64 => "u64".to_string(),
        BaseType::Bool => "bool".to_string(),
        BaseType::Float64 => "f64".to_string(),
        BaseType::Float32 => "f32".to_string(),
        BaseType::Bytes => "Vec<u8>".to_string(),
        BaseType::Unit => "()".to_string(),
        BaseType::Message(name) => extract_simple_type_name(name),
        BaseType::Enum(name) => convert_protobuf_enum_to_rust_type(name),
        BaseType::OneOf(name) => extract_simple_type_name(name),
        BaseType::Map(key_type, value_type) => {
            let key_str = unified_to_napi(key_type);
            let value_str = unified_to_napi(value_type);
            format!("HashMap<{key_str}, {value_str}>")
        }
    };

    let mut result = base_type_str;

    if unified_type.is_repeated {
        result = format!("Vec<{result}>");
    }

    if unified_type.is_optional
        || matches!(unified_type.base_type, BaseType::Map(_, _))
        || unified_type.is_repeated
    {
        result = format!("Option<{result}>");
    }

    result
}

/// Convert a unified type to a TypeScript type annotation string.
///
/// Enums are mapped to `number` since they cross the NAPI boundary as `i32`.
pub fn unified_to_typescript(unified_type: &UnifiedType) -> String {
    let base_type_str = match &unified_type.base_type {
        BaseType::String => "string".to_string(),
        BaseType::Int32 | BaseType::Int64 | BaseType::UInt32 | BaseType::UInt64 => {
            "number".to_string()
        }
        BaseType::Bool => "boolean".to_string(),
        BaseType::Float64 | BaseType::Float32 => "number".to_string(),
        BaseType::Bytes => "Uint8Array".to_string(),
        BaseType::Unit => "void".to_string(),
        BaseType::Message(name) => extract_simple_type_name(name),
        BaseType::Enum(_) => "number".to_string(),
        BaseType::OneOf(name) => extract_simple_type_name(name),
        BaseType::Map(key_type, value_type) => {
            let key_str = unified_to_typescript(key_type);
            let value_str = unified_to_typescript(value_type);
            format!("Record<{key_str}, {value_str}>")
        }
    };

    let mut result = base_type_str;

    if unified_type.is_repeated {
        result = format!("{result}[]");
    }

    if unified_type.is_optional {
        result = format!("{result} | undefined");
    }

    result
}

fn flexible_optional_field_assignment(
    unified_type: &UnifiedType,
    field_ident: &proc_macro2::Ident,
    runtime: Runtime,
) -> TokenStream {
    if unified_type.is_optional {
        match (&unified_type.base_type, runtime) {
            (BaseType::Enum(_), Runtime::Prost) => quote! { #field_ident.into().map(|e| e as i32) },
            (BaseType::Enum(_), Runtime::Buffa) => {
                quote! { #field_ident.into().map(buffa::EnumValue::Known) }
            }
            // buffa stores singular message/oneof fields as `MessageField<T>`. The
            // setter arg is `impl Into<Option<T>>`, so resolve to `Option<T>` first
            // (annotating the intermediate disambiguates the chained `.into()`), then
            // convert via `MessageField: From<Option<T>>`.
            (BaseType::Message(_) | BaseType::OneOf(_), Runtime::Buffa) => quote! {
                {
                    let #field_ident: ::core::option::Option<_> = #field_ident.into();
                    buffa::MessageField::from(#field_ident)
                }
            },
            _ => quote! { #field_ident.into() },
        }
    } else {
        match (&unified_type.base_type, runtime) {
            (
                BaseType::String
                | BaseType::Int32
                | BaseType::Int64
                | BaseType::UInt32
                | BaseType::UInt64
                | BaseType::Bool
                | BaseType::Float64
                | BaseType::Float32,
                _,
            ) => quote! { #field_ident.into() },
            (BaseType::Enum(_), Runtime::Prost) => quote! { #field_ident as i32 },
            (BaseType::Enum(_), Runtime::Buffa) => quote! { buffa::EnumValue::Known(#field_ident) },
            // Message, OneOf, and Map types are always handled by their own
            // dedicated branches in `builder_with_impl` and never reach this path.
            _ => quote! { #field_ident },
        }
    }
}

/// Convert protobuf enum type to Rust type
///
/// # FIXME: Fragile heuristic for nested vs package-level enums
///
/// This function guesses whether an enum is nested inside a message (e.g.
/// `example.Catalog.Status`) or defined at package level (e.g.
/// `example.catalog.v1.CatalogType`) by inspecting the casing of the last
/// path segment before the enum name.  The special-case for `"V1"` and the
/// all-lowercase check are workarounds for common proto package naming
/// conventions, not a principled solution.
///
/// The correct fix (Phase 3): accept a `package_prefix: &str` parameter so
/// callers can strip the known package prefix and always identify the boundary
/// between package segments and message/enum names deterministically.
pub(crate) fn convert_protobuf_enum_to_rust_type(enum_name: &str) -> String {
    let enum_name = enum_name.trim_start_matches('.');
    let Some((parent_part, enum_simple_name)) = enum_name.rsplit_once('.') else {
        return convert_enum_name_to_rust(enum_name);
    };
    let enum_rust_name = convert_enum_name_to_rust(enum_simple_name);

    // A nested enum's parent is a PascalCase message name; a package-level enum's is a package
    // segment like `v1`.
    let parent = last_segment(parent_part);
    let is_nested = parent.starts_with(char::is_uppercase)
        && parent != "V1"
        && !parent.chars().all(|c| c.is_lowercase() || c.is_numeric());
    if is_nested {
        // The parent message becomes its snake_case module.
        format!("{}::{enum_rust_name}", parent.to_case(Case::Snake))
    } else {
        enum_rust_name
    }
}

/// The Rust path of a message, relative to the module of its package: a nested message sits in
/// the snake_case module of each message around it (`pkg.v1.Outer.Inner` → `outer::Inner`).
///
/// Type segments are PascalCase and package segments are not, as in
/// [`extract_qualified_type_name`](crate::utils::extract_qualified_type_name).
pub(crate) fn message_rust_path(name: &str) -> String {
    let segments: Vec<&str> = name.split('.').filter(|s| !s.is_empty()).collect();
    let start = segments
        .iter()
        .position(|s| s.starts_with(|c: char| c.is_ascii_uppercase()));
    match start.and_then(|start| segments[start..].split_last()) {
        Some((message, parents)) => parents
            .iter()
            .map(|parent| parent.to_case(Case::Snake))
            .chain([message.to_string()])
            .collect::<Vec<_>>()
            .join("::"),
        None => extract_simple_type_name(name),
    }
}

/// Convert enum name from proto format to Rust format
fn convert_enum_name_to_rust(enum_name: &str) -> String {
    // Convert from proto naming to Rust naming if needed
    if enum_name.contains('_') && enum_name.chars().all(|c| c.is_uppercase() || c == '_') {
        enum_name.to_case(Case::Pascal)
    } else {
        enum_name.to_string()
    }
}

/// A language-neutral description of a protobuf field's type.
///
/// `UnifiedType` is the bridge between parsing and generation: a proto field's type and
/// cardinality are normalized into this single shape once, then each language backend renders it
/// with its own function ([`unified_to_rust`], [`unified_to_napi`], [`unified_to_typescript`]). The [`base_type`](Self::base_type) carries
/// the underlying category while [`is_optional`](Self::is_optional) and
/// [`is_repeated`](Self::is_repeated) describe the cardinality wrapping applied around it.
#[derive(Debug, Clone)]
pub struct UnifiedType {
    /// The underlying type category.
    pub base_type: BaseType,
    /// Whether this type is optional (`Option<T>` in Rust).
    pub is_optional: bool,
    /// Whether this type is repeated (`Vec<T>` in Rust).
    pub is_repeated: bool,
}

/// A free-form JSON type of `google/protobuf/struct.proto`: the runtime's well-known type in
/// Rust, a plain object in Python.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonType {
    /// `google.protobuf.Value`: any JSON value.
    Value,
    /// `google.protobuf.Struct`: a JSON object.
    Struct,
    /// `google.protobuf.ListValue`: a JSON array.
    ListValue,
}

impl JsonType {
    /// The JSON type of the proto message `name`, if it is one.
    pub fn of(name: &str) -> Option<Self> {
        match name.trim_start_matches('.') {
            "google.protobuf.Value" => Some(Self::Value),
            "google.protobuf.Struct" => Some(Self::Struct),
            "google.protobuf.ListValue" => Some(Self::ListValue),
            _ => None,
        }
    }

    /// The JSON type of a field type: the type itself, or the value type of a map.
    pub fn of_field(ty: &UnifiedType) -> Option<Self> {
        match &ty.base_type {
            BaseType::Message(name) => Self::of(name),
            BaseType::Map(_, value) => Self::of_field(value),
            _ => None,
        }
    }

    /// The path of the type in the `runtime`'s well-known-types crate.
    pub fn rust_path(self, runtime: Runtime) -> &'static str {
        match (runtime, self) {
            (Runtime::Buffa, Self::Value) => "::buffa_types::google::protobuf::Value",
            (Runtime::Buffa, Self::Struct) => "::buffa_types::google::protobuf::Struct",
            (Runtime::Buffa, Self::ListValue) => "::buffa_types::google::protobuf::ListValue",
            (Runtime::Prost, Self::Value) => "::prost_types::Value",
            (Runtime::Prost, Self::Struct) => "::prost_types::Struct",
            (Runtime::Prost, Self::ListValue) => "::prost_types::ListValue",
        }
    }

    /// The suffix of the type's conversion functions: `value`, `struct`, `list`.
    pub fn fn_suffix(self) -> &'static str {
        match self {
            Self::Value => "value",
            Self::Struct => "struct",
            Self::ListValue => "list",
        }
    }
}

/// The underlying category of a [`UnifiedType`], independent of optional/repeated wrapping.
///
/// Scalars map directly to a primitive in each target language; the named variants
/// ([`Message`](Self::Message), [`Enum`](Self::Enum), [`OneOf`](Self::OneOf)) carry the
/// fully-qualified protobuf type name, from which renderers take the final segment.
#[derive(Debug, Clone)]
pub enum BaseType {
    /// String type
    String,
    /// 32-bit integer
    Int32,
    /// 64-bit integer
    Int64,
    /// Unsigned 32-bit integer
    UInt32,
    /// Unsigned 64-bit integer
    UInt64,
    /// Boolean
    Bool,
    /// 64-bit float
    Float64,
    /// 32-bit float
    Float32,
    /// Byte array
    Bytes,
    /// Protobuf message type
    Message(String),
    /// Protobuf enum type
    Enum(String),
    /// Protobuf oneof type
    OneOf(String),
    /// Map type with key and value types
    Map(Box<UnifiedType>, Box<UnifiedType>),
    /// Unit/void type
    Unit,
}

impl UnifiedType {
    /// Extract a syn::Ident for the inner type name (last segment of a qualified name).
    pub fn type_ident(&self) -> syn::Ident {
        let name = match &self.base_type {
            BaseType::Message(n) | BaseType::Enum(n) | BaseType::OneOf(n) => last_segment(n),
            BaseType::String => "String",
            BaseType::Int32 => "i32",
            BaseType::Int64 => "i64",
            BaseType::UInt32 => "u32",
            BaseType::UInt64 => "u64",
            BaseType::Bool => "bool",
            BaseType::Float64 => "f64",
            BaseType::Float32 => "f32",
            BaseType::Bytes => "Bytes",
            BaseType::Unit => "()",
            BaseType::Map(_, _) => "HashMap",
        };
        quote::format_ident!("{}", name)
    }

    /// A singular `bytes` value: not repeated.
    pub fn is_singular_bytes(&self) -> bool {
        matches!(self.base_type, BaseType::Bytes) && !self.is_repeated
    }

    /// Create a simple string type
    pub fn string() -> Self {
        Self {
            base_type: BaseType::String,
            is_optional: false,
            is_repeated: false,
        }
    }

    /// Create an optional version of this type
    pub fn optional(mut self) -> Self {
        self.is_optional = true;
        self
    }

    /// Create a repeated version of this type
    pub fn repeated(mut self) -> Self {
        self.is_repeated = true;
        self
    }

    /// Create a map type
    pub fn map(key: UnifiedType, value: UnifiedType) -> Self {
        Self {
            base_type: BaseType::Map(Box::new(key), Box::new(value)),
            is_optional: false,
            is_repeated: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_message_sits_in_the_module_of_its_parents() {
        assert_eq!(message_rust_path("pkg.v1.Queue"), "Queue");
        assert_eq!(
            message_rust_path("pkg.Queue.Permissions"),
            "queue::Permissions"
        );
        assert_eq!(
            message_rust_path(".pkg.v1.JobSet.Item.Leaf"),
            "job_set::item::Leaf"
        );
    }

    #[test]
    fn unsigned_integers_render_as_unsigned() {
        let field = |base_type| UnifiedType {
            base_type,
            is_optional: false,
            is_repeated: false,
        };
        for (base_type, rust) in [(BaseType::UInt32, "u32"), (BaseType::UInt64, "u64")] {
            assert_eq!(
                unified_to_rust(
                    &field(base_type),
                    RenderContext::Constructor,
                    Runtime::Buffa
                ),
                rust
            );
        }
    }

    #[test]
    fn json_types_render_as_the_runtime_well_known_type() {
        let structs = UnifiedType::map(
            UnifiedType::string(),
            UnifiedType {
                base_type: BaseType::Message(".google.protobuf.Struct".to_string()),
                is_optional: false,
                is_repeated: false,
            },
        );
        assert_eq!(
            unified_to_rust(&structs, RenderContext::Parameter, Runtime::Prost),
            "HashMap<String, ::prost_types::Struct>"
        );
        assert_eq!(
            unified_to_rust(&structs, RenderContext::Parameter, Runtime::Buffa),
            "HashMap<String, ::buffa_types::google::protobuf::Struct>"
        );
    }
}
