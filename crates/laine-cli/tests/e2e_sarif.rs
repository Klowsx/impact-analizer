use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use laine_core::fixtures::create_demo_workspace;
use serde_json::Value;

const ANALYSIS_FLAGS: &[&str] = &[
    "--repo",
    "customer-service",
    "--base",
    "main",
    "--head",
    "WORKTREE",
];
const SIMULATION_FLAGS: &[&str] = &[
    "--service",
    "customer-service",
    "--method",
    "GET",
    "--path",
    "/customers/:id",
    "--change",
    "remove-response-field",
    "--field",
    "fullName",
];

struct TempWorkspace(PathBuf);

impl TempWorkspace {
    // Own the fixture root before creating Git repositories so panics still clean it up.
    fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "laine-e2e-sarif-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    // Isolate workspace discovery and caches from the user's Laine configuration.
    fn cli(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_laine"));
        command
            .current_dir(&self.0)
            .env("LAINE_HOME", self.0.join("home"));
        command
    }

    // Run an analysis against the fixture with SARIF selected.
    fn sarif(&self, command: &str, flags: &[&str]) -> Output {
        self.cli()
            .args([
                command,
                "--config",
                "demo/laine.toml",
                "--format",
                "sarif",
                "--no-cache",
            ])
            .args(flags)
            .output()
            .unwrap()
    }
}

impl Drop for TempWorkspace {
    // Remove all fixture repositories and test-local files.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// Check the SARIF envelope and the result fields shared by all three CLI commands.
fn assert_sarif(output: &Output) -> Value {
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        document["$schema"],
        "https://json.schemastore.org/sarif-2.1.0.json"
    );
    assert_eq!(document["version"], "2.1.0");
    assert_eq!(document["runs"].as_array().unwrap().len(), 1);
    let run = &document["runs"][0];
    let driver = &run["tool"]["driver"];
    assert_eq!(driver["name"], "Laine");
    assert_eq!(driver["version"], env!("CARGO_PKG_VERSION"));
    let rules = driver["rules"].as_array().unwrap();
    assert!(!rules.is_empty());
    assert!(
        rules
            .iter()
            .all(|rule| rule["id"].as_str().unwrap().starts_with("laine/"))
    );
    let invocation = &run["invocations"][0];
    assert_eq!(invocation["executionSuccessful"], true);
    assert!(invocation.get("startTimeUtc").is_none());
    assert!(invocation.get("endTimeUtc").is_none());
    let results = run["results"].as_array().unwrap();
    assert!(!results.is_empty());
    for result in results {
        assert!(rules.iter().any(|rule| rule["id"] == result["ruleId"]));
        let fingerprint = result["partialFingerprints"]["laine/v1"].as_str().unwrap();
        assert_eq!(fingerprint.len(), 16);
        assert!(fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()));
        for location in result["locations"]
            .as_array()
            .unwrap()
            .iter()
            .chain(result["relatedLocations"].as_array().into_iter().flatten())
        {
            let physical = &location["physicalLocation"];
            let uri = physical["artifactLocation"]["uri"].as_str().unwrap();
            assert!(!uri.is_empty() && !uri.starts_with('/') && !uri.contains(['\\', ':']));
            let region = &physical["region"];
            assert!(region["startLine"].as_u64().unwrap() >= 1);
            for key in ["startColumn", "endLine", "endColumn"] {
                if let Some(coordinate) = region.get(key) {
                    assert!(coordinate.as_u64().unwrap() >= 1);
                }
            }
        }
    }
    document
}

// Select the result for one rule in the fixture report.
fn result_for<'a>(document: &'a Value, rule: &str) -> &'a Value {
    document["runs"][0]["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|result| result["ruleId"] == rule)
        .unwrap_or_else(|| panic!("missing SARIF result for {rule}"))
}

// Exercise confirmed, unconsumed and unresolved changes through the public CLI.
#[test]
fn analysis_commands_export_deterministic_sarif_with_source_evidence() {
    let workspace = TempWorkspace::new();
    let demo = create_demo_workspace(&workspace.0.join("demo")).unwrap();

    // Remove the consumed fullName field and change the unused id field's type.
    let spec_path = demo.customer_service.join("openapi.yaml");
    let spec = fs::read_to_string(&spec_path)
        .unwrap()
        .replace("\r\n", "\n");
    let spec = spec
        .replace("                  - fullName\n", "")
        .replace(
            "                  fullName:\n                    type: string\n",
            "",
        )
        .replace("type: integer", "type: string");
    fs::write(spec_path, spec).unwrap();

    let analyzed = workspace.sarif("analyze", ANALYSIS_FLAGS);
    let document = assert_sarif(&analyzed);
    assert_eq!(
        analyzed.stdout,
        workspace.sarif("analyze", ANALYSIS_FLAGS).stdout
    );
    let checked = workspace.sarif("check", ANALYSIS_FLAGS);
    assert_sarif(&checked);
    assert_eq!(analyzed.stdout, checked.stdout);

    let removed = result_for(&document, "laine/response-field-removed");
    assert_eq!(removed["level"], "error");
    assert_eq!(removed["properties"]["severity"], "high");
    assert_eq!(
        removed["message"]["text"],
        "LAINE-001: Removed response field `fullName` (string, HTTP 200)"
    );
    let producer = &removed["locations"][0];
    assert_eq!(
        producer["physicalLocation"]["artifactLocation"]["uri"],
        "openapi.yaml"
    );
    assert_eq!(producer["physicalLocation"]["region"]["startColumn"], 19);
    assert_eq!(
        producer["logicalLocations"][0]["name"],
        "GET /customers/:id"
    );
    assert_eq!(
        producer["logicalLocations"][0]["fullyQualifiedName"],
        "customer-service GET /customers/:id"
    );
    let related = removed["relatedLocations"].as_array().unwrap();
    assert_eq!(related.len(), 2);
    assert_eq!(
        related[0]["physicalLocation"]["artifactLocation"]["uri"],
        "billing-service/src/invoices/customer.ts"
    );
    assert_eq!(
        related[1]["physicalLocation"]["artifactLocation"]["uri"],
        "notification-service/src/email/welcome.ts"
    );
    assert_eq!(
        related[0]["physicalLocation"]["region"]["snippet"]["text"],
        "Response field: fullName"
    );
    assert!(
        related[0]["message"]["text"]
            .as_str()
            .unwrap()
            .contains("confidence=CONFIRMED")
    );

    let changed = result_for(&document, "laine/response-field-type-changed");
    assert_eq!(changed["level"], "warning");
    assert_eq!(changed["properties"]["severity"], "medium");
    let comparison = &changed["relatedLocations"][0];
    assert_eq!(comparison["id"], 1);
    assert_eq!(
        comparison["physicalLocation"]["artifactLocation"]["uri"],
        "openapi.yaml"
    );
    assert!(
        comparison["message"]["text"]
            .as_str()
            .unwrap()
            .starts_with("Compared with customer-service/openapi.yaml:")
    );

    let unresolved = result_for(&document, "laine/unresolved-http-call");
    assert_eq!(unresolved["level"], "note");
    assert_eq!(
        unresolved["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
        "billing-service/src/legacy/sync.ts"
    );
    assert!(
        unresolved["message"]["text"]
            .as_str()
            .unwrap()
            .contains("cannot be resolved statically")
    );

    let simulated = assert_sarif(&workspace.sarif("simulate", SIMULATION_FLAGS));
    let simulated = result_for(&simulated, "laine/response-field-removed");
    assert_eq!(simulated["level"], "error");
    assert_eq!(
        simulated["partialFingerprints"],
        removed["partialFingerprints"]
    );

    // Verify that redaction keeps locations and fingerprints while dropping source text.
    for (command, flags) in [
        ("analyze", ANALYSIS_FLAGS),
        ("check", ANALYSIS_FLAGS),
        ("simulate", SIMULATION_FLAGS),
    ] {
        let private_flags = [flags, &["--no-snippets"]].concat();
        let private_output = workspace.sarif(command, &private_flags);
        let private = assert_sarif(&private_output);
        let text = String::from_utf8(private_output.stdout).unwrap();
        assert!(!text.contains("\"snippet\""));
        assert!(!text.contains("Response field: fullName"));
        let private = result_for(&private, "laine/response-field-removed");
        assert_eq!(
            private["partialFingerprints"],
            removed["partialFingerprints"]
        );
        assert_eq!(private["message"], removed["message"]);
        assert_eq!(private["locations"], removed["locations"]);
    }
}

// Keep stdout empty for runtime failures, both usage validators and unsupported commands.
#[test]
fn sarif_errors_are_written_to_stderr() {
    let workspace = TempWorkspace::new();
    let cases: &[(&[&str], i32, &str)] = &[
        (
            &["analyze", "--repo", "customer-service", "--format", "sarif"],
            1,
            "error",
        ),
        (
            &["check", "--config", "missing.toml", "--format=sarif"],
            1,
            "error",
        ),
        (&["analyze", "--format=sarif"], 64, "--repo"),
        (
            &["analyze", "--format=json", "--format", "sarif"],
            64,
            "error",
        ),
        (
            &[
                "simulate",
                "--format",
                "sarif",
                "--method",
                "GET",
                "--path",
                "/x",
                "--change",
                "remove-response-field",
            ],
            64,
            "--field",
        ),
        (
            &[
                "consumers",
                "--method",
                "GET",
                "--path",
                "/x",
                "--format",
                "sarif",
            ],
            64,
            "invalid value 'sarif'",
        ),
        (
            &["workspace", "validate", "--format=sarif"],
            64,
            "invalid value 'sarif'",
        ),
    ];
    for (args, code, diagnostic) in cases {
        let output = workspace.cli().args(*args).output().unwrap();
        assert_eq!(output.status.code(), Some(*code), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(diagnostic), "{args:?}: {stderr}");
    }
}
