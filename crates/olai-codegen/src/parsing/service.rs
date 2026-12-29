use prost::Message as _;
use protobuf::Message;
use protobuf::descriptor::{MethodDescriptorProto, ServiceDescriptorProto, SourceCodeInfo};
use tracing::{debug, warn};

use super::{AuthzRule, CodeGenMetadata, MethodMetadata, ServiceInfo, extract_documentation};
use crate::gnostic::openapi::v3::Operation;
use crate::google::api::HttpRule;
use crate::parsing::http::{HttpPattern, extract_http_rule_pattern};
use crate::{Error, Result};

/// Process a protobuf service definition
pub(super) fn process_service(
    service: &ServiceDescriptorProto,
    package: &str,
    codegen_metadata: &mut CodeGenMetadata,
    source_code_info: Option<&SourceCodeInfo>,
    service_index: usize,
) -> Result<()> {
    let service_name = service.name();

    // Extract service-level documentation
    let service_path = vec![6, service_index as i32]; // Services are at path [6, service_index]
    let service_documentation = extract_documentation(source_code_info, &service_path);

    // Store service information
    let service_info = ServiceInfo {
        name: service_name.to_string(),
        package: package.to_string(),
        documentation: service_documentation,
        methods: Vec::new(),
    };
    codegen_metadata
        .services
        .insert(service_name.to_string(), service_info);

    // Process methods in the service
    for (method_index, method) in service.method.iter().enumerate() {
        process_method(
            method,
            package,
            service_name,
            codegen_metadata,
            source_code_info,
            service_index,
            method_index,
        )?;
    }

    Ok(())
}

/// Process a gRPC method definition and extract REST API metadata
fn process_method(
    method: &MethodDescriptorProto,
    package: &str,
    service_name: &str,
    codegen_metadata: &mut CodeGenMetadata,
    source_code_info: Option<&SourceCodeInfo>,
    service_index: usize,
    method_index: usize,
) -> Result<()> {
    let method_name = method.name();
    let input_type = method.input_type();
    let output_type = method.output_type();

    // Extract method-level documentation
    // Methods are at path [6, service_index, 2, method_index]
    let method_path = vec![6, service_index as i32, 2, method_index as i32];
    let method_documentation = extract_documentation(source_code_info, &method_path);

    let (operation, http_rule, authz) = extract_method_annotations(method, service_name)?;
    let http_rule_declared = http_rule.is_some();
    let http_rule = http_rule.unwrap_or_else(|| rpc_http_rule(package, service_name, method_name));

    // Pre-parse the HTTP URL pattern so analysis can use it directly.
    let http_pattern =
        extract_http_rule_pattern(&http_rule).unwrap_or_else(|| HttpPattern::parse(""));

    let method_metadata = MethodMetadata {
        service_name: service_name.to_string(),
        method_name: method_name.to_string(),
        input_type: input_type.to_string(),
        output_type: output_type.to_string(),
        operation,
        http_rule,
        http_rule_declared,
        http_pattern,
        documentation: method_documentation,
        server_streaming: method.server_streaming(),
        authz,
    };

    // Add to the service's methods
    if let Some(service_info) = codegen_metadata.services.get_mut(service_name) {
        service_info.methods.push(method_metadata);
    }

    Ok(())
}

/// The HTTP rule of an RPC that declares none: a `POST` of the whole request to the RPC's own
/// path, `/<package>.<Service>/<Method>`, as the RPC protocols send it.
fn rpc_http_rule(package: &str, service_name: &str, method_name: &str) -> HttpRule {
    let service = match package {
        "" => service_name.to_string(),
        package => format!("{package}.{service_name}"),
    };
    HttpRule {
        pattern: Some(crate::google::api::http_rule::Pattern::Post(format!(
            "/{service}/{method_name}"
        ))),
        body: "*".to_string(),
        ..Default::default()
    }
}

/// Extract the method-level annotations:
/// - HTTP method and path from the `google.api.http` extension, if the RPC declares one
/// - Operation ID from gnostic.openapi.v3.operation extension
fn extract_method_annotations(
    method: &MethodDescriptorProto,
    service_name: &str,
) -> Result<(Option<Operation>, Option<HttpRule>, Option<AuthzRule>)> {
    let Some(options) = method.options.as_ref() else {
        return Ok((None, None, None));
    };
    let unknown_fields = options.unknown_fields();

    let mut operation = None;
    let mut http_rule = None;
    let mut authz = None;

    // Process each extension field
    for (field_number, field_value) in unknown_fields.iter() {
        let data = match field_value {
            protobuf::UnknownValueRef::LengthDelimited(bytes) => bytes,
            _ => {
                debug!("Skipping non-length-delimited field {}", field_number);
                continue;
            }
        };

        match field_number {
            super::GOOGLE_API_HTTP_EXTENSION => {
                let rule = HttpRule::decode(data).map_err(|e| Error::InvalidAnnotation {
                    object: method.name().to_string(),
                    message: format!(
                        "Failed to parse HTTP rule for {service_name}.{}: {e}",
                        method.name()
                    ),
                })?;
                http_rule = Some(rule);
            }
            super::GNOSTIC_OPERATION_EXTENSION => match Operation::decode(data) {
                Ok(op) => operation = Some(op),
                Err(e) => warn!("Failed to parse gnostic operation: {}", e),
            },
            super::TRESTLE_AUTHZ_EXTENSION => {
                let rule = AuthzRule::decode(data).map_err(|e| Error::InvalidAnnotation {
                    object: method.name().to_string(),
                    message: format!(
                        "Failed to parse (olai.trestle.v1.authz) for {service_name}.{}: {e}",
                        method.name()
                    ),
                })?;
                authz = Some(rule);
            }
            _ => {
                debug!(
                    "Unknown extension field {} in {}.{}",
                    field_number,
                    service_name,
                    method.name()
                );
            }
        }
    }

    Ok((operation, http_rule, authz))
}

#[cfg(test)]
mod tests {
    use protobuf::descriptor::MethodOptions;

    use super::*;

    #[test]
    fn test_extract_service_documentation() {
        let mut sci = SourceCodeInfo::new();
        let mut location = protobuf::descriptor::source_code_info::Location::new();
        location.path = vec![6, 0];
        location.set_leading_comments("This is a test service for documentation.".to_string());
        sci.location.push(location);

        let result = extract_documentation(Some(&sci), &[6, 0]);
        assert_eq!(
            result.as_deref(),
            Some("This is a test service for documentation.")
        );
    }

    #[test]
    fn test_extract_method_documentation() {
        let mut sci = SourceCodeInfo::new();
        let mut location = protobuf::descriptor::source_code_info::Location::new();
        location.path = vec![6, 0, 2, 0];
        location.set_leading_comments("This method does something useful.".to_string());
        sci.location.push(location);

        let result = extract_documentation(Some(&sci), &[6, 0, 2, 0]);
        assert_eq!(
            result.as_deref(),
            Some("This method does something useful.")
        );
    }

    #[test]
    fn method_without_http_rule_gets_the_rpc_path() {
        let no_rule = MethodDescriptorProto {
            name: Some("TestMethod".to_string()),
            input_type: Some(".test.v1.TestRequest".to_string()),
            output_type: Some(".test.v1.TestResponse".to_string()),
            options: Some(MethodOptions::default()).into(),
            ..Default::default()
        };
        let no_options = MethodDescriptorProto {
            options: None.into(),
            ..no_rule.clone()
        };

        for method in [no_rule, no_options] {
            let mut metadata = CodeGenMetadata::default();
            metadata.services.insert(
                "TestService".to_string(),
                ServiceInfo {
                    name: "TestService".to_string(),
                    package: "test.v1".to_string(),
                    documentation: None,
                    methods: Vec::new(),
                },
            );
            process_method(&method, "test.v1", "TestService", &mut metadata, None, 0, 0).unwrap();

            let parsed = &metadata.services["TestService"].methods[0];
            assert!(!parsed.http_rule_declared);
            assert_eq!(
                parsed.http_rule.pattern,
                Some(crate::google::api::http_rule::Pattern::Post(
                    "/test.v1.TestService/TestMethod".to_string()
                ))
            );
            assert_eq!(parsed.http_rule.body, "*");
        }
    }
}
