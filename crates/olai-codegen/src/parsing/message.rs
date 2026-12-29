use std::collections::{BTreeMap, HashMap};

use convert_case::{Case, Casing};
use prost::Message as _;
use protobuf::Message;
use protobuf::descriptor::field_descriptor_proto::{Label, Type};
use protobuf::descriptor::{DescriptorProto, FieldDescriptorProto, MessageOptions, SourceCodeInfo};

use super::{CodeGenMetadata, MessageField, MessageInfo, OneofVariant, extract_documentation};
use crate::google::api::{FieldBehavior, ResourceDescriptor, ResourceReference};
use crate::parsing::types::{BaseType, UnifiedType};
use crate::utils::last_segment;
use crate::{Error, Result};

/// Process a protobuf message definition
pub(super) fn process_message(
    message: &DescriptorProto,
    codegen_metadata: &mut CodeGenMetadata,
    type_prefix: &str,
    source_code_info: Option<&SourceCodeInfo>,
    path_prefix: &[i32],
    proto2: bool,
) -> Result<()> {
    let message_name = message.name();
    // An empty prefix (no package) yields `.<message>`.
    let full_type_name = format!("{type_prefix}.{message_name}");

    // Pre-collect which nested messages are map entries so we can detect map fields
    // without relying on naming heuristics. Protobuf marks map entry messages with
    // `option map_entry = true` in their MessageOptions.
    let map_entries = collect_map_entries(message, &full_type_name);

    let mut fields = Vec::new();
    // Keyed by `oneof_index`, so the synthetic oneof fields come out in declaration order.
    let mut oneof_fields: BTreeMap<i32, (String, Vec<OneofVariant>)> = BTreeMap::new();

    // First pass: collect regular fields and identify oneof groups
    for (field_index, field) in message.field.iter().enumerate() {
        // Get documentation for this field
        let field_path = [path_prefix, &[2, field_index as i32]].concat();
        let documentation = extract_documentation(source_code_info, &field_path);

        // Check if this field belongs to a oneof group.
        // Skip proto3_optional fields - they're not true oneofs
        if field.has_oneof_index()
            && !field.proto3_optional()
            && let Some(oneof_desc) = message.oneof_decl.get(field.oneof_index() as usize)
        {
            let field_name = field.name().to_string();

            // Build a UnifiedType for the variant's inner value.
            let field_type = if field.has_type_name() {
                let clean_type = field.type_name().trim_start_matches('.');
                let base = if field.type_() == Type::TYPE_ENUM {
                    BaseType::Enum(clean_type.to_string())
                } else {
                    BaseType::Message(clean_type.to_string())
                };
                UnifiedType {
                    base_type: base,
                    is_optional: false,
                    is_repeated: false,
                }
            } else {
                let base = match field.type_() {
                    Type::TYPE_STRING => BaseType::String,
                    Type::TYPE_INT32 | Type::TYPE_SINT32 | Type::TYPE_SFIXED32 => BaseType::Int32,
                    Type::TYPE_INT64 | Type::TYPE_SINT64 | Type::TYPE_SFIXED64 => BaseType::Int64,
                    Type::TYPE_UINT32 | Type::TYPE_FIXED32 => BaseType::UInt32,
                    Type::TYPE_UINT64 | Type::TYPE_FIXED64 => BaseType::UInt64,
                    Type::TYPE_BOOL => BaseType::Bool,
                    Type::TYPE_DOUBLE => BaseType::Float64,
                    Type::TYPE_FLOAT => BaseType::Float32,
                    Type::TYPE_BYTES => BaseType::Bytes,
                    _ => BaseType::String,
                };
                UnifiedType {
                    base_type: base,
                    is_optional: false,
                    is_repeated: false,
                }
            };

            let variant = OneofVariant {
                variant_name: field_name.to_case(Case::Pascal),
                field_name,
                field_type,
                documentation,
            };

            let oneof_name = format!("{}.{}", full_type_name, oneof_desc.name());
            oneof_fields
                .entry(field.oneof_index())
                .or_insert_with(|| (oneof_name, Vec::new()))
                .1
                .push(variant);
            continue;
        }

        // Add regular field (including proto3_optional fields)
        let unified_type = parse_field_to_unified_type(field, &map_entries, proto2);

        // Extract field behavior annotations
        let field_behavior = extract_field_behavior_option(field)?;

        // Extract debug_redact option (marks sensitive fields)
        let is_sensitive = extract_debug_redact(field);

        // Extract resource_reference annotation (ext 1055)
        let resource_reference = extract_resource_reference(field)?;

        // protoc fills in `json_name` for every field; only an explicit one has a source location
        // (field 10 of the field descriptor).
        let json_name_path = [field_path.as_slice(), &[10]].concat();
        let json_name = source_code_info
            .is_some_and(|info| info.location.iter().any(|l| l.path == json_name_path))
            .then(|| field.json_name().to_string());

        let field_info = MessageField {
            name: field.name().to_string(),
            json_name,
            response_header: string_option(field, super::TRESTLE_RESPONSE_HEADER_EXTENSION),
            request_header: string_option(field, super::TRESTLE_REQUEST_HEADER_EXTENSION),
            emit_unpopulated: bool_option(field, super::TRESTLE_EMIT_UNPOPULATED_EXTENSION),
            raw_body: bool_option(field, super::TRESTLE_RAW_BODY_EXTENSION),
            unified_type,
            documentation,
            field_behavior,
            oneof_variants: None,
            is_sensitive,
            resource_reference,
        };
        fields.push(field_info);
    }

    // Second pass: create single fields for each oneof group
    for (oneof_name, variants) in oneof_fields.into_values() {
        // Create a single field representing the oneof enum.
        // The enum type name follows the pattern: message_name::OneofName
        let oneof_field_name = last_segment(&oneof_name).to_string();
        let enum_type_name = format!(
            "{}::{}",
            message_name.to_case(Case::Snake),
            oneof_field_name.to_case(Case::Pascal)
        );

        let oneof_field = MessageField {
            name: oneof_field_name.clone(),
            json_name: None,
            response_header: None,
            request_header: None,
            emit_unpopulated: false,
            raw_body: false,
            unified_type: UnifiedType {
                base_type: BaseType::OneOf(enum_type_name.clone()),
                is_optional: true, // oneof fields are always Option<enum>
                is_repeated: false,
            },
            oneof_variants: Some(variants),
            documentation: None,
            field_behavior: vec![],
            is_sensitive: false,
            resource_reference: None,
        };

        fields.push(oneof_field);
    }

    // Extract message-level options (like google.api.resource)
    let resource_descriptor = extract_message_resource_option(message)?;
    // Extract message-level documentation
    let documentation = extract_documentation(source_code_info, path_prefix);

    // Store message information
    let message_info = MessageInfo {
        name: full_type_name.clone(),
        fields,
        resource_descriptor,
        documentation,
    };
    codegen_metadata
        .messages
        .insert(full_type_name.clone(), message_info);

    // Process nested messages. Skip synthetic map-entry messages (`option
    // map_entry = true`): they are an implementation detail of `map<K, V>`
    // fields (already resolved inline as `BaseType::Map`), not real types a
    // consumer can name — registering them pollutes `messages` with types like
    // `Catalog.PropertiesEntry` that have no addressable Rust path.
    for (nested_index, nested_message) in message.nested_type.iter().enumerate() {
        if is_map_entry(nested_message) {
            continue;
        }
        let nested_path = [path_prefix, &[3, nested_index as i32]].concat();
        process_message(
            nested_message,
            codegen_metadata,
            &full_type_name,
            source_code_info,
            &nested_path,
            proto2,
        )?;
    }

    // Process nested enums (e.g. an `Operation` enum declared inside a request message). These are
    // registered under their fully-qualified `<Message>.<Enum>` key so fields referencing them
    // resolve — without this they'd be undefined in generated bindings/typings.
    // `enum_type` is field 4 in `DescriptorProto`.
    for (enum_index, nested_enum) in message.enum_type.iter().enumerate() {
        let nested_path = [path_prefix, &[4, enum_index as i32]].concat();
        super::enum_parser::process_enum(
            nested_enum,
            codegen_metadata,
            &full_type_name,
            source_code_info,
            &nested_path,
        )?;
    }

    Ok(())
}

/// Whether the `bool` field option with extension number `number` is set to `true`.
fn bool_option(field: &FieldDescriptorProto, number: u32) -> bool {
    field.options.as_ref().is_some_and(|options| {
        options.unknown_fields().iter().any(|(n, value)| {
            n == number && matches!(value, protobuf::UnknownValueRef::Varint(v) if v != 0)
        })
    })
}

/// The `string` field option with extension number `number`.
fn string_option(field: &FieldDescriptorProto, number: u32) -> Option<String> {
    let options = field.options.as_ref()?;
    options
        .unknown_fields()
        .iter()
        .find_map(|(n, value)| match value {
            protobuf::UnknownValueRef::LengthDelimited(bytes) if n == number => {
                String::from_utf8(bytes.to_vec()).ok()
            }
            _ => None,
        })
}

/// Extract google.api.field_behavior option from field-level options
///
/// This function extracts the `google.api.field_behavior` extension from protobuf field options.
/// The google.api.field_behavior extension is used to annotate fields with behavioral
/// information such as:
/// - REQUIRED: Field must be provided in requests
/// - OPTIONAL: Field is explicitly optional (for emphasis)
/// - OUTPUT_ONLY: Field is only included in responses
/// - INPUT_ONLY: Field is only included in requests
/// - IMMUTABLE: Field can only be set once during creation
/// - IDENTIFIER: Field is used as a unique identifier
/// - UNORDERED_LIST: Repeated field order is not guaranteed
/// - NON_EMPTY_DEFAULT: Field returns non-empty default if not set
///
/// # Returns
/// - `Ok(Vec<FieldBehavior>)` containing all field behaviors found
/// - `Err(...)` if there's an error parsing the extension data
fn extract_field_behavior_option(field: &FieldDescriptorProto) -> Result<Vec<FieldBehavior>> {
    let Some(options) = field.options.as_ref() else {
        return Ok(vec![]);
    };
    let unknown_fields = options.unknown_fields();

    // Look for the google.api.field_behavior extension
    let mut behaviors = Vec::new();

    for (field_number, field_value) in unknown_fields.iter() {
        if field_number == super::GOOGLE_API_FIELD_BEHAVIOR_EXTENSION {
            match field_value {
                protobuf::UnknownValueRef::Varint(value) => {
                    // Single varint value - this is the common case
                    if let Ok(behavior) = FieldBehavior::try_from(value as i32) {
                        behaviors.push(behavior);
                    }
                }
                protobuf::UnknownValueRef::LengthDelimited(bytes) => {
                    // Packed repeated field - multiple varints in one field.
                    //
                    // Propagate decode failures instead of silently `break`ing, which would
                    // truncate the packed list and drop later `field_behavior` annotations.
                    let mut cursor = std::io::Cursor::new(bytes);
                    while cursor.position() < bytes.len() as u64 {
                        let value = decode_varint(&mut cursor).map_err(|e| {
                            crate::Error::Build(format!(
                                "failed to decode packed google.api.field_behavior varint: {e}"
                            ))
                        })?;
                        if let Ok(behavior) = FieldBehavior::try_from(value as i32) {
                            behaviors.push(behavior);
                        }
                    }
                }
                _ => {
                    // Skip unsupported field types
                }
            }
        }
    }

    Ok(behaviors)
}

/// Field number for `debug_redact` in `google.protobuf.FieldOptions`.
///
/// See: <https://github.com/protocolbuffers/protobuf/blob/main/src/google/protobuf/descriptor.proto>
const DEBUG_REDACT_FIELD_NUMBER: u32 = 16;

/// Extract `debug_redact` option from field-level options.
///
/// The `debug_redact` option (field number 16 on `google.protobuf.FieldOptions`)
/// marks fields containing sensitive data. Since the `protobuf` crate v3.x does not
/// expose it as a named field, we read it from `unknown_fields()` as a varint — the
/// same mechanism used for `google.api.field_behavior`.
///
/// See: <https://protobuf.dev/news/2024-12-04/>
fn extract_debug_redact(field: &FieldDescriptorProto) -> bool {
    let Some(options) = field.options.as_ref() else {
        return false;
    };
    for (field_number, field_value) in options.unknown_fields().iter() {
        if field_number == DEBUG_REDACT_FIELD_NUMBER
            && let protobuf::UnknownValueRef::Varint(v) = field_value
        {
            return v != 0;
        }
    }
    false
}

/// Extract `google.api.resource_reference` option from field-level options.
///
/// Extension field 1055 on `google.protobuf.FieldOptions`.
///
/// - `child_type` non-empty: this field identifies a parent container for the named resource.
/// - `r#type` non-empty: this field directly identifies a resource of that type.
fn extract_resource_reference(field: &FieldDescriptorProto) -> Result<Option<ResourceReference>> {
    let Some(options) = field.options.as_ref() else {
        return Ok(None);
    };
    for (field_number, field_value) in options.unknown_fields().iter() {
        if field_number == super::GOOGLE_API_RESOURCE_REFERENCE_EXTENSION {
            let data = match field_value {
                protobuf::UnknownValueRef::LengthDelimited(bytes) => bytes,
                _ => continue,
            };
            match ResourceReference::decode(data) {
                Ok(rr) => {
                    // Only return Some if at least one of the fields is non-empty
                    if rr.r#type.is_empty() && rr.child_type.is_empty() {
                        return Ok(None);
                    }
                    return Ok(Some(rr));
                }
                Err(e) => {
                    return Err(Error::InvalidAnnotation {
                        object: field.name().to_string(),
                        message: format!("Failed to parse google.api.resource_reference: {e}"),
                    });
                }
            }
        }
    }
    Ok(None)
}

/// Decode a varint from the given cursor
fn decode_varint(cursor: &mut std::io::Cursor<&[u8]>) -> Result<u64, std::io::Error> {
    let mut result = 0u64;
    let mut shift = 0;

    loop {
        if cursor.position() >= cursor.get_ref().len() as u64 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "Unexpected end of data while reading varint",
            ));
        }

        let byte = cursor.get_ref()[cursor.position() as usize];
        cursor.set_position(cursor.position() + 1);

        result |= ((byte & 0x7F) as u64) << shift;

        if (byte & 0x80) == 0 {
            break;
        }

        shift += 7;
        if shift >= 64 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Varint too long",
            ));
        }
    }

    Ok(result)
}

/// Extract google.api.resource option from message-level options
///
/// This function extracts the `google.api.resource` extension from protobuf message options.
/// The google.api.resource extension is used to annotate messages that represent resources
/// in REST APIs, providing information such as:
/// - Resource type (e.g., "example.io/Catalog")
/// - URL patterns for the resource (e.g., "catalogs/{catalog}")
/// - Name field for the resource
///
/// This information is essential for generating REST API client libraries and documentation
/// that conform to Google's API Resource Model.
///
/// # Returns
/// - `Ok(Some(ResourceDescriptor))` if the extension is found and parsed successfully
/// - `Ok(None)` if no google.api.resource extension is present
/// - `Err(...)` if there's an error parsing the extension data
fn extract_message_resource_option(
    message: &DescriptorProto,
) -> Result<Option<ResourceDescriptor>> {
    let Some(options) = message.options.as_ref() else {
        return Ok(None);
    };
    let unknown_fields = options.unknown_fields();

    // Look for the google.api.resource extension
    for (field_number, field_value) in unknown_fields.iter() {
        if field_number == super::GOOGLE_API_RESOURCE_EXTENSION {
            let data = match field_value {
                protobuf::UnknownValueRef::LengthDelimited(bytes) => bytes,
                _ => {
                    tracing::warn!("Skipping non-length-delimited google.api.resource field");
                    continue;
                }
            };

            // Parse ResourceDescriptor from extension data
            match ResourceDescriptor::decode(data) {
                Ok(resource_descriptor) => {
                    return Ok(Some(resource_descriptor));
                }
                Err(e) => {
                    return Err(Error::InvalidAnnotation {
                        object: message.name().to_string(),
                        message: format!("Failed to parse google.api.resource: {e}"),
                    });
                }
            }
        }
    }

    Ok(None)
}

/// Whether `message` is a synthetic `map<K, V>` entry (`option map_entry = true`).
fn is_map_entry(message: &DescriptorProto) -> bool {
    message
        .options
        .as_ref()
        .is_some_and(|opts: &MessageOptions| opts.map_entry())
}

/// Collect nested messages that have `option map_entry = true`.
///
/// Returns a map from the fully-qualified type name of the map entry message
/// to a (key_type, value_type) pair extracted from its `key` / `value` fields.
fn collect_map_entries(
    message: &DescriptorProto,
    parent_full_name: &str,
) -> HashMap<String, (BaseType, BaseType)> {
    let mut entries = HashMap::new();

    for nested in message.nested_type.iter().filter(|m| is_map_entry(m)) {
        let entry_name = format!("{}.{}", parent_full_name, nested.name());

        let key_type = nested
            .field
            .iter()
            .find(|f| f.number() == 1)
            .map(proto_field_to_base_type)
            .unwrap_or(BaseType::String);

        let value_type = nested
            .field
            .iter()
            .find(|f| f.number() == 2)
            .map(proto_field_to_base_type)
            .unwrap_or(BaseType::String);

        entries.insert(entry_name, (key_type, value_type));
    }

    entries
}

/// Convert a proto field descriptor to a `BaseType` (map fields are resolved by the caller).
fn proto_field_to_base_type(field: &FieldDescriptorProto) -> BaseType {
    match field.type_() {
        Type::TYPE_STRING => BaseType::String,
        Type::TYPE_INT32 | Type::TYPE_SINT32 | Type::TYPE_SFIXED32 => BaseType::Int32,
        Type::TYPE_INT64 | Type::TYPE_SINT64 | Type::TYPE_SFIXED64 => BaseType::Int64,
        Type::TYPE_UINT32 | Type::TYPE_FIXED32 => BaseType::UInt32,
        Type::TYPE_UINT64 | Type::TYPE_FIXED64 => BaseType::UInt64,
        Type::TYPE_BOOL => BaseType::Bool,
        Type::TYPE_DOUBLE => BaseType::Float64,
        Type::TYPE_FLOAT => BaseType::Float32,
        Type::TYPE_BYTES => BaseType::Bytes,
        Type::TYPE_MESSAGE => {
            let type_name = field.type_name().trim_start_matches('.');
            BaseType::Message(type_name.to_string())
        }
        Type::TYPE_ENUM => {
            let type_name = field.type_name().trim_start_matches('.');
            BaseType::Enum(type_name.to_string())
        }
        _ => BaseType::String,
    }
}

/// Parse a protobuf field directly to UnifiedType.
///
/// `map_entries` provides the set of nested message type names that are
/// protobuf map entries (i.e. `option map_entry = true`), along with their
/// resolved key/value base types.
fn parse_field_to_unified_type(
    field: &FieldDescriptorProto,
    map_entries: &HashMap<String, (BaseType, BaseType)>,
    proto2: bool,
) -> UnifiedType {
    let map_entry = (field.type_() == Type::TYPE_MESSAGE)
        .then(|| map_entries.get(field.type_name()))
        .flatten();
    let base_type = match map_entry {
        Some((key_bt, val_bt)) => {
            UnifiedType::map(
                UnifiedType {
                    base_type: key_bt.clone(),
                    is_optional: false,
                    is_repeated: false,
                },
                UnifiedType {
                    base_type: val_bt.clone(),
                    is_optional: false,
                    is_repeated: false,
                },
            )
            .base_type
        }
        None => proto_field_to_base_type(field),
    };

    // Map types are encoded as repeated fields in proto, but we handle them as maps.
    let is_repeated =
        field.label() == Label::LABEL_REPEATED && !matches!(base_type, BaseType::Map(_, _));
    // Explicit presence, which the model plugins store as an `Option`: a proto3 `optional`
    // field, or a proto2 `optional` scalar or enum.
    let proto2_optional = proto2 && !matches!(field.type_(), Type::TYPE_MESSAGE | Type::TYPE_GROUP);
    let is_optional =
        field.label() == Label::LABEL_OPTIONAL && (field.proto3_optional() || proto2_optional);

    UnifiedType {
        base_type,
        is_optional,
        is_repeated,
    }
}

#[cfg(test)]
mod tests {
    use protobuf::descriptor::{DescriptorProto, FieldDescriptorProto};

    use super::*;

    #[test]
    fn proto2_optional_scalar_has_presence() {
        let field = |ty, label, proto3_optional| {
            let mut field = FieldDescriptorProto::new();
            field.set_type(ty);
            field.set_label(label);
            if proto3_optional {
                field.set_proto3_optional(true);
            }
            field
        };
        let optional = |field: &FieldDescriptorProto, proto2| {
            parse_field_to_unified_type(field, &HashMap::new(), proto2).is_optional
        };
        let scalar = field(Type::TYPE_STRING, Label::LABEL_OPTIONAL, false);
        assert!(optional(&scalar, true));
        // An implicit-presence proto3 field has the same label.
        assert!(!optional(&scalar, false));
        assert!(optional(
            &field(Type::TYPE_STRING, Label::LABEL_OPTIONAL, true),
            false
        ));
        // A message has presence either way, and is not an `Option` of the builders.
        assert!(!optional(
            &field(Type::TYPE_MESSAGE, Label::LABEL_OPTIONAL, false),
            true
        ));
        assert!(!optional(
            &field(Type::TYPE_STRING, Label::LABEL_REPEATED, false),
            true
        ));
    }

    #[test]
    fn integer_fields_keep_their_width_and_sign() {
        let base_type = |ty| {
            let mut field = FieldDescriptorProto::new();
            field.set_type(ty);
            proto_field_to_base_type(&field)
        };
        assert!(matches!(base_type(Type::TYPE_UINT32), BaseType::UInt32));
        assert!(matches!(base_type(Type::TYPE_FIXED32), BaseType::UInt32));
        assert!(matches!(base_type(Type::TYPE_UINT64), BaseType::UInt64));
        assert!(matches!(base_type(Type::TYPE_FIXED64), BaseType::UInt64));
        assert!(matches!(base_type(Type::TYPE_SINT32), BaseType::Int32));
        assert!(matches!(base_type(Type::TYPE_SFIXED64), BaseType::Int64));
    }

    #[test]
    fn test_extract_message_resource_option_no_options() {
        let mut message = DescriptorProto::new();
        message.set_name("TestMessage".to_string());
        // No options set

        let result = extract_message_resource_option(&message).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_extract_field_behavior_option_no_options() {
        let field = FieldDescriptorProto::new();
        let result = extract_field_behavior_option(&field).unwrap();
        assert!(result.is_empty());
    }

    /// 1.4 — a truncated packed `field_behavior` varint must propagate an error rather than
    /// silently `break`ing and dropping annotations.
    #[test]
    fn test_truncated_packed_field_behavior_varint_propagates_error() {
        use protobuf::descriptor::FieldOptions;

        let mut field = FieldDescriptorProto::new();
        let mut options = FieldOptions::new();
        // A length-delimited payload of `[0x80]`: a varint whose continuation bit is set but
        // which has no following byte — i.e. a truncated varint.
        options
            .special_fields
            .mut_unknown_fields()
            .add_length_delimited(
                super::super::GOOGLE_API_FIELD_BEHAVIOR_EXTENSION,
                vec![0x80],
            );
        field.options = protobuf::MessageField::some(options);

        let result = extract_field_behavior_option(&field);
        assert!(
            result.is_err(),
            "truncated packed varint should propagate an error, got {result:?}"
        );
    }

    /// Sanity: a well-formed packed `field_behavior` payload still decodes.
    #[test]
    fn test_well_formed_packed_field_behavior_varint_decodes() {
        use protobuf::descriptor::FieldOptions;

        let mut field = FieldDescriptorProto::new();
        let mut options = FieldOptions::new();
        // Packed varints: REQUIRED (2) and OUTPUT_ONLY (3) as single-byte varints.
        options
            .special_fields
            .mut_unknown_fields()
            .add_length_delimited(
                super::super::GOOGLE_API_FIELD_BEHAVIOR_EXTENSION,
                vec![2, 3],
            );
        field.options = protobuf::MessageField::some(options);

        let behaviors = extract_field_behavior_option(&field).expect("well-formed payload decodes");
        assert!(behaviors.contains(&FieldBehavior::Required));
        assert!(behaviors.contains(&FieldBehavior::OutputOnly));
    }

    #[test]
    fn test_extract_field_behavior_option_function_exists() {
        // Test that the function can be called and handles empty field
        let field = FieldDescriptorProto::new();
        let result = extract_field_behavior_option(&field);
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn test_message_info_stores_resource_descriptor() {
        // Test that MessageInfo properly stores the resource descriptor
        let resource_descriptor = crate::google::api::ResourceDescriptor {
            r#type: "example.io/Schema".to_string(),
            pattern: vec!["catalogs/{catalog}/schemas/{schema}".to_string()],
            name_field: "name".to_string(),
            ..Default::default()
        };

        let message_info = MessageInfo {
            name: ".example.catalog.v1.Schema".to_string(),
            fields: vec![],
            resource_descriptor: Some(resource_descriptor.clone()),
            documentation: None,
        };

        assert!(message_info.resource_descriptor.is_some());
        let stored = message_info.resource_descriptor.unwrap();
        assert_eq!(stored.r#type, "example.io/Schema");
        assert_eq!(stored.pattern, vec!["catalogs/{catalog}/schemas/{schema}"]);
    }

    #[test]
    fn test_extract_message_documentation() {
        // Create mock source code info with message documentation
        let mut sci = SourceCodeInfo::new();
        let mut location = protobuf::descriptor::source_code_info::Location::new();
        location.path = vec![4, 0]; // Message at index 0
        location.set_leading_comments("This is a test message for documentation.".to_string());
        sci.location.push(location);

        let message_path = vec![4, 0];
        let result = extract_documentation(Some(&sci), &message_path);

        assert!(result.is_some());
        assert_eq!(result.unwrap(), "This is a test message for documentation.");
    }
}
