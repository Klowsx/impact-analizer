use std::fs;
use std::path::PathBuf;
use std::process::Command;

use laine_core::model::{AnalysisReport, Confidence, ContractChange, ExtractionFailure};

const CACHE_FILE: &str = "php-consumers.sqlite3";
const CONFIG: &str = r#"version = 1
cache_path = "php-consumers.sqlite3"

[[services]]
name = "api"
path = "api"
openapi = "openapi.yaml"
base_urls = ["https://api.example.test"]

[[services]]
name = "billing"
path = "consumer"
"#;

const OPENAPI: &str = r#"openapi: 3.0.3
paths:
  /orders:
    get:
      responses:
        '200':
          description: order
          content:
            application/json:
              schema:
                type: object
                properties:
                  legacy: {type: string}
                  total: {type: number}
    post:
      parameters:
        - {in: query, name: region, schema: {type: string}}
        - {in: header, name: X-Revision, schema: {type: integer}}
      requestBody:
        content:
          application/json:
            schema:
              type: object
              properties:
                currency: {type: string}
      responses:
        '201': {description: created}
"#;

struct Workspace(PathBuf);

impl Workspace {
    // Create independent producer and consumer checkouts with a breaking producer revision.
    fn new(name: &str) -> Self {
        Self::with_contract(name, OPENAPI)
    }

    // Use the supplied baseline contract to exercise different request methods.
    fn with_contract(name: &str, openapi: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("laine-e2e-php-{}-{name}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let workspace = Self(dir);
        workspace.write("laine.toml", CONFIG);
        workspace.write("api/openapi.yaml", openapi);
        workspace.git("api", &["init", "-b", "main"]);
        workspace.commit("api", "test(fixtures): establish producer baseline");
        workspace.git("api", &["checkout", "-b", "changed"]);
        let changed = openapi
            .replace("                  legacy: {type: string}\n", "")
            .replace("total: {type: number}", "total: {type: string}")
            .replace("name: region,", "name: region, required: true,")
            .replace("name: X-Revision,", "name: X-Revision, required: true,")
            .replace(
                "              properties:\n                currency:",
                "              required: [currency]\n              properties:\n                currency:",
            );
        workspace.write("api/openapi.yaml", &changed);
        workspace.commit("api", "test(fixtures): change the order contract");
        workspace.git("api", &["checkout", "main"]);
        fs::create_dir(workspace.0.join("consumer")).unwrap();
        workspace.git("consumer", &["init", "-b", "main"]);
        workspace
    }

    // Write source or workspace configuration relative to the temporary directory.
    fn write(&self, path: &str, contents: &str) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    // Run Git with an isolated fixture identity for all test commits.
    fn git(&self, repo: &str, args: &[&str]) {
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
    }

    // Save a fixture revision, including newly created source files.
    fn commit(&self, repo: &str, message: &str) {
        self.git(repo, &["add", "."]);
        self.git(repo, &["commit", "-m", message]);
    }

    // Analyze snapshot differences through the real CLI using a private cache and registry.
    fn analyze(&self, head: &str, flags: &[&str], expected_status: i32) -> AnalysisReport {
        let output = Command::new(env!("CARGO_BIN_EXE_laine"))
            .current_dir(&self.0)
            .env("LAINE_HOME", self.0.join("state"))
            .args([
                "analyze",
                "--config",
                "laine.toml",
                "--repo",
                "api",
                "--base",
                "main",
                "--head",
                head,
                "--format=json",
            ])
            .args(flags)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(expected_status), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

impl Drop for Workspace {
    // Clean up fixture checkouts even if an assertion fails.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// Keep evidence assertions tied to a single expected source file and line.
fn assert_confirmed_finding(
    report: &AnalysisReport,
    matches_change: impl Fn(&ContractChange) -> bool,
    file: &str,
    line: usize,
    snippet: &str,
) {
    let finding = report
        .findings
        .iter()
        .find(|finding| matches_change(&finding.change))
        .unwrap_or_else(|| panic!("Expected change in {:?}", report.findings));
    assert_eq!(finding.consumers.len(), 1, "{finding:?}");
    let consumer = &finding.consumers[0];
    assert_eq!(consumer.repo, "billing");
    assert_eq!(consumer.confidence, Confidence::Confirmed);
    assert_eq!(consumer.evidence.file, file);
    assert_eq!(consumer.evidence.line, line);
    assert_eq!(consumer.evidence.snippet, snippet);
}

// Check response reads and missing required body, query, and header arguments.
#[test]
fn laravel_pending_requests_report_response_and_request_breaks() {
    let workspace = Workspace::new("laravel");
    workspace.write(
        "consumer/app/orders.php",
        r#"<?php
use Illuminate\Support\Facades\Http;
$client = Http::baseUrl('https://api.example.test')
    ->withHeaders(['X-Tenant' => 'billing'])
    ->withQueryParameters(['page' => 1]);
$response = $client->get('/orders');
$legacy = $response->json('legacy');
$total = $response->json()['total'];
$client->post('/orders', ['note' => 'order']);
"#,
    );
    workspace.commit("consumer", "test(fixtures): add Laravel requests");
    let report = workspace.analyze("changed", &["--no-cache"], 2);
    assert_eq!(report.findings.len(), 5);
    assert_eq!(report.coverage.as_ref().unwrap().consumers.analyzed, 1);
    assert!(report.unresolved_calls.is_empty());
    let file = "app/orders.php";
    assert_confirmed_finding(
        &report,
        |change| matches!(change, ContractChange::ResponseFieldRemoved { field_path, .. } if field_path == "legacy"),
        file,
        7,
        "Response field: legacy",
    );
    assert_confirmed_finding(
        &report,
        |change| matches!(change, ContractChange::ResponseFieldTypeChanged { field_path, .. } if field_path == "total"),
        file,
        8,
        "Response field: total",
    );
    assert_confirmed_finding(
        &report,
        |change| matches!(change, ContractChange::RequestFieldAddedRequired { field_path, .. } if field_path == "currency"),
        file,
        9,
        r#"Incompatible HTTP body argument "currency""#,
    );
    for (location, name, line) in [("query", "region", 5), ("header", "X-Revision", 4)] {
        assert_confirmed_finding(
            &report,
            |change| matches!(change, ContractChange::RequiredParameterAdded { location: actual_location, name: actual_name, .. } if actual_location == location && actual_name == name),
            file,
            line,
            &format!(r#"Incompatible HTTP {location} argument "{name}""#),
        );
    }
}

// Check constructor-bound Guzzle calls and distinguish compatible options from typed mismatches.
#[test]
fn guzzle_json_reads_and_typed_request_options_reach_impact_analysis() {
    let workspace = Workspace::new("guzzle");
    workspace.write(
        "consumer/orders.php",
        r#"<?php
use GuzzleHttp\Client;
class Orders {
    public function __construct() {
        $this->client = new Client(['base_uri' => 'https://api.example.test']);
    }
    public function run() {
        $response = $this->client->get('/orders');
        $body = json_decode($response->getBody()->getContents(), true);
        $value = $body['legacy'];
        $this->client->post('/orders', [
            'json' => ['currency' => 'USD'],
            'query' => ['region' => 42],
            'headers' => ['x-revision' => '42'],
        ]);
        $this->client->request('POST', '/orders', [
            'json' => ['currency' => 3],
            'query' => [],
            'headers' => ['X-Revision' => 'old'],
        ]);
    }
}
"#,
    );
    workspace.commit("consumer", "test(fixtures): add Guzzle requests");
    let report = workspace.analyze("changed", &[], 2);
    assert!(report.unresolved_calls.is_empty());
    let file = "orders.php";
    assert_confirmed_finding(
        &report,
        |change| matches!(change, ContractChange::ResponseFieldRemoved { field_path, .. } if field_path == "legacy"),
        file,
        10,
        "Response field: legacy",
    );
    for (location, name, line) in [
        ("body", "currency", 17),
        ("query", "region", 18),
        ("header", "X-Revision", 19),
    ] {
        assert_confirmed_finding(
            &report,
            |change| match change {
                ContractChange::RequestFieldAddedRequired { field_path, .. } => {
                    location == "body" && field_path == name
                }
                ContractChange::RequiredParameterAdded {
                    location: actual_location,
                    name: actual_name,
                    ..
                } => actual_location == location && actual_name == name,
                _ => false,
            },
            file,
            line,
            &format!(r#"Incompatible HTTP {location} argument "{name}""#),
        );
    }
}

// Check scoped configs and source changes across committed, staged, and worktree snapshots.
#[test]
fn scoped_php_config_changes_invalidate_cached_php_in_each_snapshot() {
    let workspace = Workspace::new("config");
    workspace.write(
        "laine.toml",
        &format!(
            "{CONFIG}subdir = \"apps/billing-php\"\ninclude = [\"apps/billing-php/app/**\", \"apps/billing-php/config/*.php\", \"packages/shared/**\"]\n\n[policy]\nfail_on = \"high\"\n"
        ),
    );
    let config = "apps/billing-php/config/services.php";
    let source = "apps/billing-php/app/orders.php";
    for file in [
        source,
        "apps/shipping/app/orders.php",
        "apps/billing-php/ignored/orders.php",
        "apps/billing-php/app/.idea/orders.php",
        "apps/billing-php/app/vendor/orders.php",
        "apps/billing-php/app/storage/orders.php",
        "apps/billing-php/app/node_modules/orders.php",
        "apps/billing-php/app/bootstrap/cache/orders.php",
        "apps/billing-php/app/public/orders.php",
        "apps/billing-php/app/dist/orders.php",
        "apps/billing-php/app/build/orders.php",
    ] {
        workspace.write(
            &format!("consumer/{file}"),
            "<?php\n$res = Http::baseUrl(config('services.api.url'))->get('/orders');\n$res->json('legacy');\n",
        );
    }
    let original =
        "<?php return ['api' => ['url' => env('BILLING_URL', 'https://api.example.test')]];";
    let changed = original.replace("https://api.example.test", "https://other.example.test");
    workspace.write(&format!("consumer/{config}"), original);
    workspace.write("consumer/config/services.php", &changed);
    workspace.write("consumer/packages/shared/config/services.php", &changed);
    workspace.commit(
        "consumer",
        "test(fixtures): add scoped Laravel configuration",
    );

    for flags in [
        &[][..],
        &["--consumer-revision=staged"],
        &["--consumer-revision=worktree"],
    ] {
        let report = workspace.analyze("changed", flags, 2);
        assert_confirmed_finding(
            &report,
            |change| matches!(change, ContractChange::ResponseFieldRemoved { .. }),
            source,
            3,
            "Response field: legacy",
        );
        assert_eq!(report.coverage.as_ref().unwrap().consumers.analyzed, 3);
        assert!(report.unresolved_calls.is_empty());
    }

    workspace.write(&format!("consumer/{config}"), &changed);
    let worktree = workspace.analyze("changed", &["--consumer-revision=worktree"], 0);
    assert!(worktree.unresolved_calls.is_empty());
    assert!(
        worktree
            .findings
            .iter()
            .all(|finding| finding.consumers.is_empty())
    );
    let staged = workspace.analyze("changed", &["--consumer-revision=staged"], 2);
    assert!(staged.unresolved_calls.is_empty());
    workspace.git("consumer", &["add", config]);
    let staged = workspace.analyze("changed", &["--consumer-revision=staged"], 0);
    assert!(staged.unresolved_calls.is_empty());
    assert!(
        staged
            .findings
            .iter()
            .all(|finding| finding.consumers.is_empty())
    );

    workspace.commit("consumer", "test(fixtures): replace the Laravel config URL");
    let cached = workspace.analyze("changed", &[], 0);
    assert!(cached.unresolved_calls.is_empty());
    assert!(
        cached
            .findings
            .iter()
            .all(|finding| finding.consumers.is_empty())
    );
    let uncached = workspace.analyze("changed", &["--no-cache"], 0);
    assert_eq!(cached.unresolved_calls, uncached.unresolved_calls);
    assert_eq!(cached.findings, uncached.findings);
}

// Check unresolved-call policy, cache bytes, and public evidence from cold and warm runs.
#[test]
fn custom_client_and_dynamic_url_preserve_evidence_without_caching_source() {
    const SECRET: &str = "PHP_SQLITE_SECRET_SENTINEL_294C51F8";
    const PASSWORD: &str = "SECRET_PHP_CONFIG_USERINFO_294C51F8";
    const TOKEN: &str = "SECRET_PHP_CONFIG_TOKEN_294C51F8";
    const FRAGMENT: &str = "SECRET_PHP_CONFIG_FRAGMENT_294C51F8";
    const NON_URL: &str = "SECRET_PHP_CONFIG_VALUE_294C51F8";
    const FILESYSTEM: &str = "SECRET_PHP_CONFIG_FILESYSTEM_294C51F8";
    const ROUTE_QUERY: &str = "SECRET_PHP_CONFIG_ROUTE_QUERY_294C51F8";
    let workspace = Workspace::new("privacy");
    let config = format!(
        "{CONFIG}\n[[clients]]\nconsumer_service = \"billing\"\ncallee = \"apiClient.fetch\"\ntarget_service = \"api\"\npath_prefix = \"/orders\"\n"
    );
    workspace.write("laine.toml", &config);
    workspace.write(
        "consumer/config/services.php",
        &format!(
            "<?php return [
    'api' => ['url' => env('BILLING_URL', 'https://user:{PASSWORD}@api.example.test?token={TOKEN}#{FRAGMENT}')],
    'secret' => '{NON_URL}',
    'storage' => ['path' => '/var/lib/{FILESYSTEM}'],
    'prefix' => '/orders?token={ROUTE_QUERY}',
];"
        ),
    );
    workspace.write(
        "consumer/orders.php",
        &format!(
            "<?php\n$custom = $apiClient->fetch('/');\n$custom->json('legacy'); // {SECRET}\n$res = Http::baseUrl(config('services.api.url'))->get('/orders?token={SECRET}');\n$res->json('total');\nHttp::get(dynamic_url('{SECRET}'));\nHttp::get('/orders');\nHttp::baseUrl(env('UNMAPPED_URL'))->get('/orders');\nHttp::get('https://external.example.test/status');\n"
        ),
    );
    workspace.commit("consumer", "test(fixtures): add custom and dynamic clients");

    let report = workspace.analyze("changed", &[], 2);
    assert_confirmed_finding(
        &report,
        |change| matches!(change, ContractChange::ResponseFieldRemoved { .. }),
        "orders.php",
        3,
        "Response field: legacy",
    );
    assert_confirmed_finding(
        &report,
        |change| matches!(change, ContractChange::ResponseFieldTypeChanged { .. }),
        "orders.php",
        5,
        "Response field: total",
    );
    assert_eq!(report.unresolved_calls.len(), 3);
    for (call, (line, reason)) in report.unresolved_calls.iter().zip([
        (6, "dynamic URL expression cannot be resolved statically"),
        (7, "relative URL on HTTP client without static base_url"),
        (
            8,
            "unmapped environment variable (configure under [env] in laine.toml)",
        ),
    ]) {
        assert_eq!(call.evidence.line, line);
        assert_eq!(call.evidence.snippet, "Unresolved HTTP call");
        assert_eq!(call.reason, reason);
    }

    let redacted = workspace.analyze("changed", &["--no-snippets"], 2);
    assert!(
        redacted.findings[0].consumers[0]
            .evidence
            .snippet
            .is_empty()
    );
    assert!(redacted.unresolved_calls[0].evidence.snippet.is_empty());
    let warm = workspace.analyze("changed", &[], 2);
    assert_eq!(warm.findings, report.findings);
    assert_eq!(warm.unresolved_calls, report.unresolved_calls);

    let cache = fs::read(workspace.0.join(CACHE_FILE)).unwrap();
    assert!(
        cache
            .windows(b"php_config".len())
            .any(|window| window == b"php_config")
    );
    assert!(
        cache
            .windows(b"orders.php".len())
            .any(|window| window == b"orders.php")
    );
    for sentinel in [
        SECRET,
        PASSWORD,
        TOKEN,
        FRAGMENT,
        NON_URL,
        FILESYSTEM,
        ROUTE_QUERY,
    ] {
        assert!(
            !cache
                .windows(sentinel.len())
                .any(|window| window == sentinel.as_bytes()),
            "Unexpected private fixture value in SQLite: {sentinel}"
        );
    }

    workspace.analyze("main", &[], 0);
    workspace.write(
        "laine.toml",
        &format!("{config}\n[policy]\nfail_on_unresolved = true\n"),
    );
    let blocked = workspace.analyze("main", &[], 2);
    assert!(blocked.findings.is_empty());
    assert_eq!(blocked.unresolved_calls.len(), 3);
}

// Static external requests pass strict unresolved-call policy through the CLI.
#[test]
fn external_php_urls_do_not_trigger_unresolved_policy() {
    let workspace = Workspace::new("external");
    workspace.write(
        "laine.toml",
        &format!("{CONFIG}\n[policy]\nfail_on_unresolved = true\n"),
    );
    workspace.write(
        "consumer/orders.php",
        "<?php\nHttp::get('https://external.example.test/status');\n",
    );
    workspace.commit("consumer", "test(fixtures): add an external request");
    let report = workspace.analyze("main", &[], 0);
    assert!(report.findings.is_empty());
    assert!(report.unresolved_calls.is_empty());
}

// Callback response reads retain their source lines and DELETE arguments satisfy body contracts.
#[test]
fn laravel_callbacks_and_delete_bodies_reach_impact_analysis() {
    let workspace = Workspace::with_contract(
        "callback-delete",
        &OPENAPI.replace("    post:", "    delete:"),
    );
    workspace.write(
        "consumer/orders.php",
        r#"<?php
// UTF-8 evidence line: café
collect($ids)->each(function ($id) {
    $response = Http::get('https://api.example.test/orders');
    $response->json('legacy');
});
$response->json('legacy');
Http::delete('https://api.example.test/orders', ['currency' => 'USD']);
Http::delete('https://api.example.test/orders', ['currency' => 42]);
"#,
    );
    workspace.commit(
        "consumer",
        "test(fixtures): add callback and DELETE requests",
    );
    let report = workspace.analyze("changed", &["--no-cache"], 2);
    assert!(report.unresolved_calls.is_empty());
    assert_confirmed_finding(
        &report,
        |change| matches!(change, ContractChange::ResponseFieldRemoved { .. }),
        "orders.php",
        5,
        "Response field: legacy",
    );
    assert_confirmed_finding(
        &report,
        |change| matches!(change, ContractChange::RequestFieldAddedRequired { field_path, .. } if field_path == "currency"),
        "orders.php",
        9,
        r#"Incompatible HTTP body argument "currency""#,
    );
}

// Report incomplete PHP extraction while retaining earlier complete statements.
#[test]
fn php_parse_failure_is_included_in_consumer_coverage() {
    let workspace = Workspace::new("coverage");
    workspace.write(
        "consumer/orders.php",
        "<?php\nHttp::get('https://api.example.test/orders')->json('legacy');\nif (\n",
    );
    workspace.commit("consumer", "test(fixtures): add incomplete PHP source");
    let report = workspace.analyze("changed", &[], 2);
    let coverage = report.coverage.as_ref().unwrap().consumers;
    assert_eq!(coverage.discovered, 1);
    assert_eq!(coverage.read, 1);
    assert_eq!(coverage.analyzed, 0);
    assert_eq!(coverage.failed, 1);
    assert!(report.diagnostics.iter().any(|finding| {
        finding.file == "orders.php" && finding.code == ExtractionFailure::FileParseFailed
    }));
    assert_confirmed_finding(
        &report,
        |change| matches!(change, ContractChange::ResponseFieldRemoved { .. }),
        "orders.php",
        2,
        "Response field: legacy",
    );
}
