#[path = "support/ir_schema.rs"]
mod ir_validation;

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

const SCHEMA: &str = include_str!("../../../schemas/ir-v1.schema.json");
const OPENAPI: &str = r#"openapi: 3.0.3
paths:
  /customers/{id}:
    get:
      responses:
        '200':
          description: Customer
          content:
            application/json:
              schema:
                type: object
                required: [fullName]
                properties:
                  fullName: {type: string}
        '201':
          description: Alternate customer response
          content:
            application/json:
              schema:
                type: object
                properties:
                  fullName: {type: integer}
    post:
      responses:
        '201': {description: Created}
  /customers/current:
    get:
      responses:
        '200': {description: Current customer}
"#;

const CONFIG: &str = r#"version = 1
cache_path = "cache.sqlite3"

[policy]
fail_on = "high"

[[services]]
name = "api"
path = "api"
openapi = "openapi.yaml"
base_urls = ["http://api"]

[[services]]
name = "web"
path = "web"

[[services]]
name = "worker"
path = "worker"

[[services]]
name = "billing"
path = "billing"
"#;

struct Fixture(PathBuf);

impl Fixture {
    // Create a uniquely named directory and guard it before creating Git repositories.
    fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("laine-simulate-{}-{id}", std::process::id()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    // Commit an OpenAPI producer and three consumers with equivalent HTTP calls.
    fn openapi() -> Self {
        let fixture = Self::new();
        fixture.write("laine.toml", CONFIG);
        fixture.write("api/openapi.yaml", OPENAPI);
        fixture.write(
            "web/client.ts",
            r#"export async function readCustomer() {
    const response = await fetch('http://api/customers/42');
    const customer = await response.json();
    return customer.fullName;
}
fetch('http://api/customers/42', { method: 'POST', body: JSON.stringify({}) });
fetch('http://api/customers/current');
fetch('http://api/legacy');
"#,
        );
        fixture.write(
            "worker/client.py",
            r#"import requests
response = requests.get("http://api/customers/42")
customer = response.json()
print(customer["fullName"])
requests.post("http://api/customers/42", json={})
"#,
        );
        fixture.write(
            "billing/client.php",
            r#"<?php
use Illuminate\Support\Facades\Http;
$response = Http::get('http://api/customers/42');
$name = $response->json('fullName');
Http::post('http://api/customers/42', []);
"#,
        );
        for repo in ["api", "web", "worker", "billing"] {
            fixture.commit_repo(repo);
        }
        fixture
    }

    // Write a fixture file relative to the guarded workspace.
    fn write(&self, path: &str, contents: &str) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    // Run Git with an identity scoped to the test command.
    fn git(&self, repo: &str, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(self.0.join(repo))
            .args([
                "-c",
                "user.name=Laine Test",
                "-c",
                "user.email=test@laine.local",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    // Commit the fixture files to a new repository.
    fn commit_repo(&self, repo: &str) {
        self.git(repo, &["init", "-b", "main"]);
        self.git(repo, &["add", "."]);
        self.git(
            repo,
            &["commit", "-m", "test(cli): record simulation fixture"],
        );
    }

    // Build a CLI command whose cache and registry are contained in the fixture.
    fn laine(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_laine"));
        command
            .current_dir(&self.0)
            .env("LAINE_HOME", self.0.join("state"));
        command
    }

    // Assert the exit code and validate the JSON report or error against IR v1.
    fn simulate(&self, method: &str, path: &str, flags: &[&str], expected_code: i32) -> Value {
        let output = self
            .laine()
            .args([
                "simulate",
                "--config",
                "laine.toml",
                "--service",
                "api",
                "--method",
                method,
                "--path",
                path,
                "--format",
                "json",
                "--no-cache",
            ])
            .args(flags)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(expected_code),
            "{flags:?}: {output:?}"
        );
        let report = serde_json::from_slice(&output.stdout).unwrap();
        ir_validation::assert_valid(&serde_json::from_str(SCHEMA).unwrap(), &report);
        assert_eq!(report["exit_code"], expected_code);
        report
    }

    // Exchange JSON-RPC lines with the real stdio server and close its stdin to exit.
    fn mcp(&self, requests: &[Value]) -> Vec<Value> {
        let mut child = self
            .laine()
            .args([
                "mcp",
                "--config",
                "laine.toml",
                "--no-cache",
                "--no-snippets",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        for request in requests {
            writeln!(input, "{request}").unwrap();
        }
        drop(input);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

impl Drop for Fixture {
    // Remove fixture repositories and any generated local state.
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            assert!(
                std::thread::panicking(),
                "could not clean {:?}: {error}",
                self.0
            );
        }
    }
}

// Collect the distinct services affected by a finding.
fn consumer_repos(finding: &Value) -> BTreeSet<&str> {
    finding["consumers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|consumer| consumer["repo"].as_str().unwrap())
        .collect()
}

#[test]
fn simulates_all_changes_against_openapi_and_three_consumer_languages() {
    let fixture = Fixture::openapi();
    let head = fixture.git("api", &["rev-parse", "HEAD"]);
    fixture.write(
        "api/openapi.yaml",
        &OPENAPI.replace("type: string", "type: boolean"),
    );
    let cases: [(&str, &[&str], &str, Value); 6] = [
        (
            "get",
            &["--change", "remove-endpoint"],
            "endpoint_removed",
            json!({}),
        ),
        (
            "GET",
            &["--change", "remove-response-field", "--field", "fullName"],
            "response_field_removed",
            json!({"previous_type": "string", "status_code": "200"}),
        ),
        (
            "GET",
            &[
                "--change",
                "change-response-field-type",
                "--field",
                "fullName",
                "--to",
                "number  |boolean",
                "--status-code",
                "201",
            ],
            "response_field_type_changed",
            json!({"previous_type": "integer", "new_type": "number | boolean", "status_code": "201"}),
        ),
        (
            "GET",
            &[
                "--change",
                "make-response-field-optional",
                "--field",
                "fullName",
            ],
            "response_field_made_optional",
            json!({"field_path": "fullName", "status_code": "200"}),
        ),
        (
            "POST",
            &[
                "--change",
                "add-required-request-field",
                "--field",
                "tenant",
                "--type",
                "string|null",
            ],
            "request_field_added_required",
            json!({"field_path": "tenant", "field_type": "string | null"}),
        ),
        (
            "POST",
            &[
                "--change",
                "add-required-param",
                "--location",
                "query",
                "--name",
                "tenant",
                "--type",
                "string|number",
            ],
            "required_parameter_added",
            json!({"name": "tenant", "location": "query", "param_type": "string | number"}),
        ),
    ];
    for (method, flags, kind, expected) in cases {
        let report = fixture.simulate(method, "/customers/42", flags, 2);
        assert_eq!(report["base_rev"], head);
        assert_eq!(report["head_rev"], head);
        let findings = report["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 1);
        let finding = &findings[0];
        assert_eq!(finding["change"]["kind"], kind);
        assert_eq!(
            finding["change"]["endpoint"]["normalized_path"],
            "/customers/:id"
        );
        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(&finding["change"][key], value);
        }
        assert_eq!(
            consumer_repos(finding),
            BTreeSet::from(["billing", "web", "worker"])
        );
        let evidence = &finding["producer_evidence"];
        assert_eq!(evidence["file"], "openapi.yaml");
        assert!(evidence["line"].as_u64().unwrap() > 0);
        if kind == "request_field_added_required" || kind == "required_parameter_added" {
            assert_eq!(evidence["json_pointer"], "/paths/~1customers~1{id}/post");
        }
        assert_eq!(report["policy"]["blocking_findings"], 1);
    }
    let worktree = fixture.simulate(
        "GET",
        "/customers/42",
        &[
            "--change",
            "remove-response-field",
            "--field",
            "fullName",
            "--producer-revision",
            "WORKTREE",
        ],
        2,
    );
    assert_eq!(worktree["base_rev"], "WORKTREE");
    assert_eq!(worktree["head_rev"], "WORKTREE");
    assert_eq!(
        worktree["findings"][0]["change"]["previous_type"],
        "boolean"
    );

    fixture.write("web/client.ts", "fetch('http://api/customers/current');\n");
    fixture.git("web", &["add", "client.ts"]);
    let staged = fixture.simulate(
        "GET",
        "/customers/42",
        &[
            "--change",
            "remove-endpoint",
            "--consumer-revision",
            "staged",
        ],
        2,
    );
    assert_eq!(staged["consumer_revisions"]["web"], "STAGED");
    assert_eq!(
        consumer_repos(&staged["findings"][0]),
        BTreeSet::from(["billing", "worker"])
    );
}

#[test]
fn requires_a_route_template_for_a_concrete_path_with_multiple_matches() {
    let fixture = Fixture::openapi();
    fixture.write(
        "api/openapi.yaml",
        &format!(
            "{OPENAPI}  /customers/{{id}}/profile:\n    get:\n      responses: {{}}\n  /customers/profile/{{section}}:\n    get:\n      responses: {{}}\n"
        ),
    );
    let flags = [
        "--change",
        "remove-endpoint",
        "--producer-revision",
        "WORKTREE",
    ];
    let ambiguous = fixture.simulate("GET", "/customers/profile/profile", &flags, 1);
    assert_eq!(
        ambiguous["diagnostics"][0]["code"],
        "invalid_workspace_config"
    );
    let exact = fixture.simulate("GET", "/customers/:id/profile", &flags, 0);
    assert_eq!(
        exact["findings"][0]["change"]["endpoint"]["normalized_path"],
        "/customers/:id/profile"
    );
}

#[test]
fn assigns_static_routes_separately_and_handles_undocumented_paths_and_policy() {
    let fixture = Fixture::openapi();
    let flags = ["--change", "remove-endpoint"];
    let current = fixture.simulate("GET", "/customers/current", &flags, 2);
    assert_eq!(
        consumer_repos(&current["findings"][0]),
        BTreeSet::from(["web"])
    );
    let legacy = fixture.simulate("GET", "/legacy", &flags, 2);
    assert_eq!(
        consumer_repos(&legacy["findings"][0]),
        BTreeSet::from(["web"])
    );
    assert_eq!(
        legacy["findings"][0]["change"]["endpoint"]["normalized_path"],
        "/legacy"
    );
    let unobserved = fixture.simulate(
        "GET",
        "/legacy",
        &["--change", "remove-response-field", "--field", "missing"],
        0,
    );
    assert_eq!(
        unobserved["findings"][0]["change"]["previous_type"],
        "unknown"
    );
    assert!(consumer_repos(&unobserved["findings"][0]).is_empty());
    assert_eq!(unobserved["policy"]["should_fail"], false);

    fixture.write(
        "laine.toml",
        &CONFIG.replace(
            "fail_on = \"high\"",
            "fail_on = \"high\"\nignore_endpoints = [\"GET /legacy\"]",
        ),
    );
    let ignored = fixture.simulate("GET", "/legacy", &flags, 0);
    assert_eq!(ignored["findings"], json!([]));
    assert_eq!(ignored["policy"]["should_fail"], false);
}

#[test]
fn simulates_fastify_contracts_with_a_scoped_laravel_consumer_in_one_checkout() {
    let fixture = Fixture::new();
    fixture.write(
        "laine.toml",
        r#"version = 1
[[services]]
name = "api"
path = "mono"
subdir = "services/api"
include = ["services/api/src/**"]
base_urls = ["http://api"]
[services.routes]
framework = "fastify"

[[services]]
name = "billing"
path = "mono"
subdir = "services/billing"
include = ["services/billing/app/**"]
"#,
    );
    fixture.write(
        "mono/services/api/src/server.ts",
        r#"import fastify from 'fastify';
const app = fastify();
app.get('/customers/:id', { schema: {
    response: { 200: { type: 'object', properties: { fullName: { type: 'string' } } } },
} }, async () => ({}));
"#,
    );
    let client = "<?php\n$response = Http::get('http://api/customers/7');\n$name = $response->json('fullName');\n";
    fixture.write("mono/services/billing/app/Client.php", client);
    fixture.write("mono/services/billing/tests/OutOfScope.php", client);
    fixture.commit_repo("mono");

    let report = fixture.simulate(
        "GET",
        "/customers/7",
        &["--change", "remove-response-field", "--field", "fullName"],
        2,
    );
    let finding = &report["findings"][0];
    assert_eq!(finding["change"]["previous_type"], "string");
    assert_eq!(
        finding["producer_evidence"]["file"],
        "services/api/src/server.ts"
    );
    assert_eq!(consumer_repos(finding), BTreeSet::from(["billing"]));
    let consumers = finding["consumers"].as_array().unwrap();
    assert_eq!(consumers.len(), 1);
    assert_eq!(
        consumers[0]["evidence"]["file"],
        "services/billing/app/Client.php"
    );

    let request = fixture.simulate(
        "GET",
        "/customers/7",
        &[
            "--change",
            "add-required-param",
            "--location",
            "header",
            "--name",
            "X-Tenant",
            "--type",
            "string",
        ],
        2,
    );
    assert_eq!(request["findings"][0]["producer_evidence"]["line"], 3);
}

#[test]
fn request_additions_use_route_evidence_without_an_operation_contract() {
    let fixture = Fixture::openapi();
    fixture.write(
        "laine.toml",
        &CONFIG.replace(
            "openapi = \"openapi.yaml\"\nbase_urls = [\"http://api\"]",
            "base_urls = [\"http://api\"]\n[services.routes]\nframework = \"express\"\nfiles = [\"server.ts\"]",
        ),
    );
    fixture.write(
        "api/server.ts",
        "import express from 'express';\nconst app = express();\napp.post('/customers/:id', (_req, res) => res.json({}));\n",
    );
    fixture.git("api", &["add", "server.ts"]);
    let report = fixture.simulate(
        "POST",
        "/customers/42",
        &[
            "--producer-revision",
            "STAGED",
            "--change",
            "add-required-request-field",
            "--field",
            "tenant",
            "--type",
            "string",
        ],
        2,
    );
    assert_eq!(report["base_rev"], "STAGED");
    assert_eq!(report["head_rev"], "STAGED");
    let evidence = &report["findings"][0]["producer_evidence"];
    assert_eq!(evidence["file"], "server.ts");
    assert_eq!(evidence["line"], 3);
}

#[test]
fn invalid_cli_flags_return_usage_errors() {
    let fixture = Fixture::new();
    let invalid: &[&[&str]] = &[
        &["--change", "no-such-change"],
        &["--change", "remove-endpoint", "--field", "fullName"],
        &["--change", "remove-endpoint", "--status-code", "200"],
        &["--change", "remove-response-field"],
        &["--change", "remove-response-field", "--field", " "],
        &[
            "--change",
            "change-response-field-type",
            "--field",
            "fullName",
        ],
        &[
            "--change",
            "make-response-field-optional",
            "--field",
            "fullName",
            "--to",
            "string",
        ],
        &[
            "--change",
            "add-required-request-field",
            "--field",
            "tenant",
        ],
        &[
            "--change",
            "add-required-request-field",
            "--field",
            "tenant",
            "--type",
            "",
        ],
        &[
            "--change",
            "add-required-request-field",
            "--field",
            "tenant",
            "--type",
            "string",
            "--name",
            "x",
        ],
        &[
            "--change",
            "add-required-param",
            "--location",
            "body",
            "--name",
            "x",
            "--type",
            "string",
        ],
        &[
            "--change",
            "add-required-param",
            "--location",
            "header",
            "--name",
            "",
            "--type",
            "string",
        ],
        &[
            "--change",
            "add-required-param",
            "--name",
            "x",
            "--type",
            "string",
        ],
    ];
    for flags in invalid {
        let report = fixture.simulate("GET", "/customers/42", flags, 64);
        assert_eq!(report["diagnostics"][0]["code"], "invalid_arguments");
    }
    let bad_method = fixture.simulate("CONNECT", "/", &["--change", "remove-endpoint"], 64);
    assert_eq!(bad_method["diagnostics"][0]["code"], "invalid_arguments");
    let bad_path = fixture.simulate("GET", " ", &["--change", "remove-endpoint"], 64);
    assert_eq!(bad_path["diagnostics"][0]["code"], "invalid_arguments");
    let terminal = fixture
        .laine()
        .args([
            "simulate",
            "--method",
            "GET",
            "--path",
            "/",
            "--change",
            "remove-response-field",
        ])
        .output()
        .unwrap();
    assert_eq!(terminal.status.code(), Some(64));
    assert!(
        String::from_utf8(terminal.stderr)
            .unwrap()
            .contains("--field is required")
    );
}

#[test]
fn mcp_discovery_parity_validation_and_server_defaults() {
    let fixture = Fixture::openapi();
    let flags = ["--change", "remove-response-field", "--field", "fullName"];
    let raw = fixture.simulate("GET", "/customers/42", &flags, 2);
    let mut private_flags = flags.to_vec();
    private_flags.push("--no-snippets");
    let private = fixture.simulate("GET", "/customers/42", &private_flags, 2);
    assert!(
        !raw["findings"][0]["consumers"][0]["evidence"]["snippet"]
            .as_str()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        private["findings"][0]["consumers"][0]["evidence"]["snippet"],
        ""
    );

    let arguments = json!({
        "service": "api", "method": "GET", "path": "/customers/42",
        "change": "remove-response-field", "field": "fullName",
        "no_cache": false, "no_snippets": false
    });
    let call = |id, arguments: Value| {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "laine_simulate_change", "arguments": arguments}
        })
    };
    let replies = fixture.mcp(&[
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        call(3, arguments.clone()),
    ]);
    assert_eq!(replies.len(), 3);
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-03-26");
    let tool = replies[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "laine_simulate_change")
        .unwrap();
    assert_eq!(
        tool["annotations"],
        json!({
            "readOnlyHint": true, "destructiveHint": false,
            "idempotentHint": true, "openWorldHint": false
        })
    );
    assert_eq!(tool["inputSchema"]["additionalProperties"], false);
    assert_eq!(tool["inputSchema"]["oneOf"].as_array().unwrap().len(), 6);
    let result = &replies[2]["result"];
    assert_eq!(result["structuredContent"], private);
    assert_eq!(result["isError"], false);
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("## Laine Impact Analysis")
    );
    assert!(!fixture.0.join("cache.sqlite3").exists());

    let mut invalid = Vec::new();
    for (key, replacement) in [
        ("field", json!(" ")),
        ("path", json!("")),
        ("status_code", Value::Null),
        ("type", json!("string")),
        ("unknown", json!(true)),
    ] {
        let mut args = arguments.clone();
        args[key] = replacement;
        invalid.push(args);
    }
    invalid.extend([
        json!({"method": "GET", "path": "/", "change": "remove-response-field"}),
        json!({"method": "GET", "path": "/", "change": "remove-endpoint", "status_code": "200"}),
        json!({"method": "GET", "path": "/", "change": "add-required-param", "location": "path", "type": "string", "name": "id"}),
        json!({"method": "GET", "path": "/", "change": "add-required-param", "location": "query", "type": "string", "name": ""}),
    ]);
    let requests: Vec<_> = invalid
        .into_iter()
        .zip(4..)
        .map(|(args, id)| call(id, args))
        .collect();
    let replies = fixture.mcp(&requests);
    assert_eq!(replies.len(), requests.len());
    for (reply, request) in replies.iter().zip(requests) {
        assert_eq!(reply["id"], request["id"]);
        assert_eq!(reply["error"]["code"], -32602);
    }
}
