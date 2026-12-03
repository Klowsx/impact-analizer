use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use laine_core::cache::{
    IndexCache, RetentionPolicy, compute_config_hash, fingerprint_json, stable_fingerprint,
};
use laine_core::config::WorkspaceConfig;
use laine_core::workspace::{
    discover_workspace_clients, inspect_repo_path, merge_workspace_config,
};
use serde_json::Value;

const CONFIG: &str = r#"version = 1
cache_path = "monorepo.sqlite3"

[[services]]
name = "api"
path = "monorepo"
subdir = "apps/api"
openapi = "openapi.yaml"
base_urls = ["https://api.example.test"]

[[services]]
name = "web"
path = "monorepo"
subdir = "apps/web"
include = ["apps/web/**", "packages/sdk/**"]

[[services]]
name = "admin"
path = "monorepo"
subdir = "apps/admin"
"#;

const OPENAPI: &str = r#"openapi: 3.0.3
info: { title: Monorepo API, version: "1" }
paths:
  /users:
    get:
      responses:
        '200': { description: Users }
  /health:
    get:
      responses:
        '200': { description: Status }
"#;

const ROOT_SERVICE: &str = r#"
[[services]]
name = "root"
path = "monorepo"
"#;

struct Monorepo {
    workspace: PathBuf,
    checkout: PathBuf,
}

impl Monorepo {
    // Set up a shared checkout with a web client that imports its HTTP instance through tsconfig.
    fn new(test: &str) -> Self {
        let workspace =
            std::env::temp_dir().join(format!("laine-monorepo-{}-{test}", std::process::id()));
        fs::create_dir(&workspace).unwrap();
        let fixture = Self {
            checkout: workspace.join("monorepo"),
            workspace,
        };
        fixture.write("laine.toml", CONFIG);
        for (file, content) in [
            ("apps/api/openapi.yaml", OPENAPI),
            (
                "apps/api/routes/api.php",
                "<?php\nRoute::get('/users', 'Users@index');\n",
            ),
            (
                "apps/web/tsconfig.json",
                r#"{"extends":"../../tsconfig.base.json"}"#,
            ),
            (
                "tsconfig.base.json",
                r#"{"compilerOptions":{"paths":{"@sdk/*":["packages/sdk/*"]}}}"#,
            ),
            (
                "apps/web/src/users.ts",
                "import { api } from '@sdk/client';\napi.get('/users');\n",
            ),
            (
                "apps/admin/src/health.ts",
                "fetch('https://api.example.test/health');\n",
            ),
            (
                "packages/sdk/client.ts",
                "import axios from 'axios';\nexport const api = axios.create({baseURL: 'https://api.example.test'});\n",
            ),
            (
                "packages/sdk/users.ts",
                "fetch('https://api.example.test/users');\n",
            ),
        ] {
            fixture.write(&format!("monorepo/{file}"), content);
        }
        fixture.git(&["init", "-b", "main"]);
        fixture.git(&["add", "."]);
        fixture.git(&["commit", "-m", "test: establish monorepo baseline"]);
        fixture
    }

    // Run Git with a test-only identity and leave the machine's Git configuration untouched.
    fn git(&self, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(&self.checkout)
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

    // Materialize a fixture file relative to the workspace.
    fn write(&self, file: &str, contents: &str) {
        let path = self.workspace.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    // Isolate the CLI's registry and run from a directory inside the workspace.
    fn run(&self, cwd: &str, args: &[&str], expected: i32) -> Output {
        let output = Command::new(env!("CARGO_BIN_EXE_laine"))
            .current_dir(self.workspace.join(cwd))
            .env("LAINE_HOME", self.workspace.join("state"))
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(expected),
            "{args:?}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        output
    }

    // Read a JSON report after checking the command's exit status.
    fn json(&self, cwd: &str, args: &[&str], expected: i32) -> Value {
        serde_json::from_slice(&self.run(cwd, args, expected).stdout).unwrap()
    }

    // Validate a variant of the workspace and return its diagnostic issues.
    fn validate(&self, config: &str, expected: i32) -> Vec<(String, String)> {
        self.write("laine.toml", config);
        let report = self.json(
            ".",
            &[
                "workspace",
                "validate",
                "--config",
                "laine.toml",
                "--format=json",
            ],
            expected,
        );
        report["workspaces"][0]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|issue| {
                (
                    issue["code"].as_str().unwrap().into(),
                    issue["severity"].as_str().unwrap().into(),
                )
            })
            .collect()
    }

    // Compute the expected cache identity for the stated analyzable files and configs.
    fn worktree_key(&self, files: &[&str]) -> String {
        let blobs: BTreeMap<_, _> = files
            .iter()
            .map(|file| {
                let contents = fs::read(self.checkout.join(file)).unwrap();
                (*file, format!("fp:{}", stable_fingerprint(&contents)))
            })
            .collect();
        format!("WORKTREE:{}", fingerprint_json(&blobs).unwrap())
    }
}

impl Drop for Monorepo {
    // Remove the fixture checkout and cache even if an assertion failed.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.workspace);
    }
}

// Validate distinct and disjoint scopes while surfacing invalid, duplicate, and nested paths.
#[test]
fn validates_monorepo_scopes_and_scoped_laravel_defaults() {
    let fixture = Monorepo::new("validate");
    assert!(fixture.validate(CONFIG, 0).is_empty());

    let duplicate = r#"
[[services]]
name = "api-duplicate"
path = "monorepo"
subdir = "./apps/api/"
"#;
    assert_eq!(
        fixture.validate(&format!("{CONFIG}{duplicate}"), 1),
        [("duplicate_service_path".into(), "ERROR".into())]
    );
    let disjoint = CONFIG.replace(
        "subdir = \"apps/api\"",
        "subdir = \"apps/api\"\ninclude = [\"apps/api/**\"]",
    );
    assert!(
        fixture
            .validate(
                &format!("{disjoint}{duplicate}include = [\"packages/sdk/**\"]\n"),
                0
            )
            .is_empty()
    );
    assert_eq!(
        fixture.validate(
            &format!("{disjoint}{duplicate}include = [\"apps/*/routes/*.php\"]\n"),
            1
        ),
        [("duplicate_service_path".into(), "ERROR".into())]
    );

    let overlaps = fixture.validate(&format!("{CONFIG}{ROOT_SERVICE}"), 0);
    assert_eq!(
        overlaps,
        vec![("overlapping_service_scope".into(), "WARNING".into()); 3]
    );
    for (subdir, code) in [
        ("../api", "invalid_service_subdir"),
        ("/apps/api", "invalid_service_subdir"),
        ("C:/apps/api", "invalid_service_subdir"),
        ("apps/missing", "missing_service_subdir"),
    ] {
        let config = CONFIG.replace("apps/api", subdir);
        assert_eq!(
            fixture.validate(&config, 1),
            [(code.into(), "ERROR".into())]
        );
    }
    let invalid_include = CONFIG.replace(
        r#"include = ["apps/web/**", "packages/sdk/**"]"#,
        r#"include = ["", "apps/../**", "/packages/**"]"#,
    );
    assert_eq!(
        fixture.validate(&invalid_include, 1),
        vec![("invalid_service_include".into(), "ERROR".into()); 3]
    );
    let laravel = CONFIG.replace(
        "openapi = \"openapi.yaml\"\nbase_urls = [\"https://api.example.test\"]",
        "[services.routes]\nframework = \"laravel\"",
    );
    assert!(fixture.validate(&laravel, 0).is_empty());
    let consumers = fixture.json(
        "monorepo/apps/api",
        &[
            "consumers",
            "--method",
            "GET",
            "--path",
            "/users",
            "--format=json",
        ],
        0,
    );
    assert_eq!(
        consumers["producer_evidence"]["file"],
        "apps/api/routes/api.php"
    );
}

// Query and analyze a scoped contract with callers in the app and an included package.
#[test]
fn analyzes_and_queries_git_relative_monorepo_evidence() {
    let fixture = Monorepo::new("analysis");
    let query = fixture.json(
        "monorepo/apps/api",
        &[
            "consumers",
            "--method",
            "GET",
            "--path",
            "/users",
            "--format=json",
        ],
        0,
    );
    assert_eq!(query["service"], "api");
    assert_eq!(query["producer_evidence"]["file"], "apps/api/openapi.yaml");
    assert_eq!(
        consumer_locations(&query),
        [
            ("web", "apps/web/src/users.ts"),
            ("web", "packages/sdk/users.ts"),
        ]
    );

    let changed = OPENAPI.replace(
        "  /users:\n    get:\n      responses:\n        '200': { description: Users }\n",
        "",
    );
    fixture.write("monorepo/apps/api/openapi.yaml", &changed);
    let report = fixture.json(
        ".",
        &[
            "analyze",
            "--repo",
            "api",
            "--format=json",
            "--include-repo-roots",
        ],
        2,
    );
    let finding = &report["findings"][0];
    assert_eq!(report["findings"].as_array().unwrap().len(), 1);
    assert_eq!(
        finding["producer_evidence"]["file"],
        "apps/api/openapi.yaml"
    );
    assert_eq!(consumer_locations(finding), consumer_locations(&query));
    for service in ["api", "web", "admin"] {
        let root = report["workspace"]["repo_roots"][service].as_str().unwrap();
        assert_eq!(
            fs::canonicalize(root).unwrap(),
            fs::canonicalize(&fixture.checkout).unwrap()
        );
    }
}

// Return the pairs needed to check service ownership and Git-relative evidence.
fn consumer_locations(report: &Value) -> Vec<(&str, &str)> {
    report["consumers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|consumer| {
            (
                consumer["repo"].as_str().unwrap(),
                consumer["evidence"]["file"].as_str().unwrap(),
            )
        })
        .collect()
}

// An unrelated sibling edit should replace only that sibling's mutable snapshot.
#[test]
fn reuses_the_web_worktree_cache_after_an_admin_edit() {
    let fixture = Monorepo::new("cache");
    let config = WorkspaceConfig::load_from_path(&fixture.workspace.join("laine.toml")).unwrap();
    let hash = compute_config_hash(&config);
    let web_key = fixture.worktree_key(&[
        "apps/web/src/users.ts",
        "apps/web/tsconfig.json",
        "packages/sdk/client.ts",
        "packages/sdk/users.ts",
        "tsconfig.base.json",
    ]);
    let admin_files = ["apps/admin/src/health.ts", "tsconfig.base.json"];
    let old_admin_key = fixture.worktree_key(&admin_files);
    let run = || {
        fixture.json(
            "monorepo/apps/api",
            &[
                "consumers",
                "--method",
                "GET",
                "--path",
                "/users",
                "--consumer-revision",
                "worktree",
                "--format=json",
            ],
            0,
        )
    };
    let before = run();
    fixture.write(
        "monorepo/apps/admin/src/health.ts",
        "fetch('https://api.example.test/health');\nexport {};\n",
    );
    assert_eq!(run(), before);
    let cache = IndexCache::open_with_retention(
        &fixture.workspace.join("monorepo.sqlite3"),
        RetentionPolicy {
            max_repo_snapshots_per_bucket: 1,
            ..RetentionPolicy::default()
        },
    )
    .unwrap();
    assert!(
        cache
            .get_repo_snapshot("web", &web_key, &hash)
            .unwrap()
            .is_some()
    );
    assert!(
        cache
            .get_repo_snapshot("admin", &old_admin_key, &hash)
            .unwrap()
            .is_none()
    );
    assert!(
        cache
            .get_repo_snapshot("admin", &fixture.worktree_key(&admin_files), &hash)
            .unwrap()
            .is_some()
    );
}

// Select the deepest service, report ties, and register scoped paths through repo add.
#[test]
fn resolves_nested_cwd_and_adds_service_directories() {
    let fixture = Monorepo::new("registration");
    fixture.write("laine.toml", &format!("{CONFIG}{ROOT_SERVICE}"));
    let check = fixture.json("monorepo/apps/api", &["check", "--format=json"], 0);
    assert_eq!(check["target_repo"], "api");
    let tie = r#"
[[services]]
name = "api-alias"
path = "monorepo"
subdir = "apps/api"
"#;
    fixture.write("laine.toml", &format!("{CONFIG}{ROOT_SERVICE}{tie}"));
    let check = fixture.run("monorepo/apps/api", &["check"], 1);
    let message = String::from_utf8_lossy(&check.stderr);
    assert!(
        message.contains("matches multiple services (api, api-alias)"),
        "{message}"
    );

    fixture.write(
        "monorepo/.env.example",
        "UNSCOPED_URL=https://sibling.example.test\n",
    );
    fixture.write(
        "monorepo/apps/web/.env.example",
        "API_URL=https://api.example.test\n",
    );
    fixture.write("monorepo/apps/web/src/wrapper.ts", "$fetch('/users');\n");
    fixture.run(
        ".",
        &[
            "repo",
            "add",
            "./monorepo/apps/api",
            "--config",
            "registered.toml",
            "--openapi",
            "openapi.yaml",
        ],
        0,
    );
    fixture.run(
        ".",
        &[
            "repo",
            "add",
            "./monorepo",
            "--config",
            "registered.toml",
            "--subdir",
            "apps/web",
            "--name",
            "web",
        ],
        0,
    );
    let config =
        WorkspaceConfig::load_from_path(&fixture.workspace.join("registered.toml")).unwrap();
    for (service, dir) in [("monorepo", "apps/api"), ("web", "apps/web")] {
        let configured = config.find_service(service).unwrap();
        assert_eq!(configured.path, Path::new("monorepo"));
        assert_eq!(configured.subdir, Some(PathBuf::from(dir)));
    }
    assert_eq!(
        config.env.get("API_URL").map(String::as_str),
        Some("https://api.example.test")
    );
    assert!(!config.env.contains_key("UNSCOPED_URL"));
    assert_eq!(
        config.clients_for_consumer("web")[0].target_service,
        "monorepo"
    );

    let original = WorkspaceConfig::parse_toml(CONFIG).unwrap();
    let merged = merge_workspace_config(
        &original,
        &[inspect_repo_path(&fixture.checkout)],
        &fixture.workspace,
    );
    assert_eq!(merged.services, original.services);
    assert!(merged.env.contains_key("API_URL"));
    assert!(!merged.env.contains_key("UNSCOPED_URL"));

    fixture.write(
        "monorepo/packages/sdk/wrapper.ts",
        "sharedClient.get('/users');\n",
    );
    fixture.write(
        "monorepo/apps/admin/src/wrapper.ts",
        "adminClient.get('/users');\n",
    );
    let mut discovered = merged;
    assert!(discover_workspace_clients(&mut discovered, &fixture.workspace).is_empty());
    let clients = discovered.clients_for_consumer("web");
    assert!(
        clients
            .iter()
            .any(|client| client.callee == "sharedClient" && client.target_service == "api")
    );
    assert!(!clients.iter().any(|client| client.callee == "adminClient"));
}
