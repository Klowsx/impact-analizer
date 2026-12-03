use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::{LaineError, Result};
use crate::model::Severity;
pub use crate::url::{
    ServiceEndpointMatch, is_absolute_http_url, matching_http_url, normalize_relative_path,
    resolve_http_service_url,
};

// Adquiere un bloqueo de escritura compartido por todos los procesos que actualizan un TOML.
pub fn lock_config_update(path: &Path) -> Result<File> {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let parent = config_parent(&path);
    let Some(name) = path.file_name() else {
        return Err(LaineError::ConfigInvalid(
            "expected a TOML file path".into(),
        ));
    };
    let mut lock_name = name.to_os_string();
    lock_name.push(".lock");
    let lock_path = parent.join(lock_name);
    let io_error = |source| LaineError::Io {
        path: lock_path.clone(),
        source,
    };
    fs::create_dir_all(parent).map_err(&io_error)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(&io_error)?;
    file.lock().map_err(io_error)?;
    Ok(file)
}

// Escribe un archivo temporal junto al destino y lo renombra para evitar TOML parciales.
pub fn write_config_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let parent = config_parent(&path);
    let io_error = |source| LaineError::Io {
        path: path.clone(),
        source,
    };
    fs::create_dir_all(parent).map_err(&io_error)?;
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(io_error(error)),
    };
    let (temporary_path, mut file) = loop {
        let seq = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".laine-{}-{seq}.tmp", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(file) => break (tmp, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io_error(error)),
        }
    };
    let write = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        if let Some(metadata) = metadata {
            file.set_permissions(metadata.permissions())?;
        }
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    let result = write.and_then(|_| fs::rename(&temporary_path, &path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary_path);
    }
    result.map_err(io_error)
}

// Trata los nombres relativos sin directorio padre como archivos del directorio actual.
fn config_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn default_fail_on() -> Severity {
    Severity::Low
}

fn deserialize_severity<'de, D>(deserializer: D) -> std::result::Result<Severity, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Ok(Severity::Low),
        "medium" => Ok(Severity::Medium),
        "high" => Ok(Severity::High),
        "critical" => Ok(Severity::Critical),
        other => Err(serde::de::Error::custom(format!(
            "invalid severity '{other}' (expected one of: low, medium, high, critical)"
        ))),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PolicyConfig {
    /// Minimum finding severity that causes `laine analyze` to fail (exit code 2).
    #[serde(default = "default_fail_on", deserialize_with = "deserialize_severity")]
    pub fail_on: Severity,
    /// Normalized paths or canonical keys to ignore (e.g. `"/health"`, `"/internal/*"`).
    #[serde(default)]
    pub ignore_endpoints: Vec<String>,
    /// When true, any unresolved (`UNKNOWN`) HTTP call also triggers a policy failure.
    #[serde(default)]
    pub fail_on_unresolved: bool,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            fail_on: Severity::Low,
            ignore_endpoints: Vec::new(),
            fail_on_unresolved: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceConfig {
    pub version: u32,
    #[serde(default)]
    pub services: Vec<ServiceConfig>,
    /// Optional custom HTTP client wrappers (e.g. `getClient().fetch`, `$fetch`, `apiClient`).
    #[serde(default)]
    pub clients: Vec<CustomClientConfig>,
    /// Optional environment variable values for resolving `process.env.X` / `import.meta.env.X`.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Policy rules controlling ignored endpoints and failure thresholds.
    #[serde(default)]
    pub policy: PolicyConfig,
    /// Optional path to the SQLite incremental extraction cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RouteFramework {
    Express,
    Fastify,
    Laravel,
    FastApi,
    Flask,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RouteSourceConfig {
    pub framework: RouteFramework,
    /// Optional list of files that contribute route operations, relative to the service root.
    /// Express, Fastify, and FastAPI also scan other source files in the revision for mounts.
    /// A listed router without a mount chain or a listed mount exposing an unlisted operation
    /// makes route extraction incomplete.
    #[serde(default)]
    pub files: Vec<PathBuf>,
    /// Optional mount prefix prepended to extracted routes (e.g. `"/api"`).
    #[serde(default)]
    pub prefix: Option<String>,
}

impl RouteSourceConfig {
    /// Return normalized snapshot paths, with the conventional Laravel defaults.
    pub fn snapshot_files(&self) -> BTreeSet<String> {
        if self.files.is_empty() && self.framework == RouteFramework::Laravel {
            return ["routes/api.php".into(), "routes/web.php".into()].into();
        }
        self.files
            .iter()
            .map(|path| {
                path.to_string_lossy()
                    .replace('\\', "/")
                    .trim_start_matches("./")
                    .to_owned()
            })
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceConfig {
    pub name: String,
    pub path: PathBuf,
    /// Service directory relative to the checkout root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subdir: Option<PathBuf>,
    /// Git-relative globs that replace the default directory filter.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
    #[serde(default)]
    pub openapi: Option<PathBuf>,
    #[serde(default)]
    pub routes: Option<RouteSourceConfig>,
    #[serde(default)]
    pub base_urls: Vec<String>,
}

impl ServiceConfig {
    /// Return the service directory as a Git-relative POSIX path.
    pub fn normalized_subdir(&self) -> Option<String> {
        let path = normalize_service_path(&self.subdir.as_ref()?.to_string_lossy());
        (!path.is_empty()).then_some(path)
    }

    /// Convert a service-relative path to a Git-relative snapshot path.
    pub fn scope_path(&self, rel: &str) -> String {
        let rel = normalize_service_path(rel);
        match self.normalized_subdir() {
            Some(dir) if rel.is_empty() => dir,
            Some(dir) => format!("{dir}/{rel}"),
            None => rel,
        }
    }

    /// Check a Git-relative file against explicit globs or the service directory.
    pub fn matches_snapshot_file(&self, git_rel_path: &str) -> bool {
        self.snapshot_scope().matches(git_rel_path)
    }

    /// Compile the inclusion rules once when scanning many files.
    pub fn snapshot_scope(&self) -> SnapshotScope {
        SnapshotScope {
            subdir: self.normalized_subdir(),
            include: self
                .include
                .iter()
                .map(|pattern| compile_glob(pattern))
                .collect(),
        }
    }

    // Check for a shared path even when neither glob is a literal.
    pub(crate) fn includes_overlap(&self, other: &Self) -> bool {
        self.include.is_empty()
            || other.include.is_empty()
            || self.include.iter().any(|left| {
                let left = compile_glob(left);
                other
                    .include
                    .iter()
                    .any(|right| globs_overlap(&left, &compile_glob(right)))
            })
    }
}

/// Compiled Git-relative file selection for a configured service.
pub struct SnapshotScope {
    subdir: Option<String>,
    include: Vec<Vec<GlobToken>>,
}

impl SnapshotScope {
    /// Check whether the file is selected, including paths outside the service directory.
    pub fn matches(&self, path: &str) -> bool {
        if self.include.is_empty() {
            return self.subdir.as_deref().is_none_or(|dir| {
                path == dir
                    || path
                        .strip_prefix(dir)
                        .is_some_and(|suffix| suffix.starts_with('/'))
            });
        }
        self.include.iter().any(|glob| matches_glob(glob, path))
    }
}

// Remove redundant separators and current-directory components.
fn normalize_service_path(path: &str) -> String {
    path.split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>()
        .join("/")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GlobToken {
    Literal(char),
    One,
    Star,
    Globstar,
    DirectoryStart,
    DirectoryBody,
}

// Compile globstars followed by a slash so they can also match zero directories.
fn compile_glob(pattern: &str) -> Vec<GlobToken> {
    use GlobToken::*;
    let pattern = normalize_service_path(pattern);
    let mut chars = pattern.chars().peekable();
    let mut tokens = Vec::new();
    while let Some(ch) = chars.next() {
        match ch {
            '*' if chars.next_if_eq(&'*').is_some() => {
                if chars.next_if_eq(&'/').is_some() {
                    tokens.extend([DirectoryStart, DirectoryBody]);
                } else {
                    tokens.push(Globstar);
                }
            }
            '*' => tokens.push(Star),
            '?' => tokens.push(One),
            ch => tokens.push(Literal(ch)),
        }
    }
    tokens
}

// Return the state reachable without consuming a character and the character transitions.
fn glob_transitions(
    glob: &[GlobToken],
    state: usize,
) -> (Option<usize>, [Option<(GlobToken, usize)>; 2]) {
    use GlobToken::*;
    match glob.get(state) {
        Some(Literal(ch)) => (None, [Some((Literal(*ch), state + 1)), None]),
        Some(One) => (None, [Some((One, state + 1)), None]),
        Some(Star) => (Some(state + 1), [Some((One, state)), None]),
        Some(Globstar) => (Some(state + 1), [Some((Globstar, state)), None]),
        Some(DirectoryStart) => (Some(state + 2), [Some((One, state + 1)), None]),
        Some(DirectoryBody) => (None, [Some((One, state)), Some((Literal('/'), state - 1))]),
        None => (None, [None; 2]),
    }
}

// Check whether two transitions can consume a common character.
fn compatible_glob_chars(left: GlobToken, right: GlobToken) -> bool {
    use GlobToken::*;
    match (left, right) {
        (Literal(a), Literal(b)) => a == b,
        (Literal('/'), One) | (One, Literal('/')) => false,
        _ => true,
    }
}

// Walk the pattern against the literal snapshot path.
fn matches_glob(glob: &[GlobToken], path: &str) -> bool {
    let literal: Vec<_> = path.chars().map(GlobToken::Literal).collect();
    globs_overlap(glob, &literal)
}

// Traverse reachable pairs of states to decide whether the two patterns can match a common path.
fn globs_overlap(left: &[GlobToken], right: &[GlobToken]) -> bool {
    let mut pending = vec![(0, 0)];
    let mut visited = BTreeSet::new();
    while let Some((a, b)) = pending.pop() {
        if (a, b) == (left.len(), right.len()) {
            return true;
        }
        if !visited.insert((a, b)) {
            continue;
        }
        let (skip_a, consume_a) = glob_transitions(left, a);
        let (skip_b, consume_b) = glob_transitions(right, b);
        pending.extend(skip_a.map(|next| (next, b)));
        pending.extend(skip_b.map(|next| (a, next)));
        for (ch_a, next_a) in consume_a.into_iter().flatten() {
            pending.extend(consume_b.iter().flatten().filter_map(|&(ch_b, next_b)| {
                compatible_glob_chars(ch_a, ch_b).then_some((next_a, next_b))
            }));
        }
    }
    false
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CustomClientConfig {
    /// Restrict this mapping to a service name. Omit it for a workspace-wide fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consumer_service: Option<String>,
    /// Callee pattern to recognize:
    /// - Exact call such as `getClient().fetch`, `$fetch`, `fetchApi`
    /// - Or an HTTP client object such as `apiClient` (matches `.get/.post/.put/.patch/.delete/.fetch`)
    pub callee: String,
    /// Service name from `[[services]]` targeted when called with a relative path like `'/corp/listBooking'`.
    pub target_service: String,
    /// Optional path prefix prepended to relative paths (e.g. `"/api"`).
    #[serde(default)]
    pub path_prefix: Option<String>,
}

impl WorkspaceConfig {
    /// Select a consumer's mappings, giving its own entries precedence over global entries.
    pub fn clients_for_consumer(&self, consumer: &str) -> Vec<CustomClientConfig> {
        let scoped: Vec<_> = self
            .clients
            .iter()
            .filter(|client| client.consumer_service.as_deref() == Some(consumer))
            .collect();
        let global = self.clients.iter().filter(|client| {
            client.consumer_service.is_none()
                && !scoped.iter().any(|entry| entry.callee == client.callee)
        });
        scoped.iter().copied().chain(global).cloned().collect()
    }
}

// Sanea cualquier URL HTTP(S) al reescribir el TOML y conserva ajustes de otros tipos.
fn sanitize_config_value(value: &str) -> String {
    if is_absolute_http_url(value) {
        return matching_http_url(value).unwrap_or_default();
    }
    value.to_owned()
}

impl WorkspaceConfig {
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path).map_err(|source| LaineError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse_toml(&raw)
    }

    // Valida la versión y que cada nombre identifique un único servicio.
    pub fn parse_toml(raw: &str) -> Result<Self> {
        let cfg: WorkspaceConfig = toml::from_str(raw)?;
        if cfg.version != 1 {
            return Err(LaineError::ConfigInvalid(format!(
                "unsupported config version {} (expected 1)",
                cfg.version
            )));
        }
        let mut names = BTreeSet::new();
        for service in &cfg.services {
            if !names.insert(&service.name) {
                return Err(LaineError::ConfigInvalid(format!(
                    "duplicate service name '{}'",
                    service.name
                )));
            }
        }
        Ok(cfg)
    }

    pub fn find_service(&self, name: &str) -> Option<&ServiceConfig> {
        self.services.iter().find(|svc| svc.name == name)
    }

    // Guarda de forma atómica una copia saneada de la configuración del workspace.
    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        let mut config = self.clone();
        for value in config.env.values_mut().chain(
            config
                .services
                .iter_mut()
                .flat_map(|service| service.base_urls.iter_mut()),
        ) {
            *value = sanitize_config_value(value);
        }
        let serialized = toml::to_string_pretty(&config)
            .map_err(|err| LaineError::ConfigInvalid(err.to_string()))?;
        write_config_atomically(path, serialized.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Build a service with optional monorepo selection rules.
    fn scoped_service(subdir: Option<&str>, include: &[&str]) -> ServiceConfig {
        ServiceConfig {
            name: "api".into(),
            path: ".".into(),
            subdir: subdir.map(PathBuf::from),
            include: include.iter().map(|pattern| (*pattern).into()).collect(),
            openapi: None,
            routes: None,
            base_urls: Vec::new(),
        }
    }

    // Normalize both separator styles and treat an empty scope as the checkout root.
    #[test]
    fn normalizes_subdir_and_scopes_service_paths() {
        let scoped = scoped_service(Some(r"/./apps\api//"), &[]);
        assert_eq!(scoped.normalized_subdir().as_deref(), Some("apps/api"));
        assert_eq!(
            scoped.scope_path(r"./src\routes.ts"),
            "apps/api/src/routes.ts"
        );
        assert_eq!(scoped.scope_path("."), "apps/api");
        for subdir in [None, Some(""), Some(".")] {
            let unscoped = scoped_service(subdir, &[]);
            assert_eq!(unscoped.normalized_subdir(), None);
            assert_eq!(unscoped.scope_path("./src/routes.ts"), "src/routes.ts");
        }
    }

    // Match directory boundaries and use explicit globs for shared packages.
    #[test]
    fn matches_snapshot_files_with_posix_globs() {
        let scoped = scoped_service(Some("apps/api"), &[]);
        assert!(scoped.matches_snapshot_file("apps/api"));
        assert!(scoped.matches_snapshot_file("apps/api/src/v1/routes.ts"));
        assert!(!scoped.matches_snapshot_file("apps/api2/routes.ts"));
        assert!(scoped_service(None, &[]).matches_snapshot_file("apps/admin/main.ts"));

        let included = scoped_service(
            Some("apps/api"),
            &["apps/web/**/*.ts", "packages/sdk/*/file?.ts", "shared/**"],
        );
        for file in [
            "apps/web/index.ts",
            "apps/web/src/features/index.ts",
            "packages/sdk/src/file1.ts",
            "shared/a/b/c.ts",
        ] {
            assert!(included.matches_snapshot_file(file), "{file}");
        }
        for file in [
            "apps/web2/index.ts",
            "apps/web/src/index.js",
            "apps/api/index.ts",
            "packages/sdk/src/v1/file1.ts",
            "packages/sdk/src/file12.ts",
        ] {
            assert!(!included.matches_snapshot_file(file), "{file}");
        }
    }

    // Compare the languages of two include patterns without depending on the current file list.
    #[test]
    fn recognizes_overlapping_and_disjoint_include_patterns() {
        let web = scoped_service(None, &["apps/web/**/file?.ts"]);
        assert!(web.includes_overlap(&scoped_service(None, &["apps/*/file1.ts"])));
        assert!(web.includes_overlap(&scoped_service(None, &["**/*.ts"])));
        assert!(!web.includes_overlap(&scoped_service(None, &["apps/web2/**"])));
        assert!(!web.includes_overlap(&scoped_service(None, &["apps/web/**/file12.ts"])));
    }

    #[test]
    fn parses_valid_workspace_config() {
        let raw = r#"
version = 1

[[services]]
name = "customer-service"
path = "./customer-service"
openapi = "openapi.yaml"
base_urls = ["http://customer-service"]

[[services]]
name = "billing-service"
path = "./billing-service"
"#;
        let cfg = WorkspaceConfig::parse_toml(raw).expect("valid config should parse");
        assert_eq!(cfg.version, 1);
        assert_eq!(cfg.services.len(), 2);
        let customer = cfg.find_service("customer-service").unwrap();
        assert_eq!(customer.base_urls, vec!["http://customer-service"]);
        assert_eq!(customer.openapi, Some(PathBuf::from("openapi.yaml")));
    }

    #[test]
    fn rejects_unsupported_version() {
        let raw = "version = 99\n";
        let err = WorkspaceConfig::parse_toml(raw).unwrap_err();
        assert!(matches!(err, LaineError::ConfigInvalid(_)));
    }

    // Keep existing TOML entries global when the consumer field is omitted.
    #[test]
    fn parses_custom_clients_and_env_mappings() {
        let raw = r#"
version = 1

[env]
VITE_API_URL = "http://customer-service"

[[services]]
name = "customer-service"
path = "./customer-service"
base_urls = ["http://customer-service"]

[[clients]]
callee = "getClient().fetch"
target_service = "customer-service"
path_prefix = "/api"
"#;
        let cfg = WorkspaceConfig::parse_toml(raw).expect("extended config should parse");
        assert_eq!(
            cfg.env.get("VITE_API_URL").map(String::as_str),
            Some("http://customer-service")
        );
        assert_eq!(cfg.clients.len(), 1);
        assert_eq!(cfg.clients[0].consumer_service, None);
        assert_eq!(cfg.clients[0].callee, "getClient().fetch");
        assert_eq!(cfg.clients[0].target_service, "customer-service");
        assert_eq!(cfg.clients[0].path_prefix.as_deref(), Some("/api"));
        assert_eq!(cfg.clients_for_consumer("legacy-portal"), cfg.clients);
    }

    // Resolve a scoped mapping first and retain the legacy default for other consumers.
    #[test]
    fn scoped_clients_override_global_clients_for_one_consumer() {
        let cfg = WorkspaceConfig::parse_toml(
            r#"
version = 1

[[clients]]
callee = "apiClient"
target_service = "billing"

[[clients]]
callee = "apiClient"
consumer_service = "web-b"
target_service = "users"
"#,
        )
        .unwrap();
        assert_eq!(cfg.clients_for_consumer("web-a"), cfg.clients[..1]);
        assert_eq!(cfg.clients_for_consumer("web-b"), cfg.clients[1..]);
    }

    #[test]
    fn parses_policy_and_cache_path_with_case_insensitive_severity() {
        let raw = r#"
version = 1
cache_path = ".cache/laine.sqlite"

[policy]
fail_on = "critical"
ignore_endpoints = ["/health", "/internal/*"]
fail_on_unresolved = true
"#;
        let cfg = WorkspaceConfig::parse_toml(raw).expect("policy config should parse");
        assert_eq!(cfg.cache_path, Some(PathBuf::from(".cache/laine.sqlite")));
        assert_eq!(cfg.policy.fail_on, Severity::Critical);
        assert_eq!(
            cfg.policy.ignore_endpoints,
            vec!["/health".to_string(), "/internal/*".to_string()]
        );
        assert!(cfg.policy.fail_on_unresolved);

        // Defaults preserve backwards compatibility when `[policy]` is omitted.
        let minimal = WorkspaceConfig::parse_toml("version = 1\n").unwrap();
        assert_eq!(minimal.policy, PolicyConfig::default());
        assert_eq!(minimal.policy.fail_on, Severity::Low);
        assert!(!minimal.policy.fail_on_unresolved);
        assert!(minimal.cache_path.is_none());
    }
}
