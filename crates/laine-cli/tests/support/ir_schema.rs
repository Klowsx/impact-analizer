use serde_json::Value;

// Resolve the local definition references supported by the published schema.
pub fn resolve<'a>(root: &'a Value, reference: &str) -> &'a Value {
    let name = reference
        .strip_prefix("#/$defs/")
        .expect("IR v1 references must point to local definitions");
    root["$defs"]
        .get(name)
        .unwrap_or_else(|| panic!("unresolved schema reference {reference}"))
}

// Match the single JSON Schema primitive types used by this validator.
fn matches_type(instance: &Value, expected: &str) -> bool {
    match expected {
        "object" => instance.is_object(),
        "array" => instance.is_array(),
        "string" => instance.is_string(),
        "integer" => instance.as_f64().is_some_and(|value| value.fract() == 0.0),
        "number" => instance.is_number(),
        "boolean" => instance.is_boolean(),
        "null" => instance.is_null(),
        other => panic!("unsupported schema type {other}"),
    }
}

// Match the anchored lowercase hexadecimal patterns used for Git object IDs.
pub fn matches_pattern(text: &str, pattern: &str) -> bool {
    let digits = match pattern {
        "^[0-9a-f]{40}$" => 40,
        "^[0-9a-f]{64}$" => 64,
        other => panic!("unsupported schema pattern {other}"),
    };
    text.len() == digits
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

// Compare the scalar literals used by const and enum using JSON Schema numeric equality.
fn same_literal(left: &Value, right: &Value) -> bool {
    match (left.as_number(), right.as_number()) {
        (Some(left), Some(right)) if left.is_f64() || right.is_f64() => {
            left.as_f64() == right.as_f64()
        }
        _ => left == right,
    }
}

// Apply the Draft 2020-12 vocabulary used by the IR schema and report the instance path on failure.
pub fn validate(root: &Value, rule: &Value, instance: &Value, path: &str) -> Result<(), String> {
    let fail = |message: &str| Err(format!("{path}: {message}"));
    if let Some(allowed) = rule.as_bool() {
        return if allowed {
            Ok(())
        } else {
            fail("value is forbidden")
        };
    }

    for (keyword, constraint) in rule.as_object().expect("expected a schema object") {
        match keyword.as_str() {
            "$schema" | "$id" | "title" | "description" | "$defs" => {}
            "$ref" => validate(
                root,
                resolve(root, constraint.as_str().unwrap()),
                instance,
                path,
            )?,
            "type" => {
                if !matches_type(instance, constraint.as_str().unwrap()) {
                    return fail(&format!("expected type {constraint}"));
                }
            }
            "const" => {
                if !same_literal(instance, constraint) {
                    return fail(&format!("expected {constraint}"));
                }
            }
            "enum" => {
                if !constraint
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|value| same_literal(instance, value))
                {
                    return fail(&format!("expected one of {constraint}"));
                }
            }
            "pattern" => {
                let pattern = constraint.as_str().unwrap();
                if instance
                    .as_str()
                    .is_some_and(|text| !matches_pattern(text, pattern))
                {
                    return fail(&format!("does not match {pattern}"));
                }
            }
            "minimum" => {
                if instance
                    .as_f64()
                    .is_some_and(|value| value < constraint.as_f64().unwrap())
                {
                    return fail(&format!("expected value >= {constraint}"));
                }
            }
            "minLength" => {
                if instance.as_str().is_some_and(|text| {
                    (text.chars().count() as u64) < constraint.as_u64().unwrap()
                }) {
                    return fail(&format!("expected at least {constraint} characters"));
                }
            }
            "minItems" => {
                if instance
                    .as_array()
                    .is_some_and(|items| (items.len() as u64) < constraint.as_u64().unwrap())
                {
                    return fail(&format!("expected at least {constraint} items"));
                }
            }
            "required" => {
                if let Some(object) = instance.as_object() {
                    for name in constraint.as_array().unwrap() {
                        let name = name.as_str().unwrap();
                        if !object.contains_key(name) {
                            return fail(&format!("missing required property {name}"));
                        }
                    }
                }
            }
            "properties" | "additionalProperties" => {
                if let Some(object) = instance.as_object() {
                    for (name, value) in object {
                        let child_path = format!("{path}/{name}");
                        match (keyword.as_str(), rule["properties"].get(name)) {
                            ("properties", Some(property)) => {
                                validate(root, property, value, &child_path)?
                            }
                            ("additionalProperties", None) => {
                                validate(root, constraint, value, &child_path)?
                            }
                            _ => {}
                        }
                    }
                }
            }
            "items" => {
                if let Some(items) = instance.as_array() {
                    for (index, item) in items.iter().enumerate() {
                        validate(root, constraint, item, &format!("{path}/{index}"))?;
                    }
                }
            }
            "allOf" => {
                for branch in constraint.as_array().unwrap() {
                    validate(root, branch, instance, path)?;
                }
            }
            "oneOf" | "anyOf" => {
                let branches = constraint.as_array().unwrap();
                let errors: Vec<_> = branches
                    .iter()
                    .filter_map(|branch| validate(root, branch, instance, path).err())
                    .collect();
                let matches = branches.len() - errors.len();
                if matches == 0 || (keyword == "oneOf" && matches != 1) {
                    return fail(&format!(
                        "{keyword} matched {matches} branches ({})",
                        errors.join("; ")
                    ));
                }
            }
            other => panic!("unsupported schema keyword {other}"),
        }
    }
    Ok(())
}

// Validate a complete CLI output against the published root schema.
pub fn assert_valid(schema: &Value, report: &Value) {
    if let Err(error) = validate(schema, schema, report, "$") {
        panic!("report does not conform to IR v1: {error}");
    }
}
