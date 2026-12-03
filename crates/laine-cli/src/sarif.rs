use std::fmt::Write;

use laine_core::model::{
    AnalysisReport, ContractChange, ImpactFinding, ProducerEvidence, Severity,
};
use serde_json::{Value, json};

use crate::report::{
    confidence_label, describe_change, producer_location, severity_label, short_sha,
};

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
    let mut results = report
        .findings
        .iter()
        .map(|finding| finding_result(finding, &report.target_repo))
        .collect::<Vec<_>>();
    let unresolved_rule = "laine/unresolved-http-call";
    let unresolved_level = if report
        .policy
        .as_ref()
        .is_some_and(|p| p.blocking_unresolved_calls > 0)
    {
        "warning"
    } else {
        "note"
    };
    for call in &report.unresolved_calls {
        let ev = &call.evidence;
        let uri = artifact_uri(&ev.file, &call.repo, &report.target_repo);
        let key = format!(
            "{unresolved_rule}|{}|{uri}|{}|{}",
            call.repo, ev.line, call.reason
        );
        results.push(json!({
            "ruleId": unresolved_rule,
            "level": unresolved_level,
            "message": { "text": call.reason },
            "locations": [{ "physicalLocation": {
                "artifactLocation": { "uri": uri },
                "region": { "startLine": ev.line.max(1) },
            } }],
            "partialFingerprints": { "laine/v1": format!("{:016x}", fnv1a(key.as_bytes())) },
        }));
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
    serde_json::to_string(&json!({
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "version": "2.1.0",
        "runs": [{
            "tool": { "driver": {
                "name": "Laine",
                "version": env!("CARGO_PKG_VERSION"),
                "informationUri": "https://github.com/Klowsx/impact-analizer",
                "rules": rules,
            } },
            "invocations": [{ "executionSuccessful": true }],
            "results": results,
        }],
    }))
}

// Render the primary producer location, comparison revision and downstream evidence.
fn finding_result(finding: &ImpactFinding, target_repo: &str) -> Value {
    let endpoint = finding.change.endpoint();
    let method = endpoint.method.as_str();
    let path = &endpoint.normalized_path;
    let (rule_id, field) = finding_rule(&finding.change);
    let mut related = Vec::new();
    if let Some(comparison) = &finding.producer_evidence_comparison {
        related.push(json!({
            "id": related.len() + 1,
            "physicalLocation": producer_physical_location(comparison),
            "message": { "text": format!(
                "Compared with {} (revision {})",
                producer_location(comparison),
                short_sha(&comparison.revision),
            ) },
        }));
    }
    for consumer in &finding.consumers {
        let ev = &consumer.evidence;
        let uri = artifact_uri(&ev.file, &consumer.repo, target_repo);
        let region = with_snippet(json!({ "startLine": ev.line.max(1) }), &ev.snippet);
        related.push(json!({
            "id": related.len() + 1,
            "physicalLocation": { "artifactLocation": { "uri": uri }, "region": region },
            "message": { "text": format!(
                "repo={}, confidence={}, dependency_path={}",
                consumer.repo,
                confidence_label(consumer.confidence),
                consumer.dependency_path.join(" -> "),
            ) },
        }));
    }
    let consumer_locations = finding
        .consumers
        .iter()
        .map(|c| format!("{}:{}:{}", c.repo, c.evidence.file, c.evidence.line))
        .collect::<Vec<_>>()
        .join("|");
    let service = &endpoint.service;
    let key = format!("{rule_id}|{service}|{method}|{path}|{field}|{consumer_locations}");
    let mut result = json!({
        "ruleId": rule_id,
        "level": severity_level(finding.severity),
        "message": { "text": format!("{}: {}", finding.id, describe_change(&finding.change)) },
        "locations": [{
            "physicalLocation": producer_physical_location(&finding.producer_evidence),
            "logicalLocations": [{
                "name": format!("{method} {path}"),
                "kind": "endpoint",
                "fullyQualifiedName": format!("{service} {method} {path}"),
            }],
        }],
        "partialFingerprints": { "laine/v1": format!("{:016x}", fnv1a(key.as_bytes())) },
        "properties": {
            "findingId": finding.id,
            "severity": severity_label(finding.severity).to_lowercase(),
            "confidence": confidence_label(finding.confidence).to_lowercase(),
            "indirectConsumersCount": finding.indirect_consumers.len(),
        },
    });
    if !related.is_empty() {
        result["relatedLocations"] = json!(related);
    }
    result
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
fn producer_physical_location(ev: &ProducerEvidence) -> Value {
    let mut physical = json!({ "artifactLocation": { "uri": normalize_uri(&ev.file) } });
    if let Some(span) = &ev.span {
        let region = json!({
            "startLine": span.line.max(1),
            "startColumn": span.column.max(1),
            "endLine": span.end_line.max(1),
            "endColumn": span.end_column.max(1),
        });
        physical["region"] = with_snippet(region, &ev.snippet);
    } else if let Some(line) = ev.line {
        physical["region"] = with_snippet(json!({ "startLine": line.max(1) }), &ev.snippet);
    }
    physical
}

// Attach the original source text when the report retains snippets.
fn with_snippet(mut region: Value, snippet: &str) -> Value {
    if !snippet.is_empty() {
        region["snippet"] = json!({ "text": snippet });
    }
    region
}

// Qualify evidence paths outside the target repository with the service name.
fn artifact_uri(file: &str, repo: &str, target_repo: &str) -> String {
    if repo == target_repo {
        normalize_uri(file)
    } else {
        format!("{}/{}", normalize_uri(repo), normalize_uri(file))
    }
}

// Normalize a source path to a relative POSIX URI.
fn normalize_uri(path: &str) -> String {
    let path = path.replace('\\', "/");
    let path = path.trim_start_matches('/').trim_start_matches("./");
    let path = if let [drive, b':', b'/', ..] = path.as_bytes()
        && drive.is_ascii_alphabetic()
    {
        &path[3..]
    } else {
        path
    };
    if path.is_empty() {
        return "laine.toml".into();
    }
    let mut uri = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}

// Convert severity to the SARIF result level.
fn severity_level(value: Severity) -> &'static str {
    match value {
        Severity::Critical | Severity::High => "error",
        Severity::Medium => "warning",
        Severity::Low => "note",
    }
}
// Compute the deterministic FNV-1a 64-bit fingerprint.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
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
            file: "./C:\\repo\\api #1.yaml".into(),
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
        let value = producer_physical_location(&ev);
        assert_eq!(value["artifactLocation"]["uri"], "repo/api%20%231.yaml");
        assert_eq!(value["region"]["startLine"], 1);
        assert_eq!(value["region"]["startColumn"], 1);
    }

    // Cover severity levels that the current impact engine does not emit.
    #[test]
    fn maps_finding_severity_to_sarif_levels() {
        assert_eq!(severity_level(Severity::Critical), "error");
        assert_eq!(severity_level(Severity::High), "error");
        assert_eq!(severity_level(Severity::Medium), "warning");
        assert_eq!(severity_level(Severity::Low), "note");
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
