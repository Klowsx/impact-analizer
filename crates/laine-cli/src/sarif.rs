use laine_core::model::{AnalysisReport, Confidence, ContractChange, ProducerEvidence, Severity};
use serde_json::{Value, json};

const RULES: [(&str, &str, &str); 10] = [
    ("laine/endpoint-removed", "EndpointRemoved", "error"),
    (
        "laine/response-field-removed",
        "ResponseFieldRemoved",
        "error",
    ),
    (
        "laine/response-field-type-changed",
        "ResponseFieldTypeChanged",
        "error",
    ),
    (
        "laine/response-field-made-optional",
        "ResponseFieldMadeOptional",
        "warning",
    ),
    ("laine/body-type-changed", "BodyTypeChanged", "error"),
    (
        "laine/request-field-added-required",
        "RequestFieldAddedRequired",
        "error",
    ),
    (
        "laine/request-field-type-changed",
        "RequestFieldTypeChanged",
        "error",
    ),
    (
        "laine/request-parameter-type-changed",
        "RequestParameterTypeChanged",
        "error",
    ),
    (
        "laine/required-parameter-added",
        "RequiredParameterAdded",
        "error",
    ),
    (
        "laine/unresolved-http-call",
        "UnresolvedHttpCall",
        "warning",
    ),
];

/// Render an analysis report as a deterministic SARIF 2.1.0 document.
pub fn render_sarif(report: &AnalysisReport) -> Result<String, serde_json::Error> {
    let rules = RULES
        .iter()
        .map(|(id, name, level)| {
            json!({
                "id": id,
                "name": name,
                "shortDescription": { "text": name },
                "defaultConfiguration": { "level": level },
            })
        })
        .collect::<Vec<_>>();
    let mut results = report.findings.iter().map(|finding| {
        let endpoint = finding.change.endpoint();
        let (rule_id, field) = finding_rule(&finding.change);
        let location = producer_location(&finding.producer_evidence, endpoint.service.as_str(), endpoint.method.as_str(), &endpoint.normalized_path);
        let mut related = Vec::new();
        if let Some(comparison) = &finding.producer_evidence_comparison {
            related.push(related_producer(comparison, related.len() + 1));
        }
        for consumer in &finding.consumers {
            let ev = &consumer.evidence;
            let uri = if consumer.repo == report.target_repo { normalize_uri(&ev.file) } else { format!("{}/{}", consumer.repo, normalize_uri(&ev.file)) };
            let mut region = json!({ "startLine": ev.line.max(1) });
            if !ev.snippet.is_empty() { region["snippet"] = json!({ "text": ev.snippet }); }
            related.push(json!({ "id": related.len() + 1, "physicalLocation": { "artifactLocation": { "uri": uri }, "region": region }, "message": { "text": format!("repo={}, confidence={}, dependency_path={}", consumer.repo, confidence(consumer.confidence), consumer.dependency_path.join(" -> ")) } }));
        }
        let consumer_locations = finding.consumers.iter().map(|c| format!("{}:{}:{}", c.repo, c.evidence.file, c.evidence.line)).collect::<Vec<_>>().join("|");
        let key = format!("{rule_id}|{}|{}|{}|{field}|{consumer_locations}", endpoint.service, endpoint.method.as_str(), endpoint.normalized_path);
        let mut result = json!({ "ruleId": rule_id, "level": severity_level(finding.severity), "message": { "text": format!("{}: {}", finding.id, change_text(&finding.change)) }, "locations": [location], "partialFingerprints": { "laine/v1": format!("{:016x}", fnv1a(key.as_bytes())) }, "properties": { "findingId": finding.id, "severity": format!("{:?}", finding.severity).to_lowercase(), "confidence": confidence(finding.confidence).to_lowercase(), "indirectConsumersCount": finding.indirect_consumers.len() } });
        if !related.is_empty() { result["relatedLocations"] = json!(related); }
        result
    }).collect::<Vec<_>>();
    for call in &report.unresolved_calls {
        let ev = &call.evidence;
        let uri = if call.repo == report.target_repo {
            normalize_uri(&ev.file)
        } else {
            format!("{}/{}", call.repo, normalize_uri(&ev.file))
        };
        let level = if report
            .policy
            .as_ref()
            .is_some_and(|p| p.blocking_unresolved_calls > 0)
        {
            "warning"
        } else {
            "note"
        };
        results.push(json!({ "ruleId": "laine/unresolved-http-call", "level": level, "message": { "text": call.reason }, "locations": [{ "physicalLocation": { "artifactLocation": { "uri": uri }, "region": { "startLine": ev.line.max(1) } } }] }));
    }
    results.sort_by_key(|r| {
        (
            r["ruleId"].as_str().unwrap_or("").to_owned(),
            r["partialFingerprints"]["laine/v1"]
                .as_str()
                .unwrap_or("")
                .to_owned(),
            r["message"]["text"].as_str().unwrap_or("").to_owned(),
        )
    });
    serde_json::to_string(
        &json!({ "$schema": "https://json.schemastore.org/sarif-2.1.0.json", "version": "2.1.0", "runs": [{ "tool": { "driver": { "name": "Laine", "version": env!("CARGO_PKG_VERSION"), "informationUri": "https://github.com/Klowsx/impact-analizer", "rules": rules } }, "invocations": [{ "executionSuccessful": true }], "results": results }] }),
    )
}

// Map each contract change to its stable SARIF rule and fingerprint field.
fn finding_rule(change: &ContractChange) -> (&'static str, String) {
    match change {
        ContractChange::EndpointRemoved { .. } => (RULES[0].0, String::new()),
        ContractChange::ResponseFieldRemoved { field_path, .. } => (RULES[1].0, field_path.clone()),
        ContractChange::ResponseFieldTypeChanged { field_path, .. } => {
            (RULES[2].0, field_path.clone())
        }
        ContractChange::ResponseFieldMadeOptional { field_path, .. } => {
            (RULES[3].0, field_path.clone())
        }
        ContractChange::BodyTypeChanged { .. } => (RULES[4].0, "body".into()),
        ContractChange::RequestFieldAddedRequired { field_path, .. } => {
            (RULES[5].0, field_path.clone())
        }
        ContractChange::RequestFieldTypeChanged { field_path, .. } => {
            (RULES[6].0, field_path.clone())
        }
        ContractChange::RequestParameterTypeChanged { name, .. } => (RULES[7].0, name.clone()),
        ContractChange::RequiredParameterAdded { name, .. } => (RULES[8].0, name.clone()),
    }
}

// Build the producer source location with valid one-based SARIF coordinates.
fn producer_location(ev: &ProducerEvidence, service: &str, method: &str, path: &str) -> Value {
    let mut physical = json!({ "artifactLocation": { "uri": if ev.file.is_empty() { "laine.toml".into() } else { normalize_uri(&ev.file) } } });
    if let Some(span) = &ev.span {
        physical["region"] = json!({ "startLine": span.line.max(1), "startColumn": span.column.max(1), "endLine": span.end_line.max(1), "endColumn": span.end_column.max(1) });
    } else if let Some(line) = ev.line {
        physical["region"] = json!({ "startLine": line.max(1) });
    }
    if !ev.snippet.is_empty() {
        physical["region"]["snippet"] = json!({ "text": ev.snippet });
    }
    json!({ "physicalLocation": physical, "logicalLocations": [{ "name": format!("{method} {path}"), "kind": "endpoint", "fullyQualifiedName": format!("{service} {method} {path}") }] })
}

// Add a producer comparison location to related locations.
fn related_producer(ev: &ProducerEvidence, id: usize) -> Value {
    let mut location = json!({ "id": id, "physicalLocation": { "artifactLocation": { "uri": normalize_uri(&ev.file) } } });
    if let Some(line) = ev.line {
        location["physicalLocation"]["region"] = json!({ "startLine": line.max(1) });
    }
    if !ev.snippet.is_empty() {
        location["physicalLocation"]["region"]["snippet"] = json!({ "text": ev.snippet });
    }
    location
}

// Normalize a source path to a relative POSIX URI.
fn normalize_uri(path: &str) -> String {
    let path = path.replace('\\', "/");
    let path = path.trim_start_matches('/');
    let path = path.strip_prefix("./").unwrap_or(path);
    if path.is_empty() {
        "laine.toml".into()
    } else {
        path.into()
    }
}

// Convert severity to the SARIF result level.
fn severity_level(value: Severity) -> &'static str {
    match value {
        Severity::Critical | Severity::High => "error",
        Severity::Medium => "warning",
        Severity::Low => "note",
    }
}
// Convert confidence to its stable report label.
fn confidence(value: Confidence) -> &'static str {
    match value {
        Confidence::Unknown => "UNKNOWN",
        Confidence::Possible => "POSSIBLE",
        Confidence::Likely => "LIKELY",
        Confidence::Confirmed => "CONFIRMED",
    }
}
// Compute the deterministic FNV-1a 64-bit fingerprint.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}
// Describe a contract change in the SARIF result message.
fn change_text(change: &ContractChange) -> String {
    format!("{:?}", change)
}

#[cfg(test)]
mod tests {
    use super::*;
    use laine_core::model::{AnalysisStats, EndpointId, HttpMethod};

    // Create a minimal report for serializer tests.
    fn report() -> AnalysisReport {
        AnalysisReport {
            schema_version: 1,
            target_repo: "svc".into(),
            base_rev: "a".into(),
            head_rev: "b".into(),
            policy: None,
            exit_code: None,
            workspace: None,
            consumer_revisions: Default::default(),
            coverage: None,
            diagnostics: Vec::new(),
            stats: AnalysisStats::default(),
            findings: Vec::new(),
            unresolved_calls: Vec::new(),
            discrepancies: Vec::new(),
        }
    }

    #[test]
    fn emits_catalog_and_deterministic_envelope() {
        let output = render_sarif(&report()).unwrap();
        let parsed: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(parsed["version"], "2.1.0");
        assert_eq!(
            parsed["runs"][0]["tool"]["driver"]["rules"]
                .as_array()
                .unwrap()
                .len(),
            10
        );
        assert_eq!(render_sarif(&report()).unwrap(), output);
    }

    #[test]
    fn normalizes_paths_and_clamps_regions() {
        let ev = ProducerEvidence {
            file: "./C:\\repo\\api.yaml".into(),
            line: Some(0),
            snippet: "raw".into(),
            span: Some(laine_core::model::SourceSpan {
                line: 0,
                column: 0,
                end_line: 0,
                end_column: 0,
            }),
            ..Default::default()
        };
        let value = producer_location(&ev, "svc", "GET", "/x");
        assert_eq!(
            value["physicalLocation"]["artifactLocation"]["uri"],
            "C:/repo/api.yaml"
        );
        assert_eq!(value["physicalLocation"]["region"]["startLine"], 1);
        assert_eq!(value["physicalLocation"]["region"]["startColumn"], 1);
    }

    #[test]
    fn maps_all_changes_to_rule_ids() {
        let endpoint = EndpointId {
            service: "svc".into(),
            method: HttpMethod::Get,
            normalized_path: "/x".into(),
        };
        let variants = vec![
            ContractChange::EndpointRemoved {
                endpoint: endpoint.clone(),
            },
            ContractChange::ResponseFieldRemoved {
                endpoint: endpoint.clone(),
                status_code: "200".into(),
                field_path: "x".into(),
                previous_type: "string".into(),
            },
            ContractChange::ResponseFieldTypeChanged {
                endpoint: endpoint.clone(),
                status_code: "200".into(),
                field_path: "x".into(),
                previous_type: "a".into(),
                new_type: "b".into(),
            },
            ContractChange::ResponseFieldMadeOptional {
                endpoint: endpoint.clone(),
                status_code: "200".into(),
                field_path: "x".into(),
            },
            ContractChange::BodyTypeChanged {
                endpoint: endpoint.clone(),
                status_code: None,
                previous_type: "a".into(),
                new_type: "b".into(),
            },
            ContractChange::RequestFieldAddedRequired {
                endpoint: endpoint.clone(),
                field_path: "x".into(),
                field_type: "string".into(),
            },
            ContractChange::RequestFieldTypeChanged {
                endpoint: endpoint.clone(),
                field_path: "x".into(),
                previous_type: "a".into(),
                new_type: "b".into(),
            },
            ContractChange::RequestParameterTypeChanged {
                endpoint: endpoint.clone(),
                location: "query".into(),
                name: "x".into(),
                previous_type: "a".into(),
                new_type: "b".into(),
            },
            ContractChange::RequiredParameterAdded {
                endpoint,
                location: "query".into(),
                name: "x".into(),
                param_type: "string".into(),
            },
        ];
        let ids: Vec<_> = variants.iter().map(|v| finding_rule(v).0).collect();
        assert_eq!(
            ids,
            RULES[..9].iter().map(|rule| rule.0).collect::<Vec<_>>()
        );
    }
}
