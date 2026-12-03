use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use clap::ValueEnum;
use laine_core::cache::{
    BlobCacheKey, IndexCache, compute_config_hash, fingerprint_json, stable_fingerprint,
};
use laine_core::config::{RouteFramework, RouteSourceConfig, ServiceConfig, WorkspaceConfig};
use laine_core::error::{LaineError, Result};
use laine_core::git::{GitRepo, STAGED_REV, WORKTREE_REV, to_git_posix_path};
use laine_core::graph::{DependencyGraph, routes_match};
use laine_core::impact::{
    ImpactInput, analyze_impact, compute_indirect_consumers, consumers_for_endpoint,
    consumers_for_field,
};
use laine_core::laravel::analyze_laravel_routes;
use laine_core::model::{
    AffectedConsumer, AnalysisCoverage, AnalysisReport, AnalysisStats, Confidence,
    ConsumersCoverage, ContractChange, ContractDiscrepancy, EndpointConsumersReport, EndpointId,
    Evidence, ExtractionDiagnostic, ExtractionFailure, ExtractionStage, FileCoverage, HttpMethod,
    ProducerEvidence, UnresolvedCall, WorkspaceIdentity,
};
use laine_core::openapi::{
    ApiContract, ContractSource, OpenApiExtraction, OpenApiSnapshot, canonical_route_key,
    diff_contracts,
};
use laine_core::php_consumer::{
    PhpConfigMap, PhpExtractContext, PhpFileExtraction, extract_php_config_file, extract_php_file,
};
use laine_core::policy::{evaluate_policy, filter_ignored_findings};
use laine_core::request::HttpRequestEvidence;
use laine_core::routes::{
    ExtractedRoute, RouteExtraction, detect_openapi_discrepancies, diff_routes,
    normalize_route_path,
};
use laine_core::workspace::{
    WorkspaceRegistry, normalize_absolute_path, resolve_context_from_cwd, workspace_service_path,
};
use laine_py::routes::flask_unresolved_mounts;
use laine_py::{
    PyExtractContext, PyFileExtraction, extract_fastapi_snapshot, extract_flask_routes,
    extract_python_file,
};
use laine_ts::cross_file::{
    AxiosModuleFacts, FileAxiosImports, ModuleSummary, extract_module_summary, propagate_summaries,
    resolve_axios_imports,
};
use laine_ts::module_resolver::ResolverConfig;
use laine_ts::types::ResponseContractReferences;
use laine_ts::{
    ExtractContext, FastifySnapshot, ModuleResolver, TypeContractModule, TypeContractRegistry,
    extract_express_snapshot, extract_fastify_snapshot, extract_file_with_imported_axios,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub struct AnalyzeRequest {
    pub config_path: PathBuf,
    pub target_repo: String,
    pub base_rev: String,
    pub head_rev: String,
}

pub struct ConsumersRequest {
    pub config_path: PathBuf,
    pub service: String,
    pub method: HttpMethod,
    pub path: String,
    pub field: Option<String>,
    pub producer_rev: String,
}

#[derive(Debug, Clone)]
pub enum SimulatedChange {
    RemoveEndpoint,
    RemoveResponseField {
        field_path: String,
        status_code: String,
    },
    ChangeResponseFieldType {
        field_path: String,
        status_code: String,
        new_type: String,
    },
    MakeResponseFieldOptional {
        field_path: String,
        status_code: String,
    },
    AddRequiredRequestField {
        field_path: String,
        field_type: String,
    },
    AddRequiredParam {
        location: String,
        name: String,
        param_type: String,
    },
}

#[derive(Debug, Clone)]
pub struct SimulateRequest {
    pub config_path: Option<PathBuf>,
    pub workspace: Option<String>,
    pub service: Option<String>,
    pub method: HttpMethod,
    pub path: String,
    pub change: SimulatedChange,
    pub producer_revision: String,
}

#[derive(Debug, Clone, Copy, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CliSimulatedChangeKind {
    RemoveEndpoint,
    RemoveResponseField,
    ChangeResponseFieldType,
    MakeResponseFieldOptional,
    AddRequiredRequestField,
    AddRequiredParam,
}

impl CliSimulatedChangeKind {
    pub(crate) const ALL: [Self; 6] = [
        Self::RemoveEndpoint,
        Self::RemoveResponseField,
        Self::ChangeResponseFieldType,
        Self::MakeResponseFieldOptional,
        Self::AddRequiredRequestField,
        Self::AddRequiredParam,
    ];

    // Share the per-change argument rules between runtime validation and MCP discovery.
    pub(crate) fn fields(self) -> (&'static [&'static str], &'static [&'static str]) {
        match self {
            Self::RemoveEndpoint => (&[], &[]),
            Self::RemoveResponseField | Self::MakeResponseFieldOptional => {
                (&["field"], &["status_code"])
            }
            Self::ChangeResponseFieldType => (&["field", "to"], &["status_code"]),
            Self::AddRequiredRequestField => (&["field", "type"], &[]),
            Self::AddRequiredParam => (&["location", "name", "type"], &[]),
        }
    }
}

#[derive(Debug, clap::Args, Deserialize)]
pub struct SimulationChangeArgs {
    /// Hypothetical change to apply to the selected endpoint
    #[arg(long, value_enum)]
    change: CliSimulatedChangeKind,
    /// Field path, such as fullName or address.city
    #[arg(long)]
    field: Option<String>,
    /// New response field type
    #[arg(long)]
    to: Option<String>,
    /// Required request field or parameter type
    #[arg(long = "type")]
    #[serde(rename = "type")]
    field_type: Option<String>,
    /// Required parameter location (query or header)
    #[arg(long)]
    location: Option<String>,
    /// Required parameter name
    #[arg(long)]
    name: Option<String>,
    /// Response status code (defaults to 200 for response field changes)
    #[arg(long)]
    status_code: Option<String>,
}

pub(crate) const SIMULATION_FIELDS: [&str; 6] =
    ["field", "to", "type", "location", "name", "status_code"];

impl SimulationChangeArgs {
    /// Validate the endpoint path and change-specific options before resolving a workspace.
    pub fn validate(self, path: &str) -> std::result::Result<SimulatedChange, String> {
        if path.trim().is_empty() {
            return Err("--path must not be empty.".into());
        }
        let (required, optional) = self.change.fields();
        let values = [
            &self.field,
            &self.to,
            &self.field_type,
            &self.location,
            &self.name,
            &self.status_code,
        ];
        for (key, value) in SIMULATION_FIELDS.into_iter().zip(values) {
            let flag = key.replace('_', "-");
            if let Some(value) = value {
                if !required.contains(&key) && !optional.contains(&key) {
                    return Err(format!("--{flag} is not allowed for this change."));
                }
                if value.trim().is_empty() {
                    return Err(format!("--{flag} must not be empty."));
                }
            } else if required.contains(&key) {
                return Err(format!("--{flag} is required for this change."));
            }
        }
        if self
            .location
            .as_deref()
            .is_some_and(|location| !matches!(location, "query" | "header"))
        {
            return Err("--location must be query or header.".into());
        }

        let field_path = self.field.unwrap_or_default();
        let status_code = self.status_code.unwrap_or_else(|| "200".into());
        Ok(match self.change {
            CliSimulatedChangeKind::RemoveEndpoint => SimulatedChange::RemoveEndpoint,
            CliSimulatedChangeKind::RemoveResponseField => SimulatedChange::RemoveResponseField {
                field_path,
                status_code,
            },
            CliSimulatedChangeKind::ChangeResponseFieldType => {
                SimulatedChange::ChangeResponseFieldType {
                    field_path,
                    status_code,
                    new_type: self.to.unwrap_or_default(),
                }
            }
            CliSimulatedChangeKind::MakeResponseFieldOptional => {
                SimulatedChange::MakeResponseFieldOptional {
                    field_path,
                    status_code,
                }
            }
            CliSimulatedChangeKind::AddRequiredRequestField => {
                SimulatedChange::AddRequiredRequestField {
                    field_path,
                    field_type: self.field_type.unwrap_or_default(),
                }
            }
            CliSimulatedChangeKind::AddRequiredParam => SimulatedChange::AddRequiredParam {
                location: self.location.unwrap_or_default(),
                name: self.name.unwrap_or_default(),
                param_type: self.field_type.unwrap_or_default(),
            },
        })
    }
}

#[derive(Debug, Clone, Copy, Default, ValueEnum)]
pub enum ConsumerRevision {
    #[default]
    Head,
    Staged,
    Worktree,
}

impl ConsumerRevision {
    // Convierte la opción CLI a la revisión de Git o al nombre del snapshot local.
    fn git_revision(self) -> &'static str {
        match self {
            Self::Head => "HEAD",
            Self::Staged => STAGED_REV,
            Self::Worktree => WORKTREE_REV,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexSummary {
    pub repos_indexed: usize,
    pub cache_hits: usize,
    pub cache_misses: usize,
    pub cache_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct CachedConsumeEdge {
    file: String,
    target_service: String,
    method: HttpMethod,
    normalized_path: String,
    line: usize,
    #[serde(default)]
    request: HttpRequestEvidence,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct CachedFieldReadEdge {
    file: String,
    target_service: String,
    method: HttpMethod,
    normalized_path: String,
    field_path: String,
    line: usize,
    call_file: String,
    call_line: usize,
    confidence: Confidence,
    #[serde(default)]
    custom_trace: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct CachedUnresolvedCall {
    file: String,
    line: usize,
    reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct CachedConsumerRepo {
    extraction: FileExtraction,
    consumes: Vec<CachedConsumeEdge>,
    field_reads: Vec<CachedFieldReadEdge>,
    unresolved_calls: Vec<CachedUnresolvedCall>,
}

struct ConsumerInputs {
    blobs: BTreeMap<String, Option<String>>,
    candidates: Vec<String>,
    ts_config_paths: Vec<String>,
    php_config_paths: Vec<String>,
    source_pool: SourcePool,
}

#[derive(Default)]
struct SourcePool {
    contents: BTreeMap<String, String>,
    attempted: BTreeSet<String>,
}

// Keep source and parser memory bounded even when the Rayon pool has many threads.
const CONSUMER_REPO_BATCH_SIZE: usize = 2;

struct ConsumerRepoJob {
    revision: String,
    cache_key: String,
    work: ConsumerRepoWork,
}

enum ConsumerRepoWork {
    Cached(CachedConsumerRepo),
    Extract {
        git: GitRepo,
        inputs: Option<ConsumerInputs>,
    },
}

struct ConsumerExtraction<'a> {
    git: &'a GitRepo,
    revision: &'a str,
    consumer: &'a str,
    config_hash: &'a str,
    cache: Option<&'a Mutex<IndexCache>>,
}

#[derive(Serialize, Deserialize)]
enum InitialBlobFacts {
    Config(ResolverConfig),
    PhpConfig(PhpConfigMap),
    Php(PhpFileExtraction),
    Python(PyFileExtraction),
    TypeScript {
        axios: AxiosModuleFacts,
        contracts: Option<Box<TypeContractModule>>,
    },
}

#[derive(Serialize, Deserialize)]
struct TsBlobFacts {
    extraction: Option<laine_ts::FileExtraction>,
    summary: Option<ModuleSummary>,
    response_references: BTreeMap<usize, ResponseContractReferences>,
}

impl ConsumerInputs {
    // Identify mutable snapshots using scoped paths and relevant config identities.
    fn cache_key(&self, revision: &str) -> Result<String> {
        Ok(format!("{revision}:{}", fingerprint_json(&self.blobs)?))
    }
}

impl ConsumerExtraction<'_> {
    // Loads a stage in two cache batches and reads only the source still needed by its misses.
    fn blob_stage<'a, T: Serialize + serde::de::DeserializeOwned + Send>(
        &self,
        blobs: &'a BTreeMap<String, Option<String>>,
        plans: impl Iterator<Item = (&'a str, &'a str, &'a str)>,
        sources: &mut SourcePool,
        extract: impl Fn(&str, &str) -> T + Sync,
    ) -> Result<BTreeMap<String, T>> {
        let keys = plans
            .filter_map(|(file_path, stage, deps_hash)| {
                Some(BlobCacheKey {
                    stage,
                    file_path,
                    blob_id: blobs.get(file_path)?.as_deref()?,
                    deps_hash,
                })
            })
            .collect::<Vec<_>>();

        let cached = self
            .cache
            .and_then(|db| {
                db.lock()
                    .ok()?
                    .get_blob_entries_batch(self.consumer, self.config_hash, &keys)
                    .ok()
            })
            .unwrap_or_default();
        let mut cached = cached.into_iter();
        let mut facts = BTreeMap::new();
        let mut misses = Vec::new();
        for key in keys {
            match cached
                .next()
                .flatten()
                .and_then(|raw| serde_json::from_str(&raw).ok())
            {
                Some(value) => {
                    facts.insert(key.file_path.to_owned(), value);
                }
                None => misses.push(key),
            }
        }

        let needed = misses
            .iter()
            .filter(|key| !sources.attempted.contains(key.file_path))
            .map(|key| key.file_path.to_owned())
            .collect::<Vec<_>>();
        let contents = if self.revision == STAGED_REV {
            self.git.read_staged_blobs(blobs, &needed)?
        } else {
            self.git.read_files_batch(self.revision, &needed)?
        };
        sources.attempted.extend(needed);
        sources.contents.extend(contents);

        let extracted = misses
            .into_par_iter()
            .filter_map(|key| {
                let source = sources.contents.get(key.file_path)?;
                let value = extract(key.file_path, source);
                Some((key, value))
            })
            .collect::<Vec<_>>();
        if let Some(db) = self.cache {
            let payloads = extracted
                .iter()
                .filter_map(|(key, value)| Some((*key, serde_json::to_string(value).ok()?)))
                .collect::<Vec<_>>();
            if let Ok(db) = db.lock() {
                let _ = db.put_blob_entries_batch(self.consumer, self.config_hash, &payloads);
            }
        }
        facts.extend(
            extracted
                .into_iter()
                .map(|(key, value)| (key.file_path.to_owned(), value)),
        );
        Ok(facts)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct FileExtraction {
    coverage: FileCoverage,
    failures: BTreeMap<String, ExtractionFailure>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    failure_lines: BTreeMap<String, Vec<usize>>,
}

impl FileExtraction {
    // Counts the candidates that were available in the batch source read.
    fn from_reads(files: &[String], contents: &BTreeMap<String, String>) -> Self {
        Self::from_read_status(files, |file| contents.contains_key(file))
    }

    // Counts files whose contents or portable extraction facts were available.
    fn from_read_status(files: &[String], was_read: impl Fn(&str) -> bool) -> Self {
        let failures = files
            .iter()
            .filter(|file| !was_read(file))
            .map(|file| (file.clone(), ExtractionFailure::FileReadFailed))
            .collect::<BTreeMap<_, _>>();
        let read = files.len() - failures.len();
        Self {
            coverage: FileCoverage {
                discovered: files.len(),
                read,
                analyzed: read,
                failed: failures.len(),
            },
            failures,
            failure_lines: BTreeMap::new(),
        }
    }

    // Descuenta un archivo que se pudo leer, pero cuya extracción falló.
    fn record_parse_failure(&mut self, file: &str) {
        self.record_incomplete(file, ExtractionFailure::FileParseFailed);
    }

    // Descuenta la cobertura de un archivo cuando se perdió parte de su evidencia.
    fn record_incomplete(&mut self, file: &str, code: ExtractionFailure) {
        if self.failures.insert(file.to_owned(), code).is_none() {
            self.coverage.analyzed -= 1;
            self.coverage.failed += 1;
        }
    }

    // Añade el contexto de repositorio y revisión a fallos portables que también se cachean.
    fn append_diagnostics(
        &self,
        diagnostics: &mut Vec<ExtractionDiagnostic>,
        repo: &str,
        revision: &str,
        stage: ExtractionStage,
    ) {
        for (file, code) in &self.failures {
            let lines = self.failure_lines.get(file);
            let positions = lines
                .into_iter()
                .flatten()
                .copied()
                .map(Some)
                .chain(lines.is_none().then_some(None));
            diagnostics.extend(positions.map(|line| ExtractionDiagnostic {
                repo: repo.to_owned(),
                revision: revision.to_owned(),
                file: file.clone(),
                stage,
                code: *code,
                line,
                json_pointer: None,
                remediation: code.remediation().to_owned(),
            }));
        }
    }
}

/// Runs a full cross-repository impact analysis without mutating any repository's working tree,
/// using the SQLite incremental extraction cache by default.
pub fn run_analysis(req: &AnalyzeRequest) -> Result<AnalysisReport> {
    run_analysis_with_options(req, false)
}

/// Runs a full cross-repository impact analysis without mutating any repository's working tree.
///
/// Supports producers configured with:
/// - `openapi` specification (OpenAPI 3.0/3.1 YAML or JSON)
/// - `routes` code extraction (Express, Fastify, Laravel, FastAPI, or Flask) without requiring OpenAPI
/// - Both `openapi` and `routes` (also reporting discrepancies between spec and code)
///
/// When `no_cache` is `false`, per-repository consumer AST extractions are served from and
/// persisted to the SQLite incremental cache keyed by `(repo, commit_sha, config_hash, schema_version)`.
// Ejecuta el análisis portable sin incluir rutas absolutas de los checkouts.
pub fn run_analysis_with_options(req: &AnalyzeRequest, no_cache: bool) -> Result<AnalysisReport> {
    run_analysis_with_local_paths(req, no_cache, false)
}

// Conserva la revisión HEAD de los consumidores al pedir solo el mapa local.
pub fn run_analysis_with_local_paths(
    req: &AnalyzeRequest,
    no_cache: bool,
    include_repo_roots: bool,
) -> Result<AnalysisReport> {
    run_analysis_with_consumer_revision(req, no_cache, include_repo_roots, ConsumerRevision::Head)
}

// Analyze the selected snapshots and rebuild extraction on cache misses.
pub fn run_analysis_with_consumer_revision(
    req: &AnalyzeRequest,
    no_cache: bool,
    include_repo_roots: bool,
    consumer_revision: ConsumerRevision,
) -> Result<AnalysisReport> {
    let config = WorkspaceConfig::load_from_path(&req.config_path)?;
    let config_dir = config_directory(&req.config_path);

    let target_service = config.find_service(&req.target_repo).ok_or_else(|| {
        LaineError::ConfigInvalid(format!(
            "service '{}' not found in {}",
            req.target_repo,
            req.config_path.display()
        ))
    })?;

    if target_service.openapi.is_none() && target_service.routes.is_none() {
        let mut message = format!(
            "service '{}' must configure `openapi` and/or `routes` in {}",
            req.target_repo,
            req.config_path.display()
        );
        let candidates: std::collections::BTreeSet<_> = config
            .services
            .iter()
            .filter(|service| service.openapi.is_some() || service.routes.is_some())
            .map(|service| service.name.as_str())
            .collect();
        if !candidates.is_empty() {
            message.push_str(". Choose a configured producer:\n");
            message.push_str(
                &candidates
                    .iter()
                    .map(|name| {
                        format!(
                            "  laine check --config \"{}\" --repo \"{name}\"",
                            req.config_path.display()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        return Err(LaineError::ConfigInvalid(message));
    }

    let producer_git = service_checkout(config_dir, target_service);
    let base_sha = producer_git.resolve_revision(&req.base_rev)?;
    let head_sha = producer_git.resolve_revision(&req.head_rev)?;

    let mut graph = DependencyGraph::new();
    graph.add_repository(&target_service.name);

    let mut files_analyzed = 0usize;
    let mut producer_base = FileCoverage::default();
    let mut producer_head = FileCoverage::default();
    let mut diagnostics = Vec::new();
    let mut route_changes = Vec::new();
    let mut routes_complete = true;
    let mut discrepancies: Vec<ContractDiscrepancy> = Vec::new();
    let mut route_locations: BTreeMap<(String, HttpMethod, String), (String, usize)> =
        BTreeMap::new();
    let mut base_source_file = String::new();
    let mut head_source_file = String::new();

    // 1. Optional OpenAPI producer contract analysis
    let mut head_contract = None;
    let mut base_contract = None;
    let mut head_openapi_complete = true;
    if let Some(openapi_rel) = target_service.openapi.as_deref() {
        let (base_document, head_document) = read_openapi_snapshots(
            &producer_git,
            &base_sha,
            &head_sha,
            target_service,
            openapi_rel,
        )?;
        let before = base_document.extract(&producer_git, &base_sha, &target_service.name)?;
        let after = head_document.extract(&producer_git, &head_sha, &target_service.name)?;
        producer_base = record_openapi_coverage(
            &before,
            &mut diagnostics,
            &target_service.name,
            &base_sha,
            ExtractionStage::ProducerBase,
        );
        producer_head = record_openapi_coverage(
            &after,
            &mut diagnostics,
            &target_service.name,
            &head_sha,
            ExtractionStage::ProducerHead,
        );
        files_analyzed += producer_base.analyzed;
        head_openapi_complete = after.diagnostics.is_empty();
        register_contract_fields(&mut graph, &before.contract);
        base_source_file = base_document.file;
        head_source_file = head_document.file;
        base_contract = Some(before.contract);
        head_contract = Some(after.contract);
    }

    // 2. Extract route evidence and use code-first contracts when OpenAPI is absent.
    if let Some(route_cfg) = target_service.routes.as_ref() {
        let base = extract_producer_routes(&producer_git, target_service, &base_sha, route_cfg)?;
        let head = extract_producer_routes(&producer_git, target_service, &head_sha, route_cfg)?;
        files_analyzed += base.extraction.coverage.analyzed;
        producer_base.accumulate(base.extraction.coverage);
        producer_head.accumulate(head.extraction.coverage);
        base.extraction.append_diagnostics(
            &mut diagnostics,
            &target_service.name,
            &base_sha,
            ExtractionStage::ProducerBase,
        );
        head.extraction.append_diagnostics(
            &mut diagnostics,
            &target_service.name,
            &head_sha,
            ExtractionStage::ProducerHead,
        );

        for route in &base.routes {
            graph.add_endpoint(
                &route.endpoint.service,
                route.endpoint.method,
                &route.endpoint.normalized_path,
            );
            route_locations
                .entry((
                    route.endpoint.service.clone(),
                    route.endpoint.method,
                    canonical_route_key(&route.endpoint.normalized_path),
                ))
                .or_insert_with(|| (route.file.clone(), route.line));
        }

        routes_complete = base.routes_complete && head.routes_complete;
        if routes_complete {
            route_changes = diff_routes(&base.routes, &head.routes);
        }

        if head.routes_complete
            && head_openapi_complete
            && let Some(head_openapi) = head_contract.as_ref()
        {
            discrepancies = detect_openapi_discrepancies(head_openapi, &head.routes);
        }
        if target_service.openapi.is_none() {
            if let Some(contract) = &base.contract {
                register_contract_fields(&mut graph, contract);
            }
            base_contract = base.contract;
            head_contract = head.contract;
        }
    }

    let mut contract_changes = Vec::new();
    if let (Some(base), Some(head)) = (&base_contract, &head_contract) {
        contract_changes = diff_contracts(base, head);
        // Unresolved mounts make missing code-first endpoints uncertain.
        if target_service.openapi.is_none() && !routes_complete {
            contract_changes
                .retain(|change| !matches!(change, ContractChange::EndpointRemoved { .. }));
        }
    }
    let removed_endpoints: HashSet<_> = contract_changes
        .iter()
        .filter_map(|change| match change {
            ContractChange::EndpointRemoved { endpoint } => Some((
                endpoint.service.clone(),
                endpoint.method,
                canonical_route_key(&endpoint.normalized_path),
            )),
            _ => None,
        })
        .collect();
    contract_changes.extend(route_changes.into_iter().filter(|change| {
        let endpoint = change.endpoint();
        !removed_endpoints.contains(&(
            endpoint.service.clone(),
            endpoint.method,
            canonical_route_key(&endpoint.normalized_path),
        ))
    }));

    let ConsumerGraphExtraction {
        coverage: consumers,
        diagnostics: consumer_diagnostics,
        unresolved_calls,
        revisions: consumer_revisions,
    } = populate_consumers_into_graph(
        &config,
        &req.config_path,
        consumer_revision,
        no_cache,
        &mut graph,
    )?;
    files_analyzed += consumers.analyzed;
    diagnostics.extend(consumer_diagnostics);

    let stats = AnalysisStats {
        repositories: config.services.len(),
        files_analyzed,
        graph_nodes: graph.node_count(),
        graph_edges: graph.edge_count(),
    };

    let mut report = analyze_impact(
        &graph,
        ImpactInput {
            target_repo: &target_service.name,
            base_rev: &base_sha,
            head_rev: &head_sha,
            base_source_file: &base_source_file,
            head_source_file: &head_source_file,
            base_contract: base_contract.as_ref(),
            head_contract: head_contract.as_ref(),
            route_locations,
            changes: contract_changes,
            unresolved_calls,
            discrepancies,
            stats,
        },
    );

    filter_ignored_findings(&mut report, &config.policy);
    diagnostics.sort();
    report.coverage = Some(AnalysisCoverage {
        complete: diagnostics.is_empty(),
        producer_base,
        producer_head,
        consumers,
    });
    report.diagnostics = diagnostics;
    let policy = evaluate_policy(&report, &config.policy);
    report.exit_code = Some(policy.exit_code);
    report.policy = Some(policy);
    report.workspace = Some(workspace_identity(
        &config,
        &req.config_path,
        include_repo_roots,
    ));
    report.consumer_revisions = consumer_revisions;

    Ok(report)
}

// Registers the base contract's endpoint and response field nodes for impact matching.
fn register_contract_fields(graph: &mut DependencyGraph, contract: &ApiContract) {
    for (id, endpoint) in &contract.endpoints {
        graph.add_endpoint(&id.service, id.method, &id.normalized_path);
        for fields in endpoint.responses.values() {
            for field in fields.keys() {
                graph.add_schema_field(&id.service, id.method, &id.normalized_path, field);
            }
        }
    }
}

#[derive(Default)]
struct ProducerCatalog {
    endpoints: BTreeMap<(HttpMethod, String), (EndpointId, ProducerEvidence)>,
    coverage: FileCoverage,
    diagnostics: Vec<ExtractionDiagnostic>,
    contract: Option<(String, ApiContract)>,
    route_locations: BTreeMap<(String, HttpMethod, String), (String, usize)>,
}

// Load producer declarations from the requested snapshot and prefer OpenAPI for shared routes.
fn load_producer_catalog(
    git: &GitRepo,
    revision: &str,
    service: &ServiceConfig,
) -> Result<ProducerCatalog> {
    let mut catalog = ProducerCatalog::default();
    if let Some(openapi) = &service.openapi {
        let path = service.scope_path(&to_git_posix_path(openapi));
        let snapshot = OpenApiSnapshot::read(git, revision, &path)?;
        let extraction = snapshot.extract(git, revision, &service.name)?;
        catalog.coverage = record_openapi_coverage(
            &extraction,
            &mut catalog.diagnostics,
            &service.name,
            revision,
            ExtractionStage::ProducerHead,
        );
        for (endpoint, contract) in &extraction.contract.endpoints {
            let evidence = contract.source().map_or_else(
                || ProducerEvidence {
                    file: snapshot.file.clone(),
                    ..ProducerEvidence::default()
                },
                producer_evidence_from_source,
            );
            catalog.register(endpoint.clone(), evidence);
        }
        catalog.contract = Some((snapshot.file, extraction.contract));
    }

    if let Some(routes) = &service.routes {
        let snapshot = extract_producer_routes(git, service, revision, routes)?;
        catalog.coverage.accumulate(snapshot.extraction.coverage);
        snapshot.extraction.append_diagnostics(
            &mut catalog.diagnostics,
            &service.name,
            revision,
            ExtractionStage::ProducerHead,
        );
        if service.openapi.is_none()
            && let Some(contract) = snapshot.contract
        {
            for (endpoint, definition) in &contract.endpoints {
                let evidence = definition
                    .source()
                    .map_or_else(ProducerEvidence::default, producer_evidence_from_source);
                catalog.register(endpoint.clone(), evidence);
            }
            catalog.contract = Some((String::new(), contract));
        }
        for route in snapshot.routes {
            catalog
                .route_locations
                .entry((
                    route.endpoint.service.clone(),
                    route.endpoint.method,
                    canonical_route_key(&route.endpoint.normalized_path),
                ))
                .or_insert_with(|| (route.file.clone(), route.line));
            catalog.register(
                route.endpoint,
                ProducerEvidence {
                    file: route.file,
                    line: Some(route.line),
                    ..ProducerEvidence::default()
                },
            );
        }
    }
    Ok(catalog)
}

// Preserves source spans for route declarations and pointers for OpenAPI operations.
fn producer_evidence_from_source(source: &ContractSource) -> ProducerEvidence {
    ProducerEvidence {
        file: source.file.clone(),
        line: source.span.as_ref().map(|span| span.line),
        span: source.span.clone(),
        json_pointer: (!source.pointer.is_empty()).then(|| source.pointer.clone()),
        ..ProducerEvidence::default()
    }
}

impl ProducerCatalog {
    // Store the first declaration of each canonical route identity.
    fn register(&mut self, endpoint: EndpointId, evidence: ProducerEvidence) {
        let key = (
            endpoint.method,
            canonical_route_key(&endpoint.normalized_path),
        );
        self.endpoints.entry(key).or_insert((endpoint, evidence));
    }

    // Register every declaration before assigning consumer calls to routes.
    fn graph(&self) -> DependencyGraph {
        let mut graph = DependencyGraph::new();
        for (endpoint, _) in self.endpoints.values() {
            graph.add_endpoint(
                &endpoint.service,
                endpoint.method,
                &endpoint.normalized_path,
            );
        }
        graph
    }

    // Prefer the canonical key before considering compatible route patterns.
    fn matches(
        &self,
        method: HttpMethod,
        normalized_path: &str,
    ) -> Vec<&(EndpointId, ProducerEvidence)> {
        let canonical = canonical_route_key(normalized_path);
        if let Some(exact) = self.endpoints.get(&(method, canonical.clone())) {
            return vec![exact];
        }
        self.endpoints
            .iter()
            .filter(|((candidate_method, path), _)| {
                *candidate_method == method && routes_match(path, &canonical)
            })
            .map(|(_, entry)| entry)
            .collect()
    }
}

/// Evaluate one hypothetical change against producer and consumer snapshots.
pub fn run_simulation(
    req: &SimulateRequest,
    no_cache: bool,
    include_repo_roots: bool,
    consumer_revision: ConsumerRevision,
) -> Result<AnalysisReport> {
    let cwd = std::env::current_dir().map_err(|source| LaineError::Io {
        path: ".".into(),
        source,
    })?;
    run_simulation_from_cwd(req, &cwd, no_cache, include_repo_roots, consumer_revision)
}

// Allow MCP calls to discover workspaces relative to a caller-supplied directory.
pub(crate) fn run_simulation_from_cwd(
    req: &SimulateRequest,
    cwd: &Path,
    no_cache: bool,
    include_repo_roots: bool,
    consumer_revision: ConsumerRevision,
) -> Result<AnalysisReport> {
    let context = resolve_context_from_cwd(
        cwd,
        req.config_path.as_deref(),
        req.workspace.as_deref(),
        req.service.as_deref(),
        &WorkspaceRegistry::default_path()?,
    )?;
    let config = WorkspaceConfig::load_from_path(&context.config_path)?;
    let service = config.find_service(&context.repo_name).ok_or_else(|| {
        LaineError::ConfigInvalid(format!("service '{}' not found", context.repo_name))
    })?;
    let git = service_checkout(config_directory(&context.config_path), service);
    let revision = git.resolve_revision(&req.producer_revision)?;
    let catalog = load_producer_catalog(&git, &revision, service)?;
    let mut graph = catalog.graph();
    let normalized_path = normalize_route_path(&[], &req.path);
    let endpoint = match catalog.matches(req.method, &normalized_path).as_slice() {
        [(endpoint, _)] => endpoint.clone(),
        [] => {
            graph.add_endpoint(&service.name, req.method, &normalized_path);
            EndpointId {
                service: service.name.clone(),
                method: req.method,
                normalized_path,
            }
        }
        _ => {
            return Err(LaineError::ConfigInvalid(
                "The path matches multiple producer routes. Select an exact route template.".into(),
            ));
        }
    };
    let ProducerCatalog {
        coverage: producer,
        mut diagnostics,
        contract,
        route_locations,
        ..
    } = catalog;
    let (source_file, contract) = match &contract {
        Some((file, contract)) => (file.as_str(), Some(contract)),
        None => ("", None),
    };
    let change = req.change.to_contract_change(endpoint, contract);
    let ConsumerGraphExtraction {
        coverage: consumers,
        diagnostics: consumer_diagnostics,
        unresolved_calls,
        revisions: consumer_revisions,
    } = populate_consumers_into_graph(
        &config,
        &context.config_path,
        consumer_revision,
        no_cache,
        &mut graph,
    )?;
    diagnostics.extend(consumer_diagnostics);
    diagnostics.sort();

    let mut report = analyze_impact(
        &graph,
        ImpactInput {
            target_repo: &service.name,
            base_rev: &revision,
            head_rev: &revision,
            base_source_file: source_file,
            head_source_file: source_file,
            base_contract: contract,
            head_contract: contract,
            route_locations,
            changes: vec![change],
            unresolved_calls,
            discrepancies: Vec::new(),
            stats: AnalysisStats {
                repositories: config.services.len(),
                files_analyzed: producer.analyzed + consumers.analyzed,
                graph_nodes: graph.node_count(),
                graph_edges: graph.edge_count(),
            },
        },
    );
    filter_ignored_findings(&mut report, &config.policy);
    report.coverage = Some(AnalysisCoverage {
        complete: diagnostics.is_empty(),
        producer_base: producer,
        producer_head: producer,
        consumers,
    });
    report.diagnostics = diagnostics;
    let policy = evaluate_policy(&report, &config.policy);
    report.exit_code = Some(policy.exit_code);
    report.policy = Some(policy);
    report.workspace = Some(workspace_identity(
        &config,
        &context.config_path,
        include_repo_roots,
    ));
    report.consumer_revisions = consumer_revisions;
    Ok(report)
}

impl SimulatedChange {
    // Resolve prior response types from the chosen producer snapshot when available.
    fn to_contract_change(
        &self,
        endpoint: EndpointId,
        contract: Option<&ApiContract>,
    ) -> ContractChange {
        let previous_type = |status_code: &str, field_path: &str| {
            contract
                .and_then(|contract| contract.endpoints.get(&endpoint))
                .and_then(|definition| definition.responses.get(status_code))
                .and_then(|fields| fields.get(field_path))
                .map_or_else(|| "unknown".into(), |field| field.field_type.clone())
        };
        let normalize_type = |label: &str| {
            label
                .split('|')
                .map(str::trim)
                .collect::<Vec<_>>()
                .join(" | ")
        };

        match self {
            Self::RemoveEndpoint => ContractChange::EndpointRemoved { endpoint },
            Self::RemoveResponseField {
                field_path,
                status_code,
            } => {
                let previous_type = previous_type(status_code, field_path);
                ContractChange::ResponseFieldRemoved {
                    endpoint,
                    status_code: status_code.clone(),
                    field_path: field_path.clone(),
                    previous_type,
                }
            }
            Self::ChangeResponseFieldType {
                field_path,
                status_code,
                new_type,
            } => {
                let previous_type = previous_type(status_code, field_path);
                ContractChange::ResponseFieldTypeChanged {
                    endpoint,
                    status_code: status_code.clone(),
                    field_path: field_path.clone(),
                    previous_type,
                    new_type: normalize_type(new_type),
                }
            }
            Self::MakeResponseFieldOptional {
                field_path,
                status_code,
            } => ContractChange::ResponseFieldMadeOptional {
                endpoint,
                status_code: status_code.clone(),
                field_path: field_path.clone(),
            },
            Self::AddRequiredRequestField {
                field_path,
                field_type,
            } => ContractChange::RequestFieldAddedRequired {
                endpoint,
                field_path: field_path.clone(),
                field_type: normalize_type(field_type),
            },
            Self::AddRequiredParam {
                location,
                name,
                param_type,
            } => ContractChange::RequiredParameterAdded {
                endpoint,
                location: location.clone(),
                name: name.clone(),
                param_type: normalize_type(param_type),
            },
        }
    }
}

/// Query consumer dependencies without comparing producer revisions or evaluating impact policy.
pub fn query_endpoint_consumers(
    req: &ConsumersRequest,
    no_cache: bool,
    include_repo_roots: bool,
    consumer_revision: ConsumerRevision,
) -> Result<EndpointConsumersReport> {
    let config = WorkspaceConfig::load_from_path(&req.config_path)?;
    let service = config.find_service(&req.service).ok_or_else(|| {
        LaineError::ConfigInvalid(format!(
            "service '{}' not found in {}",
            req.service,
            req.config_path.display()
        ))
    })?;
    let config_dir = config_directory(&req.config_path);
    let git = service_checkout(config_dir, service);
    let producer_revision = git.resolve_revision(&req.producer_rev)?;
    let catalog = load_producer_catalog(&git, &producer_revision, service)?;
    let mut graph = catalog.graph();
    let normalized_path = normalize_route_path(&[], &req.path);
    let matches = catalog.matches(req.method, &normalized_path);
    let matched_endpoints = matches
        .iter()
        .map(|(endpoint, _)| endpoint.clone())
        .collect::<Vec<_>>();
    let producer_evidence = matches
        .first()
        .map(|(endpoint, evidence)| ProducerEvidence {
            repo: endpoint.service.clone(),
            revision: producer_revision.clone(),
            description: format!("{} {}", endpoint.method.as_str(), endpoint.normalized_path),
            ..evidence.clone()
        });
    let ProducerCatalog {
        coverage: producer,
        mut diagnostics,
        ..
    } = catalog;
    let in_catalog = !matched_endpoints.is_empty();
    let fallback = EndpointId {
        service: req.service.clone(),
        method: req.method,
        normalized_path: normalized_path.clone(),
    };
    let queried_endpoints = if in_catalog {
        matched_endpoints.as_slice()
    } else {
        graph.add_endpoint(&req.service, req.method, &normalized_path);
        std::slice::from_ref(&fallback)
    };

    let ConsumerGraphExtraction {
        coverage: consumers,
        diagnostics: consumer_diagnostics,
        mut unresolved_calls,
        revisions: consumer_revisions,
    } = populate_consumers_into_graph(
        &config,
        &req.config_path,
        consumer_revision,
        no_cache,
        &mut graph,
    )?;
    diagnostics.extend(consumer_diagnostics);
    diagnostics.sort();
    unresolved_calls.sort_by(|a, b| {
        (&a.repo, &a.evidence.file, a.evidence.line, &a.reason).cmp(&(
            &b.repo,
            &b.evidence.file,
            b.evidence.line,
            &b.reason,
        ))
    });

    // Merge evidence assigned to several routes while retaining distinct field reads on one line.
    let mut direct = BTreeMap::new();
    let mut fields_read = BTreeSet::new();
    for endpoint in queried_endpoints {
        let hits = if let Some(field) = &req.field {
            consumers_for_field(&graph, endpoint, field)
        } else {
            fields_read.extend(graph.fields_read_on_endpoint(
                &endpoint.service,
                endpoint.method,
                &endpoint.normalized_path,
            ));
            consumers_for_endpoint(&graph, endpoint)
        };
        for hit in hits {
            let key = (
                hit.repo.clone(),
                hit.evidence.file.clone(),
                hit.evidence.line,
                hit.evidence.snippet.clone(),
            );
            if direct
                .get(&key)
                .is_none_or(|prev: &AffectedConsumer| prev.confidence < hit.confidence)
            {
                direct.insert(key, hit);
            }
        }
    }
    let consumers_found: Vec<_> = direct.into_values().collect();
    let direct_repos = consumers_found.iter().map(|hit| hit.repo.clone()).collect();
    let indirect_consumers = compute_indirect_consumers(&graph, &req.service, &direct_repos);

    Ok(EndpointConsumersReport {
        schema_version: 1,
        service: req.service.clone(),
        method: req.method,
        queried_path: req.path.clone(),
        normalized_path,
        field: req.field.clone(),
        producer_revision,
        in_catalog,
        matched_endpoints,
        producer_evidence,
        coverage: ConsumersCoverage {
            complete: diagnostics.is_empty(),
            producer,
            consumers,
        },
        diagnostics,
        exit_code: 0,
        workspace: Some(workspace_identity(
            &config,
            &req.config_path,
            include_repo_roots,
        )),
        consumer_revisions,
        stats: AnalysisStats {
            repositories: config.services.len(),
            files_analyzed: producer.analyzed + consumers.analyzed,
            graph_nodes: graph.node_count(),
            graph_edges: graph.edge_count(),
        },
        consumers: consumers_found,
        indirect_consumers,
        fields_read: fields_read.into_iter().collect(),
        unresolved_calls,
    })
}

#[derive(Default)]
struct ConsumerGraphExtraction {
    coverage: FileCoverage,
    diagnostics: Vec<ExtractionDiagnostic>,
    unresolved_calls: Vec<UnresolvedCall>,
    revisions: BTreeMap<String, String>,
}

// Apply consumer snapshots in bounded batches using the shared extraction cache.
fn populate_consumers_into_graph(
    config: &WorkspaceConfig,
    config_path: &Path,
    consumer_revision: ConsumerRevision,
    no_cache: bool,
    graph: &mut DependencyGraph,
) -> Result<ConsumerGraphExtraction> {
    let config_dir = config_directory(config_path);
    let config_hash = compute_config_hash(config);
    let cache = if no_cache {
        None
    } else {
        resolve_cache_path(config_path, config.cache_path.as_deref())
            .and_then(|path| IndexCache::open(&path))
            .ok()
            .map(Mutex::new)
    };

    let mut extraction = ConsumerGraphExtraction::default();
    for services in config.services.chunks(CONSUMER_REPO_BATCH_SIZE) {
        // Read cache entries on this thread. Mutable snapshots reuse the inputs hashed for their key.
        let jobs: Vec<_> = services
            .iter()
            .map(|service| {
                let git = service_checkout(config_dir, service);
                let revision = git.resolve_revision(consumer_revision.git_revision())?;
                let inputs =
                    if cache.is_some() && !matches!(consumer_revision, ConsumerRevision::Head) {
                        Some(load_consumer_inputs(&git, &revision, service)?)
                    } else {
                        None
                    };
                let cache_key = match &inputs {
                    Some(inputs) => inputs.cache_key(&revision)?,
                    None => revision.clone(),
                };
                let cached = cache
                    .as_ref()
                    .and_then(|db| {
                        db.lock()
                            .ok()?
                            .get_repo_snapshot(&service.name, &cache_key, &config_hash)
                            .ok()
                            .flatten()
                    })
                    .and_then(|raw| serde_json::from_str::<CachedConsumerRepo>(&raw).ok());
                let work = match cached {
                    Some(snapshot) => ConsumerRepoWork::Cached(snapshot),
                    None => ConsumerRepoWork::Extract { git, inputs },
                };
                Ok(ConsumerRepoJob {
                    revision,
                    cache_key,
                    work,
                })
            })
            .collect();

        // Indexed Rayon collection keeps results in configuration order.
        let extract = |(job, service): (Result<ConsumerRepoJob>, &ServiceConfig)| -> Result<_> {
            let ConsumerRepoJob {
                revision,
                cache_key,
                work,
            } = job?;
            let (snapshot, cache_miss) = match work {
                ConsumerRepoWork::Cached(snapshot) => (snapshot, false),
                ConsumerRepoWork::Extract { git, inputs } => {
                    let inputs = match inputs {
                        Some(inputs) => inputs,
                        None => load_consumer_inputs(&git, &revision, service)?,
                    };
                    let context = ConsumerExtraction {
                        git: &git,
                        revision: &revision,
                        consumer: &service.name,
                        config_hash: &config_hash,
                        cache: cache.as_ref(),
                    };
                    (
                        extract_consumer_repo(inputs, config, service, &context)?,
                        true,
                    )
                }
            };
            Ok((revision, cache_key, snapshot, cache_miss))
        };
        let misses = jobs
            .iter()
            .filter(|job| {
                matches!(
                    job,
                    Ok(ConsumerRepoJob {
                        work: ConsumerRepoWork::Extract { .. },
                        ..
                    })
                )
            })
            .count();
        let snapshots: Vec<_> = if misses > 1 {
            jobs.into_par_iter().zip(services).map(extract).collect()
        } else {
            jobs.into_iter().zip(services).map(extract).collect()
        };

        // Persist and apply each snapshot in configuration order before loading the next batch.
        for (service, result) in services.iter().zip(snapshots) {
            let (revision, cache_key, snapshot, cache_miss) = result?;
            if cache_miss
                && let Some(db) = cache.as_ref().and_then(|db| db.lock().ok())
                && let Ok(payload) = serde_json::to_string(&snapshot)
            {
                let _ = db.put_repo_snapshot(&service.name, &cache_key, &config_hash, &payload);
            }
            graph.add_repository(&service.name);
            apply_cached_consumer_repo(
                &service.name,
                &revision,
                &snapshot,
                graph,
                &mut extraction.unresolved_calls,
            );
            extraction.coverage.accumulate(snapshot.extraction.coverage);
            snapshot.extraction.append_diagnostics(
                &mut extraction.diagnostics,
                &service.name,
                &revision,
                ExtractionStage::Consumer,
            );
            extraction.revisions.insert(service.name.clone(), revision);
        }
    }
    Ok(extraction)
}

// Describe the workspace and optionally expose the absolute repository roots.
// Keep evidence paths relative to the Git checkout when local roots are requested.
fn workspace_identity(
    config: &WorkspaceConfig,
    config_path: &Path,
    include_repo_roots: bool,
) -> WorkspaceIdentity {
    let config_dir = config_directory(config_path);
    let id = workspace_identifier(config_path);
    let repo_roots = if include_repo_roots {
        config
            .services
            .iter()
            .map(|service| {
                let git = service_checkout(config_dir, service);
                let path = normalize_absolute_path(git.root());
                (service.name.clone(), path.to_string_lossy().into_owned())
            })
            .collect()
    } else {
        BTreeMap::new()
    };
    WorkspaceIdentity { id, repo_roots }
}

/// Pre-computes and persists consumer AST extraction snapshots for every repository declared
/// in `config_path`, populating the SQLite incremental cache for subsequent `laine analyze` runs.
/// Requires a writable cache when indexing is requested explicitly.
pub fn index_workspace(config_path: &Path) -> Result<IndexSummary> {
    let config = WorkspaceConfig::load_from_path(config_path)?;
    let config_dir = config_directory(config_path);
    let cache_path = resolve_cache_path(config_path, config.cache_path.as_deref())?;
    let cache = Mutex::new(IndexCache::open(&cache_path)?);
    let config_hash = compute_config_hash(&config);

    let mut repos_indexed = 0usize;
    let mut cache_hits = 0usize;
    let mut cache_misses = 0usize;

    for service in &config.services {
        let git = service_checkout(config_dir, service);
        let head_sha = git.resolve_revision("HEAD")?;

        let is_valid_hit = cache
            .lock()
            .expect("index cache lock is used by this thread only")
            .get_repo_snapshot(&service.name, &head_sha, &config_hash)?
            .and_then(|raw| serde_json::from_str::<CachedConsumerRepo>(&raw).ok())
            .is_some();

        if is_valid_hit {
            cache_hits += 1;
        } else {
            let context = ConsumerExtraction {
                git: &git,
                revision: &head_sha,
                consumer: &service.name,
                config_hash: &config_hash,
                cache: Some(&cache),
            };
            let inputs = load_consumer_inputs(&git, &head_sha, service)?;
            let snapshot = extract_consumer_repo(inputs, &config, service, &context)?;
            let payload = serde_json::to_string(&snapshot)
                .map_err(|err| LaineError::Cache(err.to_string()))?;
            cache
                .lock()
                .expect("index cache lock is used by this thread only")
                .put_repo_snapshot(&service.name, &head_sha, &config_hash, &payload)?;
            cache_misses += 1;
        }

        repos_indexed += 1;
    }

    Ok(IndexSummary {
        repos_indexed,
        cache_hits,
        cache_misses,
        cache_path,
    })
}

// Retain scoped snapshot identities and configs used to resolve imports and HTTP URLs.
fn load_consumer_inputs(
    git: &GitRepo,
    rev: &str,
    service: &ServiceConfig,
) -> Result<ConsumerInputs> {
    let worktree = rev == WORKTREE_REV;
    let mut blobs = if worktree {
        git.list_files(rev)?
            .into_iter()
            .map(|path| (path, None))
            .collect()
    } else {
        git.list_file_blobs(rev)?
    };
    let scope = service.snapshot_scope();
    let subdir = service.normalized_subdir();
    let ts_config_paths: Vec<_> = blobs
        .keys()
        .filter(|file| {
            is_tsconfig_file(file)
                && (scope.matches(file) || is_ancestor_config(file, subdir.as_deref()))
        })
        .cloned()
        .collect();
    blobs.retain(|file, _| scope.matches(file) || ts_config_paths.binary_search(file).is_ok());
    let php_config_dir = service.scope_path("config");
    let php_config_paths: Vec<_> = blobs
        .keys()
        .filter(|file| {
            file.rsplit_once('/')
                .is_some_and(|(dir, _)| dir == php_config_dir)
                && is_php_config_file(file)
                && scope.matches(file)
        })
        .cloned()
        .collect();
    let candidates: Vec<_> = blobs
        .keys()
        .filter(|file| {
            is_analyzable_ts_or_js(file) || is_analyzable_python(file) || is_analyzable_php(file)
        })
        .cloned()
        .collect();
    let mut source_pool = SourcePool::default();
    if worktree {
        let paths = candidates
            .iter()
            .chain(&ts_config_paths)
            .cloned()
            .collect::<Vec<_>>();
        source_pool.contents = git.read_files_batch(rev, &paths)?;
        source_pool.attempted.extend(paths);
        for (path, source) in &source_pool.contents {
            blobs.insert(
                path.clone(),
                Some(format!("fp:{}", stable_fingerprint(source.as_bytes()))),
            );
        }
    }
    Ok(ConsumerInputs {
        blobs,
        candidates,
        ts_config_paths,
        php_config_paths,
        source_pool,
    })
}

// Resolves the repository from portable facts, going back to source only for stage misses.
fn extract_consumer_repo(
    inputs: ConsumerInputs,
    config: &WorkspaceConfig,
    service: &ServiceConfig,
    context: &ConsumerExtraction<'_>,
) -> Result<CachedConsumerRepo> {
    let ConsumerInputs {
        blobs,
        candidates,
        ts_config_paths,
        php_config_paths,
        mut source_pool,
    } = inputs;
    let clients = config.clients_for_consumer(context.consumer);
    let ts_context = ExtractContext {
        services: &config.services,
        clients: &clients,
        env: &config.env,
    };
    let py_context = PyExtractContext {
        services: &config.services,
        clients: &clients,
        env: &config.env,
    };

    let (php_files, other_files): (Vec<_>, Vec<_>) =
        candidates.iter().partition(|file| is_analyzable_php(file));
    let plans = ts_config_paths
        .iter()
        .map(|file| (file.as_str(), "ts_config", ""))
        .chain(
            php_config_paths
                .iter()
                .map(|file| (file.as_str(), "php_config", "")),
        )
        .chain(other_files.into_iter().map(|file| {
            let stage = if is_analyzable_python(file) {
                "py"
            } else {
                "ts_l1"
            };
            (file.as_str(), stage, "")
        }));
    let mut initial = context.blob_stage(&blobs, plans, &mut source_pool, |file, source| {
        if is_tsconfig_file(file) {
            InitialBlobFacts::Config(ResolverConfig::extract(source))
        } else if is_php_config_file(file) {
            InitialBlobFacts::PhpConfig(extract_php_config_file(file, source, &config.env))
        } else if is_analyzable_python(file) {
            let mut facts = extract_python_file(file, source, py_context);
            facts.clear_snippets();
            InitialBlobFacts::Python(facts)
        } else {
            let contracts = TypeContractModule::extract(file, source)
                .ok()
                .map(|mut module| {
                    module.clear_snippets();
                    Box::new(module)
                });
            InitialBlobFacts::TypeScript {
                axios: AxiosModuleFacts::extract(file, source, ts_context),
                contracts,
            }
        }
    })?;

    let mut type_registry = TypeContractRegistry::default();
    let mut axios_modules = BTreeMap::new();
    let mut configs = BTreeMap::new();
    let mut python = BTreeMap::new();
    let mut php_config = PhpConfigMap::new();
    // Load config first and tie the PHP stage to the config blobs in this service's scope.
    for file in &php_config_paths {
        if let Some(InitialBlobFacts::PhpConfig(values)) = initial.remove(file) {
            php_config.extend(values);
        }
    }
    let php_config_hash = if php_files.is_empty() {
        String::new()
    } else {
        let identities: Vec<_> = php_config_paths
            .iter()
            .map(|file| (file, blobs.get(file).and_then(Option::as_deref)))
            .collect();
        fingerprint_json(&(identities, &php_config))?
    };
    let php_context = PhpExtractContext {
        services: &config.services,
        clients: &clients,
        env: &config.env,
        config_values: &php_config,
    };
    initial.extend(
        context.blob_stage(
            &blobs,
            php_files
                .iter()
                .map(|file| (file.as_str(), "php", php_config_hash.as_str())),
            &mut source_pool,
            |file, source| {
                let mut facts = extract_php_file(file, source, php_context);
                facts.clear_snippets();
                InitialBlobFacts::Php(facts)
            },
        )?,
    );
    let mut extraction =
        FileExtraction::from_read_status(&candidates, |file| initial.contains_key(file));
    let mut php = BTreeMap::new();
    for (file, facts) in initial {
        match facts {
            InitialBlobFacts::Config(config) => {
                configs.insert(file, config);
            }
            InitialBlobFacts::Python(facts) => {
                python.insert(file, facts);
            }
            InitialBlobFacts::Php(facts) => {
                if facts.incomplete {
                    extraction.record_parse_failure(&file);
                }
                php.insert(file, facts);
            }
            InitialBlobFacts::PhpConfig(_) => {}
            InitialBlobFacts::TypeScript { axios, contracts } => {
                if let Some(module) = contracts {
                    type_registry.insert(file.clone(), *module);
                } else {
                    extraction.record_parse_failure(&file);
                }
                axios_modules.insert(file, axios);
            }
        }
    }
    let resolver = ModuleResolver::from_configs_in_dir(
        &blobs.keys().cloned().collect::<Vec<_>>(),
        &configs,
        service.normalized_subdir().as_deref(),
    );
    let resolve_import =
        |importer: &str, specifier: &str| resolver.resolve_import(importer, specifier);
    let axios_imports = resolve_axios_imports(&axios_modules, &resolve_import);
    let axios_hashes: BTreeMap<_, _> = if context.cache.is_some() {
        axios_imports
            .iter()
            .map(|(file, imports)| (file.as_str(), imports.fingerprint()))
            .collect()
    } else {
        BTreeMap::new()
    };
    let axios_hash = |file: &str| axios_hashes.get(file).map_or("", String::as_str);
    let ts_facts = context.blob_stage(
        &blobs,
        axios_modules
            .keys()
            .map(|file| (file.as_str(), "ts_l2", axios_hash(file))),
        &mut source_pool,
        |file, source| {
            extract_ts_blob(
                file,
                source,
                ts_context,
                axios_imports.get(file),
                !extraction.failures.contains_key(file),
            )
        },
    )?;

    // Compose per-file evidence and resolve response contracts against the current snapshot.
    let mut consumes = Vec::new();
    let mut field_reads = Vec::new();
    let mut unresolved_calls = Vec::new();
    let mut summaries = BTreeMap::new();
    let mut ts_facts = ts_facts;
    for file_path in &candidates {
        if let Some(extracted) = php.remove(file_path) {
            consumes.extend(extracted.calls.into_iter().map(|call| CachedConsumeEdge {
                file: file_path.clone(),
                target_service: call.service,
                method: call.method,
                normalized_path: call.normalized_path,
                line: call.line,
                request: call.request,
            }));
            field_reads.extend(
                extracted
                    .field_reads
                    .into_iter()
                    .map(|read| CachedFieldReadEdge {
                        file: file_path.clone(),
                        target_service: read.service,
                        method: read.method,
                        normalized_path: read.normalized_path,
                        field_path: read.field_path,
                        line: read.line,
                        call_file: file_path.clone(),
                        call_line: read.call_line,
                        confidence: Confidence::Confirmed,
                        custom_trace: Vec::new(),
                    }),
            );
            unresolved_calls.extend(extracted.unresolved_calls.into_iter().map(|call| {
                CachedUnresolvedCall {
                    file: file_path.clone(),
                    line: call.line,
                    reason: call.reason,
                }
            }));
            continue;
        }

        if let Some(extracted) = python.remove(file_path) {
            for call in &extracted.calls {
                consumes.push(CachedConsumeEdge {
                    file: file_path.clone(),
                    target_service: call.service.clone(),
                    method: call.method,
                    normalized_path: call.normalized_path.clone(),
                    line: call.line,
                    request: call.request.clone(),
                });
            }

            for read in &extracted.field_reads {
                if let Some(call) = extracted.calls.get(read.call_id) {
                    field_reads.push(CachedFieldReadEdge {
                        file: file_path.clone(),
                        target_service: call.service.clone(),
                        method: call.method,
                        normalized_path: call.normalized_path.clone(),
                        field_path: read.field_path.clone(),
                        line: read.line,
                        call_file: file_path.clone(),
                        call_line: call.line,
                        confidence: Confidence::Confirmed,
                        custom_trace: Vec::new(),
                    });
                }
            }

            for item in extracted.unresolved_calls {
                unresolved_calls.push(CachedUnresolvedCall {
                    file: file_path.clone(),
                    line: item.line,
                    reason: item.reason,
                });
            }

            continue;
        }

        let Some(facts) = ts_facts.remove(file_path) else {
            continue;
        };
        let Some(extracted) = facts.extraction else {
            extraction.record_parse_failure(file_path);
            continue;
        };
        if let Some(summary) = facts.summary {
            summaries.insert(file_path.clone(), summary);
        }

        for call in &extracted.calls {
            consumes.push(CachedConsumeEdge {
                file: file_path.clone(),
                target_service: call.service.clone(),
                method: call.method,
                normalized_path: call.normalized_path.clone(),
                line: call.line,
                request: call.request.clone(),
            });

            if let Some(references) = facts.response_references.get(&call.id) {
                for (type_file, field_def) in
                    type_registry.resolve_references(file_path, references, &resolver)
                {
                    field_reads.push(CachedFieldReadEdge {
                        file: type_file,
                        target_service: call.service.clone(),
                        method: call.method,
                        normalized_path: call.normalized_path.clone(),
                        field_path: field_def.field_path,
                        line: field_def.line,
                        call_file: file_path.clone(),
                        call_line: call.line,
                        confidence: Confidence::Likely,
                        custom_trace: Vec::new(),
                    });
                }
            }
        }

        for read in &extracted.field_reads {
            if let Some(call) = extracted.calls.get(read.call_id) {
                field_reads.push(CachedFieldReadEdge {
                    file: file_path.clone(),
                    target_service: call.service.clone(),
                    method: call.method,
                    normalized_path: call.normalized_path.clone(),
                    field_path: read.field_path.clone(),
                    line: read.line,
                    call_file: file_path.clone(),
                    call_line: call.line,
                    confidence: Confidence::Confirmed,
                    custom_trace: Vec::new(),
                });
            }
        }

        for item in extracted.unresolved_calls {
            unresolved_calls.push(CachedUnresolvedCall {
                file: file_path.clone(),
                line: item.line,
                reason: item.reason,
            });
        }
    }

    // Propagate summaries in memory and run the source-dependent pass only on misses.
    let propagated = propagate_summaries(&summaries, &resolve_import);
    let pass3_hashes: BTreeMap<_, _> = summaries
        .iter()
        .filter(|(_, summary)| summary.has_imports())
        .map(|(file, summary)| {
            let hash = if context.cache.is_some() {
                propagated.consumer_fingerprint(file, summary, axios_hash(file), &resolve_import)
            } else {
                String::new()
            };
            (file, hash)
        })
        .collect();
    let per_file_reads = context.blob_stage(
        &blobs,
        pass3_hashes
            .iter()
            .map(|(file, hash)| (file.as_str(), "ts_l3", hash.as_str())),
        &mut source_pool,
        |file, source| {
            let mut reads = propagated.consumer_reads(
                file,
                source,
                ts_context,
                &summaries[file],
                &resolve_import,
            );
            for read in &mut reads {
                read.read_snippet.clear();
            }
            reads
        },
    )?;
    let cross = propagated.finish(per_file_reads.into_values().flatten().collect());
    for file in cross.limited_files {
        extraction.record_incomplete(&file, ExtractionFailure::DataflowLimitReached);
    }
    for item in cross.field_reads {
        field_reads.push(CachedFieldReadEdge {
            file: item.read_file,
            target_service: item.service,
            method: item.method,
            normalized_path: item.normalized_path,
            field_path: item.field_path,
            line: item.read_line,
            call_file: item.origin_file,
            call_line: item.origin_line,
            confidence: item.confidence,
            custom_trace: item.trace,
        });
    }

    consumes.sort_by(|a, b| {
        (
            &a.file,
            a.line,
            &a.target_service,
            a.method,
            &a.normalized_path,
        )
            .cmp(&(
                &b.file,
                b.line,
                &b.target_service,
                b.method,
                &b.normalized_path,
            ))
    });

    field_reads.sort_by(|a, b| {
        (
            &a.file,
            a.line,
            &a.call_file,
            a.call_line,
            &a.target_service,
            a.method,
            &a.normalized_path,
            &a.field_path,
            a.confidence,
        )
            .cmp(&(
                &b.file,
                b.line,
                &b.call_file,
                b.call_line,
                &b.target_service,
                b.method,
                &b.normalized_path,
                &b.field_path,
                b.confidence,
            ))
    });

    unresolved_calls
        .sort_by(|a, b| (&a.file, a.line, &a.reason).cmp(&(&b.file, b.line, &b.reason)));

    Ok(CachedConsumerRepo {
        extraction,
        consumes,
        field_reads,
        unresolved_calls,
    })
}

// Extracts Axios-dependent facts and removes original lines and type expressions before caching.
fn extract_ts_blob(
    file: &str,
    source: &str,
    context: ExtractContext<'_>,
    axios: Option<&FileAxiosImports>,
    summarize: bool,
) -> TsBlobFacts {
    let mut extraction = extract_file_with_imported_axios(file, source, context, axios).ok();
    let mut response_references = BTreeMap::new();
    let mut summary = None;
    if let Some(facts) = extraction.as_mut() {
        for call in &mut facts.calls {
            call.snippet.clear();
            if let Some(expression) = call.response_type.take() {
                response_references.insert(
                    call.id,
                    ResponseContractReferences::extract(&expression, call.response_type_is_schema),
                );
            }
        }
        for read in &mut facts.field_reads {
            read.snippet.clear();
        }
        for unresolved in &mut facts.unresolved_calls {
            unresolved.snippet.clear();
        }
        if summarize {
            let mut module = extract_module_summary(file, source, context, axios);
            module.clear_snippets();
            summary = Some(module);
        }
    }
    TsBlobFacts {
        extraction,
        summary,
        response_references,
    }
}

// Builds evidence descriptions from extracted facts and preserves each source location.
fn apply_cached_consumer_repo(
    service_name: &str,
    consumer_rev: &str,
    snapshot: &CachedConsumerRepo,
    graph: &mut DependencyGraph,
    unresolved_calls: &mut Vec<UnresolvedCall>,
) {
    for edge in &snapshot.consumes {
        graph.link_consumes_with_request(
            service_name,
            &edge.file,
            consumer_rev,
            &edge.target_service,
            edge.method,
            &edge.normalized_path,
            edge.line,
            "HTTP call",
            Some(&edge.request),
        );
    }

    for read in &snapshot.field_reads {
        graph.link_reads_field_with_trace(
            service_name,
            &read.file,
            consumer_rev,
            &read.target_service,
            read.method,
            &read.normalized_path,
            &read.field_path,
            read.line,
            &format!("Response field: {}", read.field_path),
            &read.call_file,
            read.call_line,
            read.confidence,
            &read.custom_trace,
        );
    }

    for unresolved in &snapshot.unresolved_calls {
        unresolved_calls.push(UnresolvedCall {
            repo: service_name.to_string(),
            evidence: Evidence {
                repo: service_name.to_string(),
                revision: consumer_rev.to_string(),
                file: unresolved.file.clone(),
                line: unresolved.line,
                snippet: "Unresolved HTTP call".into(),
            },
            reason: unresolved.reason.clone(),
        });
    }
}

/// Supply discovery with the framework paths from the analysis engine's snapshot extractor.
pub fn catalog_workspace_routes(
    git: &GitRepo,
    service: &ServiceConfig,
    revision: &str,
    route_cfg: &RouteSourceConfig,
) -> Vec<String> {
    extract_producer_routes(git, service, revision, route_cfg)
        .map(|snapshot| {
            snapshot
                .routes
                .into_iter()
                .map(|route| route.endpoint.normalized_path)
                .collect()
        })
        .unwrap_or_default()
}

/// Collect route snapshot failures, including Flask mounts, for workspace validation.
pub fn check_workspace_routes(
    git: &GitRepo,
    service: &ServiceConfig,
    revision: &str,
    route_cfg: &RouteSourceConfig,
) -> Result<Vec<(String, ExtractionFailure)>> {
    extract_route_snapshot(git, service, revision, route_cfg, true)
        .map(|snapshot| snapshot.extraction.failures.into_iter().collect())
}

struct RouteSnapshot {
    routes: Vec<ExtractedRoute>,
    extraction: FileExtraction,
    contract: Option<ApiContract>,
    // Schema failures affect coverage without making the route catalog incomplete.
    routes_complete: bool,
}

// Extract routes while preserving the analysis report's established coverage.
fn extract_producer_routes(
    git: &GitRepo,
    service: &ServiceConfig,
    rev: &str,
    route_cfg: &RouteSourceConfig,
) -> Result<RouteSnapshot> {
    extract_route_snapshot(git, service, rev, route_cfg, false)
}

// Extracts routes from the revision and maps failures to their source files.
fn extract_route_snapshot(
    git: &GitRepo,
    service: &ServiceConfig,
    rev: &str,
    route_cfg: &RouteSourceConfig,
    check_flask_mounts: bool,
) -> Result<RouteSnapshot> {
    let all_files = git.list_files(rev)?;
    let service_name = &service.name;
    let selected: BTreeSet<_> = route_cfg
        .snapshot_files()
        .into_iter()
        .map(|file| service.scope_path(&file))
        .collect();
    let scope = service.snapshot_scope();
    // Look for mounts and imports within the service scope in the same revision.
    let candidate_files: Vec<_> = all_files
        .iter()
        .filter(|file| {
            if selected.contains(file.as_str()) {
                return true;
            }
            if !scope.matches(file) {
                return false;
            }
            match route_cfg.framework {
                RouteFramework::Laravel => false,
                RouteFramework::Express => {
                    is_analyzable_ts_or_js(file)
                        && (selected.is_empty() || !file.to_ascii_lowercase().ends_with(".vue"))
                }
                RouteFramework::Fastify => {
                    is_analyzable_ts_or_js(file) && !file.to_ascii_lowercase().ends_with(".vue")
                }
                RouteFramework::FastApi => is_analyzable_python(file),
                RouteFramework::Flask => selected.is_empty() && is_analyzable_python(file),
            }
        })
        .cloned()
        .collect();

    let batch_contents = git.read_files_batch(rev, &candidate_files)?;
    let mut extraction = FileExtraction::from_reads(&candidate_files, &batch_contents);
    let prefix = route_cfg.prefix.as_deref();
    let mut contract = None;
    let mut schema_diagnostics = Vec::new();
    let snapshot = match route_cfg.framework {
        RouteFramework::Express | RouteFramework::Fastify => {
            let subdir = service.normalized_subdir();
            let config_files = all_files
                .iter()
                .filter(|file| {
                    is_tsconfig_file(file)
                        && (scope.matches(file) || is_ancestor_config(file, subdir.as_deref()))
                })
                .cloned()
                .collect::<Vec<_>>();
            let configs = git.read_files_batch(rev, &config_files)?;
            let tracked_files = all_files
                .into_iter()
                .filter(|file| selected.contains(file) || scope.matches(file))
                .collect::<Vec<_>>();
            let resolver = ModuleResolver::from_git_snapshot_in_dir(
                &tracked_files,
                &configs,
                subdir.as_deref(),
            );
            let (snapshot, errors) = if route_cfg.framework == RouteFramework::Fastify {
                let (fastify, errors) = extract_fastify_snapshot(
                    service_name,
                    &batch_contents,
                    &resolver,
                    prefix,
                    &selected,
                );
                let FastifySnapshot {
                    routes,
                    contract: code_contract,
                    schema_diagnostics: failures,
                } = fastify;
                contract = Some(code_contract);
                schema_diagnostics = failures;
                (routes, errors)
            } else {
                extract_express_snapshot(
                    service_name,
                    &batch_contents,
                    &resolver,
                    prefix,
                    &selected,
                )
            };
            for file in errors.keys() {
                extraction.record_parse_failure(file);
            }
            snapshot
        }
        RouteFramework::FastApi => {
            extract_fastapi_snapshot(service_name, &batch_contents, prefix, &selected)
        }
        RouteFramework::Laravel => {
            let mut routes = Vec::new();
            for (file, raw) in batch_contents {
                let (found, unresolved) = analyze_laravel_routes(service_name, &file, &raw, prefix);
                routes.extend(found);
                if !unresolved.is_empty() {
                    extraction
                        .record_incomplete(&file, ExtractionFailure::RouteDeclarationUnresolved);
                    extraction.failure_lines.insert(file, unresolved);
                }
            }
            RouteExtraction {
                routes,
                ..RouteExtraction::default()
            }
        }
        RouteFramework::Flask if check_flask_mounts => {
            for (file, raw) in batch_contents {
                if !flask_unresolved_mounts(&raw).is_empty() {
                    extraction
                        .record_incomplete(&file, ExtractionFailure::RouteDeclarationUnresolved);
                }
            }
            RouteExtraction::default()
        }
        RouteFramework::Flask => {
            let routes = batch_contents
                .into_iter()
                .flat_map(|(file, raw)| extract_flask_routes(service_name, &file, &raw, prefix))
                .collect();
            RouteExtraction {
                routes,
                ..RouteExtraction::default()
            }
        }
    };
    for (file, lines) in snapshot.unresolved_mounts {
        extraction.record_incomplete(&file, ExtractionFailure::RouteDeclarationUnresolved);
        extraction
            .failure_lines
            .insert(file, lines.into_iter().collect());
    }

    let routes_complete = extraction.coverage.failed == 0;
    // Code-first schemas affect coverage only when they define the contract.
    if service.openapi.is_none() {
        for (source, code) in schema_diagnostics {
            extraction.record_incomplete(&source.file, code);
            if let Some(span) = source.span {
                let lines = extraction.failure_lines.entry(source.file).or_default();
                if !lines.contains(&span.line) {
                    lines.push(span.line);
                }
            }
        }
    }

    Ok(RouteSnapshot {
        routes: snapshot.routes,
        extraction,
        contract,
        routes_complete,
    })
}

// Preserve read failures and follow Git renames between the compared snapshots.
fn read_openapi_snapshots(
    git: &GitRepo,
    base: &str,
    head: &str,
    service: &ServiceConfig,
    configured: &Path,
) -> Result<(OpenApiSnapshot, OpenApiSnapshot)> {
    let path = service.scope_path(&to_git_posix_path(configured));
    let path = path.as_str();
    let read = |revision| match OpenApiSnapshot::read(git, revision, path) {
        Ok(snapshot) => Ok(Some(snapshot)),
        Err(_)
            if git
                .list_files(revision)?
                .binary_search_by(|name| name.as_str().cmp(path))
                .is_err() =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    };

    match (read(base)?, read(head)?) {
        (Some(before), Some(after)) => Ok((before, after)),
        (Some(before), None) => {
            if let Some((_, destination)) = git
                .renamed_files(base, head)?
                .into_iter()
                .find(|(source, _)| source == path)
            {
                return Ok((before, OpenApiSnapshot::read(git, head, &destination)?));
            }
            Err(openapi_missing(path, head))
        }
        (None, Some(after)) => {
            if let Some((source, _)) = git
                .renamed_files(base, head)?
                .into_iter()
                .find(|(_, destination)| destination == path)
            {
                return Ok((OpenApiSnapshot::read(git, base, &source)?, after));
            }
            Err(openapi_missing(path, base))
        }
        (None, None) => Err(openapi_missing(path, &format!("{base} and {head}"))),
    }
}

// Conserva diagnósticos de referencias y descuenta solo los archivos que los contienen.
fn record_openapi_coverage(
    extraction: &OpenApiExtraction,
    diagnostics: &mut Vec<ExtractionDiagnostic>,
    repo: &str,
    revision: &str,
    stage: ExtractionStage,
) -> FileCoverage {
    let mut failed_files = HashSet::new();
    for (source, code) in &extraction.diagnostics {
        failed_files.insert(&source.file);
        diagnostics.push(ExtractionDiagnostic {
            repo: repo.to_owned(),
            revision: revision.to_owned(),
            file: source.file.clone(),
            stage,
            code: *code,
            line: source.span.as_ref().map(|span| span.line),
            json_pointer: Some(source.pointer.clone()),
            remediation: code.remediation().to_owned(),
        });
    }
    let failed = failed_files.len();
    FileCoverage {
        discovered: extraction.loaded_files,
        read: extraction.loaded_files,
        analyzed: extraction.loaded_files - failed,
        failed,
    }
}

// Propone verificar la ruta o añadir el renombre al índice cuando falta el documento.
fn openapi_missing(path: &str, revision: &str) -> LaineError {
    LaineError::ConfigInvalid(format!(
        "OpenAPI file '{path}' is absent in {revision}. Verify the configured path or stage the renamed file."
    ))
}

fn config_directory(config_path: &Path) -> &Path {
    config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

// Usa el estado del usuario para el caché por defecto y respeta el destino configurado.
fn resolve_cache_path(config_path: &Path, configured: Option<&Path>) -> Result<PathBuf> {
    Ok(match configured {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => config_directory(config_path).join(path),
        None => WorkspaceRegistry::default_home_dir()?
            .join("cache")
            .join(format!("{}.sqlite3", workspace_identifier(config_path))),
    })
}

// Da al TOML un identificador local que sirve para aislar reportes y cachés.
fn workspace_identifier(config_path: &Path) -> String {
    stable_fingerprint(
        normalize_absolute_path(config_path)
            .as_os_str()
            .as_encoded_bytes(),
    )
}

// Run Git at the checkout root so snapshot paths use a consistent base.
fn service_checkout(config_dir: &Path, service: &ServiceConfig) -> GitRepo {
    let path = workspace_service_path(config_dir, service);
    GitRepo::discover(&path).unwrap_or_else(|_| GitRepo::new(path))
}

fn is_analyzable_ts_or_js(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".d.ts") {
        return false;
    }

    // Skip hidden dot-directories (`.agents`, `.claude`, `.github`, `.nuxt`, `.output`, etc.)
    // as well as vendor/build output folders (`node_modules`, `dist`, `build`, `coverage`).
    for segment in lower.split('/') {
        if segment.starts_with('.')
            || matches!(
                segment,
                "node_modules" | "dist" | "build" | "coverage" | "vendor"
            )
        {
            return false;
        }
    }

    lower.ends_with(".ts")
        || lower.ends_with(".tsx")
        || lower.ends_with(".vue")
        || lower.ends_with(".js")
        || lower.ends_with(".jsx")
        || lower.ends_with(".mjs")
        || lower.ends_with(".cjs")
}

fn is_analyzable_python(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if !lower.ends_with(".py") {
        return false;
    }

    for segment in lower.split('/') {
        if segment.starts_with('.')
            || matches!(
                segment,
                "venv"
                    | "env"
                    | "__pycache__"
                    | "site-packages"
                    | "node_modules"
                    | "dist"
                    | "build"
            )
        {
            return false;
        }
    }

    true
}

// Select PHP files while skipping hidden paths and generated or vendored directories.
fn is_analyzable_php(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    let (directories, filename) = lower.rsplit_once('/').unwrap_or(("", &lower));
    if !filename.ends_with(".php") || filename.starts_with('.') {
        return false;
    }
    let mut previous = "";
    for directory in directories.split('/') {
        if directory.starts_with('.')
            || matches!(
                directory,
                "vendor" | "storage" | "node_modules" | "public" | "dist" | "build"
            )
            || (previous == "bootstrap" && directory == "cache")
        {
            return false;
        }
        previous = directory;
    }
    true
}

// Recognize direct Laravel config files at the root of a project.
fn is_php_config_file(file: &str) -> bool {
    let Some((parent, name)) = file.rsplit_once('/') else {
        return false;
    };
    parent.rsplit('/').next() == Some("config")
        && name
            .strip_suffix(".php")
            .is_some_and(|stem| !stem.is_empty())
        && is_analyzable_php(file)
}

fn is_tsconfig_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if lower.contains("node_modules/") || lower.contains("/dist/") || lower.starts_with("dist/") {
        return false;
    }
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    (file_name.starts_with("tsconfig") || file_name.starts_with("jsconfig"))
        && file_name.ends_with(".json")
}

// Keep configs in the project directory and in each of its ancestors.
fn is_ancestor_config(path: &str, subdir: Option<&str>) -> bool {
    let Some((dir, _)) = path.rsplit_once('/') else {
        return true;
    };
    subdir.is_some_and(|root| {
        root == dir
            || root
                .strip_prefix(dir)
                .is_some_and(|suffix| suffix.starts_with('/'))
    })
}
