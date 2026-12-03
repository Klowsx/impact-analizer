use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use laine_cli::engine::{AnalyzeRequest, run_analysis_with_options};
use laine_cli::report::{render_markdown, render_terminal};
use laine_core::config::{RouteFramework, WorkspaceConfig};
use laine_core::model::{
    AnalysisReport, Confidence, ContractChange, DiscrepancyKind, EndpointConsumersReport,
    ExtractionFailure, ExtractionStage, ProducerEvidence,
};
use serde_json::Value;

const APP: &str = r#"import fastify from 'fastify';
import usersPlugin from '@api/users';
const app = fastify();
app.register(usersPlugin, { prefix: '/v1' });
"#;

const PLUGIN: &str = r#"import type { FastifyInstance } from 'fastify';
import { Type } from '@sinclair/typebox';
import { UserResponse } from '@api/user-schema';

export default async function usersPlugin(app: FastifyInstance) {
    app.post('/users', { schema: {
        body: Type.Object({ email: Type.String() }),
        querystring: Type.Object({ search: Type.Optional(Type.String()) }),
        response: { 200: UserResponse },
    } }, async () => ({}));
}
"#;

const USER_SCHEMA: &str = r#"import { Type } from '@sinclair/typebox';
export const UserResponse = Type.Object({
    fullName: Type.String(),
    score: Type.Number(),
});
"#;

const CLIENT: &str = r#"export async function readUser() {
    const response = await fetch('http://api/v1/users', { method: 'POST', body: JSON.stringify({ email: 'user@example.test' }) });
    const user = await response.json();
    return [user.fullName, user.score];
}
fetch('http://api/v1/users?limit=2', { method: 'POST', body: JSON.stringify({ email: 'user@example.test', tenant: 'acme' }) });
"#;

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    // Crea repositorios aislados y escribe la configuración del productor.
    fn new(options: &str, route_options: &str) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("laine-fastify-{}-{stamp}-{id}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let fixture = Self { root };
        for repo in ["api", "web"] {
            let path = fixture.root.join(repo);
            fs::create_dir(&path).unwrap();
            git(&path, &["init", "-b", "main"]);
        }
        fixture.write("web/client.ts", CLIENT);
        fixture.commit("web");
        fixture.write(
            "laine.toml",
            &format!(
                r#"version = 1
cache_path = "cache.sqlite3"

[[services]]
name = "api"
path = "api"
base_urls = ["http://api"]
{options}
[services.routes]
framework = "fastify"
{route_options}

[[services]]
name = "web"
path = "web"
"#
            ),
        );
        fixture
    }

    // Writes a Git-relative fixture file, creating its parent directories.
    fn write(&self, file: &str, contents: &str) {
        let path = self.root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    // Stores the current producer or consumer files as a committed snapshot.
    fn commit(&self, repo: &str) {
        let path = self.root.join(repo);
        git(&path, &["add", "."]);
        git(
            &path,
            &["commit", "--no-gpg-sign", "-m", "test: record fixture"],
        );
    }

    // Compares the producer's last commit with its current files.
    fn analyze(&self) -> AnalysisReport {
        run_analysis_with_options(
            &AnalyzeRequest {
                config_path: self.root.join("laine.toml"),
                target_repo: "api".into(),
                base_rev: "HEAD".into(),
                head_rev: "WORKTREE".into(),
            },
            true,
        )
        .unwrap()
    }

    // Ejecuta Laine con un registro aislado y comprueba que termine correctamente.
    fn cli(&self, args: &[&str]) -> String {
        self.cli_with_status(args, 0)
    }

    // Ejecuta Laine y compara su código de salida con el esperado.
    fn cli_with_status(&self, args: &[&str], expected_status: i32) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_laine"))
            .current_dir(&self.root)
            .env("LAINE_HOME", self.root.join("state"))
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(expected_status),
            "{args:?}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }
}

impl Drop for Fixture {
    // Removes temporary repositories and cache files even if an assertion fails.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

// Uses a test identity for Git without editing the local or global configuration.
fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Laine Test",
            "-c",
            "user.email=test@laine.local",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
}

// Checks exact code provenance and confirms that Fastify provides no JSON Pointer.
fn assert_code_evidence(evidence: &ProducerEvidence, file: &str, line: usize, column: usize) {
    assert_eq!(evidence.file, file);
    assert_eq!(evidence.line, Some(line));
    assert_eq!(evidence.json_pointer, None);
    let span = evidence.span.as_ref().expect("Fastify source span");
    assert_eq!((span.line, span.column), (line, column));
}

// Resolve mounted TypeBox schemas through a service-local tsconfig and an included package.
#[test]
fn reports_code_first_response_and_request_breaks_with_ts_callers() {
    let fixture = Fixture::new(
        r#"subdir = "apps/api"
include = ["apps/api/**", "packages/schemas/**"]"#,
        r#"files = ["src/users.ts"]"#,
    );
    let schema_file = "packages/schemas/user-schema.ts";
    let plugin_file = "apps/api/src/users.ts";
    fixture.write("api/apps/api/src/app.ts", APP);
    fixture.write(
        "api/apps/api/tsconfig.json",
        r#"{"extends":"../../tsconfig.base.json"}"#,
    );
    fixture.write(
        "api/tsconfig.base.json",
        r#"{"compilerOptions":{"paths":{"@api/users":["apps/api/src/users.ts"],"@api/user-schema":["packages/schemas/user-schema.ts"]}}}"#,
    );
    fixture.write(&format!("api/{plugin_file}"), PLUGIN);
    fixture.write(&format!("api/{schema_file}"), USER_SCHEMA);
    fixture.write("api/apps/sibling/broken.ts", "const broken = ;");
    fixture.commit("api");
    fixture.write(
        &format!("api/{schema_file}"),
        &USER_SCHEMA
            .replace("    fullName: Type.String(),\n", "")
            .replace("Type.Number()", "Type.String()"),
    );
    fixture.write(
        &format!("api/{plugin_file}"),
        &PLUGIN
            .replace(
                "email: Type.String()",
                "email: Type.String(), tenant: Type.String()",
            )
            .replace(
                "search: Type.Optional",
                "limit: Type.Number(), search: Type.Optional",
            ),
    );

    let report = fixture.analyze();
    assert!(
        report.coverage.as_ref().unwrap().complete,
        "{:?}",
        report.diagnostics
    );
    assert_eq!(report.findings.len(), 4, "{:?}", report.findings);
    for finding in &report.findings {
        assert_eq!(finding.change.endpoint().normalized_path, "/v1/users");
        assert_eq!(finding.consumers.len(), 1, "{finding:?}");
        let consumer = &finding.consumers[0];
        assert_eq!(consumer.repo, "web");
        assert_eq!(consumer.evidence.file, "client.ts");
        assert_eq!(consumer.confidence, Confidence::Confirmed);
        match &finding.change {
            ContractChange::ResponseFieldRemoved { field_path, .. } => {
                assert_eq!(field_path, "fullName");
                assert_code_evidence(&finding.producer_evidence, schema_file, 3, 5);
            }
            ContractChange::ResponseFieldTypeChanged {
                field_path,
                previous_type,
                new_type,
                ..
            } => {
                assert_eq!(field_path, "score");
                assert_eq!(
                    (previous_type.as_str(), new_type.as_str()),
                    ("number", "string")
                );
                assert_code_evidence(&finding.producer_evidence, schema_file, 4, 12);
                assert_code_evidence(
                    finding.producer_evidence_comparison.as_ref().unwrap(),
                    schema_file,
                    3,
                    12,
                );
            }
            ContractChange::RequestFieldAddedRequired { field_path, .. } => {
                assert_eq!(field_path, "tenant");
                assert_eq!(finding.producer_evidence.line, Some(7));
                assert_eq!(finding.producer_evidence.file, plugin_file);
                assert!(consumer.evidence.snippet.contains("body argument"));
                assert_eq!(consumer.evidence.line, 2);
            }
            ContractChange::RequiredParameterAdded { location, name, .. } => {
                assert_eq!((location.as_str(), name.as_str()), ("query", "limit"));
                assert_eq!(finding.producer_evidence.line, Some(8));
                assert_eq!(finding.producer_evidence.file, plugin_file);
                assert!(consumer.evidence.snippet.contains("query argument"));
                assert_eq!(consumer.evidence.line, 2);
            }
            change => panic!("unexpected change: {change:?}"),
        }
    }
    for output in [render_terminal(&report, 0), render_markdown(&report)] {
        assert!(output.contains(&format!("{schema_file}:3")));
        assert!(!output.contains(" ()"), "{output}");
    }

    let output = fixture.cli(&[
        "consumers",
        "--service",
        "api",
        "--method",
        "POST",
        "--path",
        "/v1/users",
        "--field",
        "fullName",
        "--format",
        "json",
    ]);
    let catalog: EndpointConsumersReport = serde_json::from_str(&output).unwrap();
    assert!(catalog.in_catalog);
    assert_code_evidence(
        catalog.producer_evidence.as_ref().unwrap(),
        plugin_file,
        6,
        5,
    );
    assert_eq!(catalog.consumers.len(), 1);
    assert_eq!(catalog.consumers[0].confidence, Confidence::Confirmed);
}

// Attribute a removed route to the plugin when its mount moves to another URL.
#[test]
fn detects_a_changed_plugin_prefix_once() {
    let fixture = Fixture::new("", "");
    let app = APP.replace("@api/users", "./users");
    fixture.write("api/app.ts", &app);
    fixture.write(
        "api/users.ts",
        "export default async function usersPlugin(app) {\n    app.post('/users', async () => ({}));\n}\n",
    );
    fixture.commit("api");
    fixture.write("api/app.ts", &app.replace("'/v1'", "'/v2'"));

    let report = fixture.analyze();
    let [finding] = report.findings.as_slice() else {
        panic!("expected one removal: {:?}", report.findings);
    };
    assert!(
        matches!(&finding.change, ContractChange::EndpointRemoved { endpoint } if endpoint.normalized_path == "/v1/users")
    );
    assert_code_evidence(&finding.producer_evidence, "users.ts", 2, 5);
    assert!(
        finding
            .consumers
            .iter()
            .any(|consumer| consumer.confidence == Confidence::Confirmed)
    );
}

// Compare Zod provider schemas and plain JSON Schema literals in one producer.
#[test]
fn diffs_zod_and_json_schema_responses() {
    let fixture = Fixture::new("", "");
    let app = r#"import fastify from 'fastify';
import { z } from 'zod';
import type { ZodTypeProvider } from 'fastify-type-provider-zod';
const app = fastify();
app.withTypeProvider<ZodTypeProvider>().get('/zod', {
    schema: { response: { 200: z.object({ count: z.number() }) } },
}, async () => ({}));
app.get('/literal', { schema: { response: { 200: {
    type: 'object', required: ['name'], properties: { name: { type: 'string' } },
} } } }, async () => ({}));
"#;
    fixture.write("api/app.ts", app);
    fixture.commit("api");
    fixture.write(
        "api/app.ts",
        &app.replace("z.number()", "z.string()").replace(
            "required: ['name'], properties: { name: { type: 'string' } }",
            "properties: {}",
        ),
    );

    let report = fixture.analyze();
    assert!(
        report.coverage.unwrap().complete,
        "{:?}",
        report.diagnostics
    );
    assert_eq!(report.findings.len(), 2);
    assert!(report.findings.iter().any(|finding| matches!(
        &finding.change, ContractChange::ResponseFieldTypeChanged { endpoint, field_path, .. }
            if endpoint.normalized_path == "/zod" && field_path == "count"
    )));
    assert!(report.findings.iter().any(|finding| matches!(
        &finding.change, ContractChange::ResponseFieldRemoved { endpoint, field_path, .. }
            if endpoint.normalized_path == "/literal" && field_path == "name"
    )));
}

// Prefer OpenAPI field diffs while retaining Fastify route changes and drift.
#[test]
fn preserves_openapi_authority_and_reports_code_drift() {
    let fixture = Fixture::new(r#"openapi = "openapi.yaml""#, "");
    let app = r#"import fastify from 'fastify';
import { Type } from '@sinclair/typebox';
const app = fastify();
app.post('/v1/users', { schema: { response: { 200: Type.Object({
    fullName: Type.String(), score: Type.Number(),
}) } } }, async () => ({}));
app.get('/code-only', async () => ({}));
app.get('/removed', async () => ({}));
"#;
    let openapi = r#"openapi: 3.0.3
paths:
  /v1/users:
    post:
      responses:
        '200':
          description: User
          content:
            application/json:
              schema:
                type: object
                properties:
                  fullName: { type: string }
                  score: { type: number }
  /spec-only:
    get:
      responses: {}
"#;
    fixture.write("api/app.ts", app);
    fixture.write("api/openapi.yaml", openapi);
    fixture.commit("api");
    fixture.write(
        "api/app.ts",
        &app.replace(
            "fullName: Type.String(), score: Type.Number()",
            "score: Type.String()",
        )
        .replace("app.get('/removed', async () => ({}));\n", ""),
    );
    fixture.write(
        "api/openapi.yaml",
        &openapi.replace("                  fullName: { type: string }\n", ""),
    );

    let report = fixture.analyze();
    assert!(report.coverage.unwrap().complete);
    assert_eq!(report.findings.len(), 2, "{:?}", report.findings);
    let removed_field = report.findings.iter().find(|finding| matches!(
        &finding.change, ContractChange::ResponseFieldRemoved { field_path, .. } if field_path == "fullName"
    )).unwrap();
    assert_eq!(removed_field.producer_evidence.file, "openapi.yaml");
    assert!(removed_field.producer_evidence.json_pointer.is_some());
    assert!(report.findings.iter().any(|finding| matches!(
        &finding.change, ContractChange::EndpointRemoved { endpoint } if endpoint.normalized_path == "/removed"
    )));
    let drift: Vec<_> = report
        .discrepancies
        .iter()
        .map(|item| (item.endpoint.normalized_path.as_str(), &item.kind))
        .collect();
    assert_eq!(
        drift,
        [
            ("/code-only", &DiscrepancyKind::UndocumentedInOpenApi),
            ("/spec-only", &DiscrepancyKind::MissingInCode)
        ]
    );
}

// Comprueba que OpenAPI mantiene la cobertura aunque Fastify use un esquema dinámico.
#[test]
fn ignores_dynamic_fastify_schemas_when_openapi_is_authoritative() {
    let fixture = Fixture::new(r#"openapi = "openapi.yaml""#, "");
    let app = r#"const app = fastify();
app.addSchema(loadRuntimeSchema());
app.get('/users', { schema: { response: { 200: { $ref: 'users#' } } } }, handler);
"#;
    let openapi = r#"openapi: 3.0.3
paths:
  /users:
    get:
      responses:
        '200':
          description: Users
          content:
            application/json:
              schema:
                type: object
                properties:
                  name: { type: string }
                  age: { type: integer }
"#;
    fixture.write("api/app.ts", app);
    fixture.write("api/openapi.yaml", openapi);
    fixture.commit("api");
    fixture.write(
        "api/openapi.yaml",
        &openapi.replace("                  name: { type: string }\n", ""),
    );
    let report: AnalysisReport = serde_json::from_str(&fixture.cli_with_status(
        &["analyze", "--repo", "api", "--format", "json", "--no-cache"],
        2,
    ))
    .unwrap();
    assert!(report.coverage.unwrap().complete);
    assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
    assert!(report.discrepancies.is_empty());
    assert!(matches!(&report.findings[..], [finding]
        if finding.producer_evidence.file == "openapi.yaml"
            && matches!(&finding.change, ContractChange::ResponseFieldRemoved { field_path, .. }
                if field_path == "name")));

    let validate = || {
        serde_json::from_str::<Value>(&fixture.cli(&[
            "workspace",
            "validate",
            "--config",
            "laine.toml",
            "--format",
            "json",
        ]))
        .unwrap()
    };
    let validation = validate();
    assert!(
        validation["workspaces"][0]["issues"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{validation}"
    );

    // Un problema en la declaración de la ruta sigue afectando la cobertura.
    fixture.write(
        "api/app.ts",
        &app.replace("'/users'", "process.env.USERS_PATH"),
    );
    let report = fixture.analyze();
    assert!(!report.coverage.unwrap().complete);
    assert!(matches!(&report.diagnostics[..], [diagnostic]
        if diagnostic.code == ExtractionFailure::RouteDeclarationUnresolved
            && diagnostic.line == Some(3)));
    fixture.commit("api");
    let validation = validate();
    assert!(
        validation["workspaces"][0]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == "incomplete_route_extraction"),
        "{validation}"
    );
}

// Comprueba el contrato de una ruta auxiliar montada con prefijo y su diagnóstico sin montaje.
#[test]
fn analyzes_typed_helper_contracts_and_reports_lost_mounts() {
    let fixture = Fixture::new("", r#"files = ["users.ts"]"#);
    let app = r#"import { users } from './users';
const app = fastify();
app.register(users, { prefix: '/v1' });"#;
    let users = r#"import { z } from 'zod';
export const users: FastifyPluginAsync = async app => registerUsers(app);
function registerUsers(app: FastifyInstance) {
    app.get('/users', { schema: { response: { 200: z.object({
        email: z.string().email().trim().min(3).describe('User email'),
        age: z.number().int().min(0).max(150),
    }) } } }, handler);
}"#;
    fixture.write("api/app.ts", app);
    fixture.write("api/users.ts", users);
    fixture.commit("api");
    fixture.write(
        "api/users.ts",
        &users.replace("z.number().int().min(0).max(150)", "z.string()"),
    );

    let report = fixture.analyze();
    assert!(
        report.coverage.unwrap().complete,
        "{:?}",
        report.diagnostics
    );
    assert!(matches!(&report.findings[..], [finding]
        if matches!(&finding.change, ContractChange::ResponseFieldTypeChanged {
            endpoint, field_path, previous_type, new_type, ..
        } if endpoint.normalized_path == "/v1/users" && field_path == "age"
            && previous_type == "integer" && new_type == "string")));

    fixture.write("api/app.ts", "const app = fastify();");
    let report = fixture.analyze();
    assert!(!report.coverage.unwrap().complete);
    assert!(report.findings.is_empty(), "{:?}", report.findings);
    assert!(matches!(&report.diagnostics[..], [diagnostic]
        if diagnostic.file == "users.ts" && diagnostic.line == Some(4)
            && diagnostic.code == ExtractionFailure::RouteDeclarationUnresolved));
}

// Verifica que dos fixtures simultáneos tengan repositorios temporales distintos.
#[test]
fn creates_distinct_fixtures_in_parallel() {
    let fixtures = std::thread::scope(|scope| {
        let first = scope.spawn(|| Fixture::new("", ""));
        let second = scope.spawn(|| Fixture::new("", ""));
        (first.join().unwrap(), second.join().unwrap())
    });
    assert_ne!(fixtures.0.root, fixtures.1.root);
}

// Keep known route removals when a schema is dynamic and suppress uncertain mount removals.
#[test]
fn reports_incomplete_schemas_and_mounts_without_false_removals() {
    let fixture = Fixture::new("", "");
    let app = APP.replace("@api/users", "./users");
    let plugin = PLUGIN.replace("@api/user-schema", "./user-schema").replace(
        "    app.post",
        "    app.get('/removed', async () => ({}));\n    app.post",
    );
    fixture.write("api/app.ts", &app);
    fixture.write("api/users.ts", &plugin);
    fixture.write("api/user-schema.ts", USER_SCHEMA);
    fixture.commit("api");

    fixture.write(
        "api/users.ts",
        &plugin
            .replace("200: UserResponse", "200: loadRuntimeSchema()")
            .replace("    app.get('/removed', async () => ({}));\n", ""),
    );
    let schema = fixture.analyze();
    assert!(!schema.coverage.unwrap().complete);
    assert_eq!(schema.diagnostics.len(), 1);
    assert_eq!(schema.diagnostics[0].file, "users.ts");
    assert_eq!(schema.diagnostics[0].line, Some(9));
    assert_eq!(schema.diagnostics[0].stage, ExtractionStage::ProducerHead);
    assert_eq!(
        schema.diagnostics[0].code,
        ExtractionFailure::RouteDeclarationUnresolved
    );
    assert!(matches!(&schema.findings[..], [finding]
        if matches!(&finding.change, ContractChange::EndpointRemoved { endpoint } if endpoint.normalized_path == "/v1/removed")));

    fixture.write("api/users.ts", &plugin);
    fixture.write("api/app.ts", &app.replace("'/v1'", "process.env.PREFIX"));
    let mount = fixture.analyze();
    assert!(!mount.coverage.unwrap().complete);
    assert!(mount.findings.is_empty(), "{:?}", mount.findings);
    assert_eq!(mount.diagnostics.len(), 1);
    assert_eq!(mount.diagnostics[0].file, "app.ts");
    assert_eq!(mount.diagnostics[0].line, Some(4));
    assert_eq!(
        mount.diagnostics[0].code,
        ExtractionFailure::RouteDeclarationUnresolved
    );
}

// Detecta Fastify desde ambas secciones y valida el registro explícito por CLI.
#[test]
fn discovers_and_validates_fastify_workspaces() {
    let fixture = Fixture::new("", "");
    fixture.write("api/app.ts", "import fastify from 'fastify';\nconst app = fastify();\napp.get('/health', async () => ({}));\n");
    fixture.commit("api");
    for (manifest, config) in [
        (
            r#"{"dependencies":{"fastify":"^5"},"devDependencies":{"express":"^5"}}"#,
            "deps.toml",
        ),
        (r#"{"devDependencies":{"fastify":"^5"}}"#, "dev.toml"),
    ] {
        fixture.write("api/package.json", manifest);
        fixture.cli(&["init", "--scan", "--all", "--path", config]);
        let generated = WorkspaceConfig::load_from_path(&fixture.root.join(config)).unwrap();
        let api = generated.find_service("api").unwrap();
        assert_eq!(
            api.routes.as_ref().unwrap().framework,
            RouteFramework::Fastify
        );
        let output = fixture.cli(&[
            "workspace",
            "validate",
            "--config",
            config,
            "--format",
            "json",
        ]);
        let report: Value = serde_json::from_str(&output).unwrap();
        assert!(
            report["workspaces"][0]["issues"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{report}"
        );
    }
    fs::remove_file(fixture.root.join("api/package.json")).unwrap();
    fixture.cli(&[
        "repo",
        "add",
        "api",
        "--framework",
        "fastify",
        "--config",
        "manual.toml",
    ]);
    let output = fixture.cli(&[
        "consumers",
        "--config",
        "manual.toml",
        "--service",
        "api",
        "--method",
        "GET",
        "--path",
        "/health",
        "--format",
        "json",
    ]);
    let catalog: EndpointConsumersReport = serde_json::from_str(&output).unwrap();
    assert!(catalog.in_catalog);
    assert_code_evidence(catalog.producer_evidence.as_ref().unwrap(), "app.ts", 3, 1);
}
