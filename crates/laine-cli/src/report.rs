use std::fmt::Write;
use std::path::Path;

use laine_core::error::LaineError;
use laine_core::model::{
    AnalysisCoverage, AnalysisReport, CliErrorDiagnostic, CliErrorReport, Confidence,
    ContractChange, EndpointConsumersReport, ExtractionDiagnostic, ProducerEvidence, Severity,
};
use laine_core::validate::{
    RouteHealthCheck, ValidationSeverity, WorkspaceValidationReport, validate_registry_with,
    validate_workspace_config_with,
};
use laine_core::workspace::resolve_context_from_cwd;

use crate::engine::check_workspace_routes;
pub use crate::sarif::render_sarif;

/// Classify runtime failures without exposing paths or raw input in their messages.
pub fn classify_laine_error(
    command: &str,
    error: &LaineError,
) -> (&'static str, &'static str, &'static str) {
    match error {
        LaineError::Io { .. } => (
            "input_io_error",
            "check_input_paths",
            "An analysis input could not be read. Verify the configuration path and file access.",
        ),
        LaineError::ConfigParse(_) => (
            "invalid_config_syntax",
            "repair_workspace_toml",
            "The workspace TOML could not be parsed.",
        ),
        LaineError::ConfigInvalid(_) if matches!(command, "Consumers" | "Simulate") => (
            "invalid_workspace_config",
            "check_workspace_selection",
            "Verify the workspace configuration and choose a configured producer with --service.",
        ),
        LaineError::ConfigInvalid(_) => (
            "invalid_workspace_config",
            "check_workspace_selection",
            "Verify the workspace configuration and choose a configured producer with --repo.",
        ),
        LaineError::Git { .. } => (
            "git_snapshot_error",
            "check_git_revisions",
            "Verify that the repositories and Git revisions are available locally.",
        ),
        LaineError::OpenApiParse(_) => (
            "invalid_openapi_document",
            "repair_openapi_document",
            "The producer OpenAPI document could not be analyzed.",
        ),
        LaineError::Cache(_) => (
            "cache_error",
            "retry_without_cache",
            "Retry the analysis with --no-cache or check the cache directory.",
        ),
    }
}

/// Build the versioned error envelope shared by CLI and MCP reports.
pub fn cli_error_report(
    exit_code: u8,
    code: &str,
    remediation: &str,
    message: &str,
) -> CliErrorReport {
    CliErrorReport {
        schema_version: 1,
        status: "error".into(),
        exit_code,
        diagnostics: vec![CliErrorDiagnostic {
            code: code.into(),
            remediation: remediation.into(),
            message: message.into(),
        }],
    }
}

/// Select and check the same workspace target for CLI and MCP callers.
pub fn workspace_validation_report(
    config: Option<&Path>,
    name: Option<&str>,
    all: bool,
    cwd: Option<&Path>,
    registry_path: Option<&Path>,
    strict: bool,
) -> WorkspaceValidationReport {
    let check: Option<&RouteHealthCheck<'_>> = Some(&check_workspace_routes);
    if let Some(config) = config {
        validate_workspace_config_with(config, None, strict, check)
    } else if name.is_some() || all {
        match registry_path {
            Some(path) => validate_registry_with(path, name, strict, check),
            None => WorkspaceValidationReport::selection_error(
                Path::new("workspaces.toml"),
                name,
                strict,
                "invalid_registry",
                "The workspace registry path could not be determined.",
                "Set LAINE_HOME to the directory containing workspaces.toml.",
            ),
        }
    } else {
        validate_workspace_from_cwd(cwd, registry_path, strict, check)
    }
}

// Prefer the local file, then use the shared resolver to identify the owning workspace.
fn validate_workspace_from_cwd(
    cwd: Option<&Path>,
    registry_path: Option<&Path>,
    strict: bool,
    check: Option<&RouteHealthCheck<'_>>,
) -> WorkspaceValidationReport {
    if let Some(cwd) = cwd {
        let local = cwd.join("laine.toml");
        if local.symlink_metadata().is_ok() {
            return validate_workspace_config_with(&local, None, strict, check);
        }
        if let Some(registry_path) = registry_path
            && let Ok(context) = resolve_context_from_cwd(cwd, None, None, None, registry_path)
        {
            return validate_workspace_config_with(
                &context.config_path,
                context.workspace_name.as_deref(),
                strict,
                check,
            );
        }
        // Inspect a nearby config even when it failed to load in the ownership resolver.
        if let Some(path) = cwd
            .ancestors()
            .skip(1)
            .map(|dir| dir.join("laine.toml"))
            .find(|path| path.symlink_metadata().is_ok())
        {
            return validate_workspace_config_with(&path, None, strict, check);
        }
    }
    WorkspaceValidationReport::selection_error(
        Path::new("laine.toml"),
        None,
        strict,
        "invalid_workspace_config",
        "No workspace config could be selected from the current directory.",
        "Pass --config with a workspace config path or specify a registered workspace name.",
    )
}

/// Serialize the workspace validation report as a versioned JSON document.
pub fn render_workspace_validation_json(
    report: &WorkspaceValidationReport,
) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(report)
}

/// Render validation totals and remediation in terminal or Markdown form.
pub fn render_workspace_validation_text(
    report: &WorkspaceValidationReport,
    markdown: bool,
) -> String {
    let mut out = String::new();
    let title = if markdown { "# " } else { "" };
    let section = if markdown { "## " } else { "" };
    let bullet = if markdown { "- " } else { "  " };
    let status = |valid| if valid { "VALID" } else { "INVALID" };
    let label = |value: &str| {
        let value = value.replace(char::is_control, " ");
        if markdown {
            format!("`{}`", escape_inline_code(&value))
        } else {
            value
        }
    };
    let summary = &report.summary;
    let _ = writeln!(out, "{title}Workspace Validation\n");
    let _ = writeln!(
        out,
        "{}{}: {} workspace(s), {} service(s), {} error(s), {} warning(s)",
        status(report.valid),
        if report.strict { " (strict)" } else { "" },
        summary.workspaces_checked,
        summary.services_checked,
        summary.errors,
        summary.warnings,
    );
    for workspace in &report.workspaces {
        let path = label(&workspace.config_path);
        let target = workspace
            .workspace
            .as_ref()
            .map_or_else(|| path.clone(), |name| format!("{} ({path})", label(name)));
        let _ = writeln!(out, "\n{section}{} {target}\n", status(workspace.valid),);
        for issue in &workspace.issues {
            let severity = match issue.severity {
                ValidationSeverity::Error => "ERROR",
                ValidationSeverity::Warning => "WARN",
            };
            let _ = write!(
                out,
                "{bullet}{}",
                label(&format!("[{severity}] {}", issue.code))
            );
            if let Some(service) = &issue.service {
                let _ = write!(out, " service {}", label(service));
            }
            if let Some(field) = &issue.field {
                let _ = write!(out, " field {}", label(field));
            }
            out.push_str(": ");
            for ch in issue.message.replace(char::is_control, " ").chars() {
                if markdown && ch.is_ascii_punctuation() {
                    out.push('\\');
                }
                out.push(ch);
            }
            let _ = writeln!(out, " Remediation: {}", issue.remediation);
        }
    }
    out
}

/// Clear evidence snippets while preserving locations and confidence.
pub fn omit_consumers_snippets(report: &mut EndpointConsumersReport) {
    if let Some(producer) = &mut report.producer_evidence {
        producer.snippet.clear();
    }
    for consumer in &mut report.consumers {
        consumer.evidence.snippet.clear();
    }
    for call in &mut report.unresolved_calls {
        call.evidence.snippet.clear();
    }
}

/// Render an endpoint query for a terminal.
pub fn render_consumers_terminal(report: &EndpointConsumersReport) -> String {
    render_consumers_text(report, false)
}

/// Render an endpoint query as GitHub-flavored Markdown.
pub fn render_consumers_markdown(report: &EndpointConsumersReport) -> String {
    render_consumers_text(report, true)
}

/// Serialize the endpoint query as a versioned JSON document.
pub fn render_consumers_json(
    report: &EndpointConsumersReport,
) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(report)
}

// Share the wording and evidence across terminal and Markdown reports.
fn render_consumers_text(report: &EndpointConsumersReport, markdown: bool) -> String {
    let mut out = String::new();
    let title = if markdown { "# " } else { "" };
    let section = if markdown { "## " } else { "" };
    let code = |text: &str| {
        if markdown {
            format!("`{}`", escape_inline_code(text))
        } else {
            text.to_owned()
        }
    };
    let query = format!("{} {}", report.method.as_str(), report.normalized_path);
    let _ = writeln!(out, "{title}Endpoint Consumers\n");
    let _ = writeln!(
        out,
        "{} in {} at {}\n",
        code(&query),
        code(&report.service),
        code(short_sha(&report.producer_revision)),
    );
    if let Some(field) = &report.field {
        let _ = writeln!(out, "- Response field: {}", code(field));
    }
    if report.in_catalog {
        let paths = report
            .matched_endpoints
            .iter()
            .map(|endpoint| code(&endpoint.normalized_path))
            .collect::<Vec<_>>();
        let _ = writeln!(out, "- Catalog matches: {}", paths.join(", "));
    } else {
        let _ = writeln!(out, "- Catalog matches: 0");
    }
    if let Some(producer) = &report.producer_evidence {
        let _ = writeln!(
            out,
            "- Producer source: {}",
            code(&producer_location(producer))
        );
    }
    if !report.fields_read.is_empty() {
        let fields = report
            .fields_read
            .iter()
            .map(|field| code(field))
            .collect::<Vec<_>>();
        let _ = writeln!(out, "- Fields read: {}", fields.join(", "));
    }
    let coverage = if report.coverage.complete {
        "COMPLETE"
    } else {
        "INCOMPLETE"
    };
    let _ = writeln!(
        out,
        "- Coverage: {coverage} (producer {}/{}, consumers {}/{} files analyzed)",
        report.coverage.producer.analyzed,
        report.coverage.producer.discovered,
        report.coverage.consumers.analyzed,
        report.coverage.consumers.discovered,
    );
    for diagnostic in &report.diagnostics {
        let _ = writeln!(
            out,
            "- {}",
            code(&describe_extraction_diagnostic(diagnostic))
        );
    }

    let _ = writeln!(
        out,
        "\n{section}Direct Consumers ({})\n",
        report.consumers.len()
    );
    for consumer in &report.consumers {
        let evidence = &consumer.evidence;
        let location = format!("{}/{}:{}", evidence.repo, evidence.file, evidence.line);
        let _ = writeln!(
            out,
            "- {} [{}] at {}",
            code(&location),
            confidence_label(consumer.confidence),
            code(short_sha(&evidence.revision)),
        );
        if !evidence.snippet.is_empty() {
            let _ = writeln!(out, "  - Evidence: {}", code(&evidence.snippet));
        }
        let _ = writeln!(
            out,
            "  - Path: {}",
            code(&consumer.dependency_path.join(" -> "))
        );
    }
    let _ = writeln!(
        out,
        "\n{section}Indirect Consumers ({})\n",
        report.indirect_consumers.len(),
    );
    for consumer in &report.indirect_consumers {
        let _ = writeln!(
            out,
            "- {} [{}] via {} ({})",
            code(&consumer.repo),
            confidence_label(consumer.confidence),
            code(&consumer.via_repo),
            code(&consumer.dependency_chain.join(" -> ")),
        );
    }
    if !report.unresolved_calls.is_empty() {
        let _ = writeln!(
            out,
            "\n{section}Unresolved Calls ({})\n",
            report.unresolved_calls.len(),
        );
        for call in &report.unresolved_calls {
            let evidence = &call.evidence;
            let location = format!("{}/{}:{}", evidence.repo, evidence.file, evidence.line);
            let _ = write!(
                out,
                "- {} [UNKNOWN] {}",
                code(&location),
                code(&call.reason)
            );
            if !evidence.snippet.is_empty() {
                let _ = write!(out, " ({})", code(&evidence.snippet));
            }
            let _ = writeln!(out);
        }
    }
    out
}

// Quita las descripciones de evidencia conservando sus ubicaciones y el contrato JSON.
pub fn omit_snippets(report: &mut AnalysisReport) {
    for finding in &mut report.findings {
        finding.producer_evidence.snippet.clear();
        finding.producer_evidence.description.clear();
        if let Some(comparison) = finding.producer_evidence_comparison.as_mut() {
            comparison.snippet.clear();
            comparison.description.clear();
        }
        for consumer in &mut finding.consumers {
            consumer.evidence.snippet.clear();
        }
    }
    for call in &mut report.unresolved_calls {
        call.evidence.snippet.clear();
    }
}

// Muestra evidencia, cobertura y decisión de política del análisis.
// Presenta hallazgos y cobertura con las mismas descripciones que el informe Markdown.
pub fn render_terminal(report: &AnalysisReport, elapsed_ms: u128) -> String {
    let mut out = String::new();

    let base_short = short_sha(&report.base_rev);
    let head_short = short_sha(&report.head_rev);

    let _ = writeln!(
        out,
        "Laine v{} — Cross-Repo Impact Analysis",
        env!("CARGO_PKG_VERSION")
    );
    let _ = writeln!(
        out,
        "Target: {} ({base_short} -> {head_short})",
        report.target_repo
    );
    let _ = writeln!(
        out,
        "Analyzed: {} repos | {} files | {} nodes | {} edges | {} ms",
        report.stats.repositories,
        report.stats.files_analyzed,
        report.stats.graph_nodes,
        report.stats.graph_edges,
        elapsed_ms
    );
    let _ = writeln!(out);

    if let Some(coverage) = &report.coverage {
        let _ = writeln!(out, "Coverage: {}", describe_coverage(coverage));
        for diagnostic in &report.diagnostics {
            let _ = writeln!(out, "  - {}", describe_extraction_diagnostic(diagnostic));
        }
        let _ = writeln!(out);
    }

    if report.findings.is_empty() {
        let _ = writeln!(out, "{}", empty_findings_message(report));
    } else {
        for finding in &report.findings {
            let _ = writeln!(
                out,
                "BREAKING CHANGE [{:?} | {:?}] ({})",
                finding.confidence, finding.severity, finding.id
            );
            let endpoint = finding.change.endpoint();
            let _ = writeln!(
                out,
                "  Endpoint: {} {}",
                endpoint.method.as_str(),
                endpoint.normalized_path
            );
            let _ = writeln!(out, "  Change:   {}", describe_change(&finding.change));

            let _ = writeln!(
                out,
                "  Source:   {} (revision {})",
                producer_location(&finding.producer_evidence),
                short_sha(&finding.producer_evidence.revision)
            );
            if let Some(comparison) = &finding.producer_evidence_comparison {
                let _ = writeln!(
                    out,
                    "  Compared: {} (revision {})",
                    producer_location(comparison),
                    short_sha(&comparison.revision)
                );
            }
            let _ = writeln!(out);

            if finding.consumers.is_empty() {
                let _ = writeln!(out, "  Affected consumers: 0 detected");
            } else {
                let _ = writeln!(out, "  Affected consumers ({}):", finding.consumers.len());
                for (i, consumer) in finding.consumers.iter().enumerate() {
                    let _ = writeln!(
                        out,
                        "    {}. {} [{:?}]",
                        i + 1,
                        consumer.repo,
                        consumer.confidence
                    );
                    let _ = writeln!(
                        out,
                        "       File: {}/{}:{} (commit {})",
                        consumer.evidence.repo,
                        consumer.evidence.file,
                        consumer.evidence.line,
                        short_sha(&consumer.evidence.revision)
                    );
                    if !consumer.evidence.snippet.is_empty() {
                        let _ = writeln!(out, "       Evidence: {}", consumer.evidence.snippet);
                    }
                    let _ = writeln!(
                        out,
                        "       Path: {}",
                        consumer.dependency_path.join(" -> ")
                    );
                }
            }
            if !finding.indirect_consumers.is_empty() {
                let _ = writeln!(
                    out,
                    "  Indirectly affected consumers ({} possible):",
                    finding.indirect_consumers.len()
                );
                for indirect in &finding.indirect_consumers {
                    let _ = writeln!(
                        out,
                        "    - {} [{:?}] via {} ({})",
                        indirect.repo,
                        indirect.confidence,
                        indirect.via_repo,
                        indirect.dependency_chain.join(" -> ")
                    );
                }
            }
            let _ = writeln!(out);
        }
    }

    if !report.discrepancies.is_empty() {
        let _ = writeln!(
            out,
            "CONTRACT DISCREPANCIES ({})",
            report.discrepancies.len()
        );
        for d in &report.discrepancies {
            let _ = writeln!(
                out,
                "  - [{:?}] {} {} — {}",
                d.kind,
                d.endpoint.method.as_str(),
                d.endpoint.normalized_path,
                d.detail
            );
        }
        let _ = writeln!(out);
    }

    if !report.unresolved_calls.is_empty() {
        let _ = writeln!(
            out,
            "UNRESOLVED CALLS [UNKNOWN] ({})",
            report.unresolved_calls.len()
        );
        for call in &report.unresolved_calls {
            let _ = writeln!(
                out,
                "  - {}/{}:{} ({})",
                call.evidence.repo, call.evidence.file, call.evidence.line, call.reason
            );
        }
        let _ = writeln!(out);
    }

    let _ = writeln!(out, "RESULT: {}", describe_policy(report));

    out
}

pub fn render_json(report: &AnalysisReport) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(report)
}

/// Renders a GitHub-flavored Markdown report designed for pull request comments.
// Genera un reporte Markdown con la política, la cobertura y los hallazgos.
pub fn render_markdown(report: &AnalysisReport) -> String {
    let mut out = String::new();

    let base_short = short_sha(&report.base_rev);
    let head_short = short_sha(&report.head_rev);
    let direct_consumers: usize = report.findings.iter().map(|f| f.consumers.len()).sum();
    let indirect_consumers: usize = report
        .findings
        .iter()
        .map(|f| f.indirect_consumers.len())
        .sum();

    let _ = writeln!(out, "## Laine Impact Analysis");
    let _ = writeln!(out);

    let _ = writeln!(
        out,
        "**Policy:** {} | **Target:** `{}` (`{base_short}` -> `{head_short}`)",
        describe_policy(report),
        report.target_repo,
    );
    let _ = writeln!(
        out,
        "**Summary:** {} breaking change(s) | {} direct consumer ref(s) | {} indirect consumer(s) | {} unresolved call(s)",
        report.findings.len(),
        direct_consumers,
        indirect_consumers,
        report.unresolved_calls.len()
    );
    let _ = writeln!(
        out,
        "**Analyzed:** {} repos | {} files | {} graph nodes | {} graph edges",
        report.stats.repositories,
        report.stats.files_analyzed,
        report.stats.graph_nodes,
        report.stats.graph_edges
    );
    let _ = writeln!(out);

    if let Some(coverage) = &report.coverage {
        let _ = writeln!(out, "**Coverage:** {}", describe_coverage(coverage));
        for diagnostic in &report.diagnostics {
            let _ = writeln!(
                out,
                "- `{}`",
                escape_inline_code(&describe_extraction_diagnostic(diagnostic))
            );
        }
        let _ = writeln!(out);
    }

    if report.findings.is_empty() {
        let _ = writeln!(out, "{}", empty_findings_message(report));
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            "| ID | Severity | Confidence | Endpoint | Change | Consumers |"
        );
        let _ = writeln!(out, "| --- | --- | --- | --- | --- | --- |");

        for finding in &report.findings {
            let endpoint = finding.change.endpoint();
            let endpoint_str = format!(
                "`{} {}`",
                endpoint.method.as_str(),
                escape_md_cell(&endpoint.normalized_path)
            );
            let change_desc = escape_md_cell(&describe_change(&finding.change));
            let consumers_summary = if finding.indirect_consumers.is_empty() {
                format!("{} direct", finding.consumers.len())
            } else {
                format!(
                    "{} direct, {} indirect",
                    finding.consumers.len(),
                    finding.indirect_consumers.len()
                )
            };

            let _ = writeln!(
                out,
                "| `{}` | `{}` | `{}` | {} | {} | {} |",
                escape_md_cell(&finding.id),
                severity_label(finding.severity),
                confidence_label(finding.confidence),
                endpoint_str,
                change_desc,
                consumers_summary
            );
        }
        let _ = writeln!(out);

        for finding in &report.findings {
            let endpoint = finding.change.endpoint();
            let change_desc = describe_change(&finding.change);
            let _ = writeln!(out, "<details>");
            let _ = writeln!(
                out,
                "<summary><strong>{}</strong> [<code>{}</code> | <code>{}</code>] <code>{} {}</code> — {}</summary>",
                finding.id,
                severity_label(finding.severity),
                confidence_label(finding.confidence),
                endpoint.method.as_str(),
                endpoint.normalized_path,
                change_desc
            );
            let _ = writeln!(out);
            let _ = writeln!(
                out,
                "- **Producer:** `{}` (revision `{}`)",
                escape_inline_code(&producer_location(&finding.producer_evidence)),
                short_sha(&finding.producer_evidence.revision)
            );
            if let Some(comparison) = &finding.producer_evidence_comparison {
                let _ = writeln!(
                    out,
                    "- **Compared:** `{}` (revision `{}`)",
                    escape_inline_code(&producer_location(comparison)),
                    short_sha(&comparison.revision)
                );
            }

            if finding.consumers.is_empty() {
                let _ = writeln!(out, "- **Affected consumers:** 0 detected");
            } else {
                let _ = writeln!(
                    out,
                    "- **Affected consumers ({}):**",
                    finding.consumers.len()
                );
                for consumer in &finding.consumers {
                    let _ = writeln!(
                        out,
                        "  - `{}` [`{}`] — `{}/{}:{}` (commit `{}`)",
                        consumer.repo,
                        confidence_label(consumer.confidence),
                        consumer.evidence.repo,
                        consumer.evidence.file,
                        consumer.evidence.line,
                        short_sha(&consumer.evidence.revision)
                    );
                    if !consumer.evidence.snippet.is_empty() {
                        let _ = writeln!(
                            out,
                            "    - Evidence: `{}`",
                            escape_inline_code(&consumer.evidence.snippet)
                        );
                    }
                    let _ = writeln!(
                        out,
                        "    - Path: `{}`",
                        consumer.dependency_path.join(" -> ")
                    );
                }
            }

            if !finding.indirect_consumers.is_empty() {
                let _ = writeln!(
                    out,
                    "- **Indirectly affected consumers ({} `POSSIBLE`):**",
                    finding.indirect_consumers.len()
                );
                for indirect in &finding.indirect_consumers {
                    let _ = writeln!(
                        out,
                        "  - `{}` [`{}`] via `{}` (`{}`)",
                        indirect.repo,
                        confidence_label(indirect.confidence),
                        indirect.via_repo,
                        indirect.dependency_chain.join(" -> ")
                    );
                }
            }

            let _ = writeln!(out);
            let _ = writeln!(out, "</details>");
            let _ = writeln!(out);
        }
    }

    if !report.discrepancies.is_empty() {
        let _ = writeln!(
            out,
            "### Contract Discrepancies ({})",
            report.discrepancies.len()
        );
        let _ = writeln!(out);
        for d in &report.discrepancies {
            let _ = writeln!(
                out,
                "- [`{:?}`] `{} {}` — {}",
                d.kind,
                d.endpoint.method.as_str(),
                d.endpoint.normalized_path,
                d.detail
            );
        }
        let _ = writeln!(out);
    }

    if !report.unresolved_calls.is_empty() {
        let _ = writeln!(
            out,
            "### Unresolved Calls (`UNKNOWN`) ({})",
            report.unresolved_calls.len()
        );
        let _ = writeln!(out);
        for call in &report.unresolved_calls {
            let _ = write!(
                out,
                "- `{}/{}:{}` — {}",
                call.evidence.repo, call.evidence.file, call.evidence.line, call.reason,
            );
            if !call.evidence.snippet.is_empty() {
                let _ = write!(out, " (`{}`)", escape_inline_code(&call.evidence.snippet));
            }
            let _ = writeln!(out);
        }
        let _ = writeln!(out);
    }

    out
}

// Resume la decisión evaluada y conserva un estado explícito para informes antiguos.
fn describe_policy(report: &AnalysisReport) -> String {
    let Some(policy) = &report.policy else {
        return "POLICY NOT EVALUATED".into();
    };
    let status = if policy.should_fail {
        "POLICY BLOCKED"
    } else {
        "POLICY PASSED"
    };
    format!(
        "{status} (exit code {}) — {}",
        policy.exit_code, policy.reason
    )
}

// Format verified producer coordinates and the JSON pointer, when available.
pub(crate) fn producer_location(evidence: &ProducerEvidence) -> String {
    let mut location = format!("{}/{}", evidence.repo, evidence.file);
    if let Some(line) = evidence.line {
        let _ = write!(location, ":{line}");
        if let Some(span) = &evidence.span {
            let _ = write!(location, ":{}", span.column);
        }
    }
    if let Some(pointer) = &evidence.json_pointer {
        let _ = write!(location, " ({pointer})");
    }
    location
}

// Resume el resultado de la extracción de cada grupo de archivos.
fn describe_coverage(coverage: &AnalysisCoverage) -> String {
    let state = if coverage.complete {
        "COMPLETE"
    } else {
        "INCOMPLETE"
    };
    let mut summary = state.to_string();
    for (label, counts) in [
        ("producer base", coverage.producer_base),
        ("producer head", coverage.producer_head),
        ("consumers", coverage.consumers),
    ] {
        let _ = write!(
            summary,
            " | {label}: {}/{} analyzed, {} read, {} failed",
            counts.analyzed, counts.discovered, counts.read, counts.failed
        );
    }
    summary
}

// Evita que un resultado parcial sin hallazgos se interprete como cobertura completa.
fn empty_findings_message(report: &AnalysisReport) -> &'static str {
    if report
        .coverage
        .as_ref()
        .is_some_and(|coverage| !coverage.complete)
    {
        "No breaking contract changes confirmed in the analyzed files."
    } else {
        "No breaking contract changes detected."
    }
}

// Identifica el archivo y el snapshot que fallaron sin imprimir el texto de entrada.
// Incluye la línea cuando el extractor tiene la posición de una declaración incompleta.
fn describe_extraction_diagnostic(diagnostic: &ExtractionDiagnostic) -> String {
    let line = diagnostic
        .line
        .map_or_else(String::new, |line| format!(":{line}"));
    format!(
        "{}: {}/{}{} ({})",
        diagnostic.code.message(),
        diagnostic.repo,
        diagnostic.file,
        line,
        short_sha(&diagnostic.revision)
    )
}

// Describe a contract change consistently in each human-readable report.
pub(crate) fn describe_change(change: &ContractChange) -> String {
    match change {
        ContractChange::EndpointRemoved { .. } => "Removed endpoint".to_string(),
        ContractChange::ResponseFieldRemoved {
            status_code,
            field_path,
            previous_type,
            ..
        } => {
            format!("Removed response field `{field_path}` ({previous_type}, HTTP {status_code})")
        }
        ContractChange::ResponseFieldTypeChanged {
            status_code,
            field_path,
            previous_type,
            new_type,
            ..
        } => format!(
            "Changed response field `{field_path}` type: {previous_type} -> {new_type} (HTTP {status_code})"
        ),
        ContractChange::ResponseFieldMadeOptional {
            status_code,
            field_path,
            ..
        } => format!("Response field `{field_path}` became optional (HTTP {status_code})"),
        ContractChange::BodyTypeChanged {
            status_code,
            previous_type,
            new_type,
            ..
        } => match status_code {
            Some(status) => {
                format!("Changed response body type: {previous_type} -> {new_type} (HTTP {status})")
            }
            None => format!("Changed request body type: {previous_type} -> {new_type}"),
        },
        ContractChange::RequestParameterTypeChanged {
            location,
            name,
            previous_type,
            new_type,
            ..
        } => format!("Changed {location} parameter `{name}` type: {previous_type} -> {new_type}"),
        ContractChange::RequestFieldAddedRequired {
            field_path,
            field_type,
            ..
        } => format!("Added required request field `{field_path}` ({field_type})"),
        ContractChange::RequestFieldTypeChanged {
            field_path,
            previous_type,
            new_type,
            ..
        } => format!("Changed request field `{field_path}` type: {previous_type} -> {new_type}"),
        ContractChange::RequiredParameterAdded {
            location,
            name,
            param_type,
            ..
        } => format!("Added required {location} parameter `{name}` ({param_type})"),
    }
}

// Return the severity label used in reports.
pub(crate) fn severity_label(severity: Severity) -> &'static str {
    match severity {
        Severity::Low => "LOW",
        Severity::Medium => "MEDIUM",
        Severity::High => "HIGH",
        Severity::Critical => "CRITICAL",
    }
}

// Return the confidence label used in reports.
pub(crate) fn confidence_label(confidence: Confidence) -> &'static str {
    match confidence {
        Confidence::Unknown => "UNKNOWN",
        Confidence::Possible => "POSSIBLE",
        Confidence::Likely => "LIKELY",
        Confidence::Confirmed => "CONFIRMED",
    }
}

fn escape_md_cell(raw: &str) -> String {
    raw.replace('|', "\\|").replace(['\r', '\n'], " ")
}

fn escape_inline_code(raw: &str) -> String {
    raw.replace('`', "'").replace(['\r', '\n'], " ")
}

// Abbreviate hexadecimal revisions while preserving named snapshots.
pub(crate) fn short_sha(rev: &str) -> &str {
    if !rev.is_empty() && rev.bytes().all(|b| b.is_ascii_hexdigit()) {
        rev.get(..7).unwrap_or(rev)
    } else {
        rev
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use laine_core::model::{
        AnalysisStats, Confidence, EndpointId, Evidence, HttpMethod, ImpactFinding, Severity,
    };

    #[test]
    fn renders_request_side_breaking_changes_in_terminal_output() {
        let ep = EndpointId {
            service: "customer-service".into(),
            method: HttpMethod::Post,
            normalized_path: "/customers".into(),
        };
        let evidence = ProducerEvidence {
            repo: "customer-service".into(),
            revision: "abcdef123456".into(),
            file: "openapi.yaml".into(),
            line: Some(12),
            snippet: "taxId".into(),
            ..ProducerEvidence::default()
        };

        let report = AnalysisReport {
            schema_version: 1,
            target_repo: "customer-service".into(),
            base_rev: "1111111aaa".into(),
            head_rev: "2222222bbb".into(),
            policy: None,
            exit_code: None,
            workspace: None,
            consumer_revisions: Default::default(),
            coverage: None,
            diagnostics: Vec::new(),
            stats: AnalysisStats::default(),
            findings: vec![
                ImpactFinding {
                    id: "LAINE-001".into(),
                    change: ContractChange::RequestFieldAddedRequired {
                        endpoint: ep.clone(),
                        field_path: "taxId".into(),
                        field_type: "string".into(),
                    },
                    severity: Severity::High,
                    confidence: Confidence::Confirmed,
                    producer_evidence: evidence.clone(),
                    producer_evidence_comparison: None,
                    consumers: Vec::new(),
                    indirect_consumers: Vec::new(),
                },
                ImpactFinding {
                    id: "LAINE-002".into(),
                    change: ContractChange::RequestFieldTypeChanged {
                        endpoint: ep.clone(),
                        field_path: "amount".into(),
                        previous_type: "integer".into(),
                        new_type: "string".into(),
                    },
                    severity: Severity::High,
                    confidence: Confidence::Confirmed,
                    producer_evidence: evidence.clone(),
                    producer_evidence_comparison: None,
                    consumers: Vec::new(),
                    indirect_consumers: Vec::new(),
                },
                ImpactFinding {
                    id: "LAINE-003".into(),
                    change: ContractChange::RequiredParameterAdded {
                        endpoint: ep,
                        location: "header".into(),
                        name: "X-Tenant-Id".into(),
                        param_type: "string".into(),
                    },
                    severity: Severity::Medium,
                    confidence: Confidence::Confirmed,
                    producer_evidence: evidence,
                    producer_evidence_comparison: None,
                    consumers: Vec::new(),
                    indirect_consumers: Vec::new(),
                },
            ],
            unresolved_calls: Vec::new(),
            discrepancies: Vec::new(),
        };

        let rendered = render_terminal(&report, 5);
        assert!(rendered.contains("Added required request field `taxId` (string)"));
        assert!(rendered.contains("Changed request field `amount` type: integer -> string"));
        assert!(rendered.contains("Added required header parameter `X-Tenant-Id` (string)"));
    }

    #[test]
    fn renders_markdown_pr_report_with_table_details_indirect_discrepancies_and_unresolved() {
        use laine_core::model::{
            AffectedConsumer, ContractDiscrepancy, DiscrepancyKind, IndirectConsumer,
            UnresolvedCall,
        };

        let ep = EndpointId {
            service: "customer-service".into(),
            method: HttpMethod::Get,
            normalized_path: "/customers/:id".into(),
        };

        let report = AnalysisReport {
            schema_version: 1,
            target_repo: "customer-service".into(),
            base_rev: "1111111aaaa".into(),
            head_rev: "2222222bbbb".into(),
            policy: None,
            exit_code: None,
            workspace: None,
            consumer_revisions: Default::default(),
            coverage: None,
            diagnostics: Vec::new(),
            stats: AnalysisStats {
                repositories: 3,
                files_analyzed: 12,
                graph_nodes: 20,
                graph_edges: 25,
            },
            findings: vec![ImpactFinding {
                id: "LAINE-001".into(),
                change: ContractChange::ResponseFieldRemoved {
                    endpoint: ep.clone(),
                    status_code: "200".into(),
                    field_path: "fullName".into(),
                    previous_type: "string".into(),
                },
                severity: Severity::High,
                confidence: Confidence::Confirmed,
                producer_evidence: ProducerEvidence {
                    repo: "customer-service".into(),
                    revision: "2222222bbbb".into(),
                    file: "openapi.yaml".into(),
                    line: Some(14),
                    snippet: "field `fullName`".into(),
                    ..ProducerEvidence::default()
                },
                producer_evidence_comparison: None,
                consumers: vec![AffectedConsumer {
                    repo: "billing-service".into(),
                    evidence: Evidence {
                        repo: "billing-service".into(),
                        revision: "3333333cccc".into(),
                        file: "src/invoice.ts".into(),
                        line: 9,
                        snippet: "return c.fullName;".into(),
                    },
                    confidence: Confidence::Confirmed,
                    dependency_path: vec![
                        "GET /customers/:id".into(),
                        "HTTP call @ billing-service/src/invoice.ts:7".into(),
                        "read `fullName` @ billing-service/src/invoice.ts:9".into(),
                    ],
                }],
                indirect_consumers: vec![IndirectConsumer {
                    repo: "accounting-service".into(),
                    confidence: Confidence::Possible,
                    via_repo: "billing-service".into(),
                    dependency_chain: vec!["billing-service".into(), "accounting-service".into()],
                }],
            }],
            unresolved_calls: vec![UnresolvedCall {
                repo: "billing-service".into(),
                evidence: Evidence {
                    repo: "billing-service".into(),
                    revision: "3333333cccc".into(),
                    file: "src/legacy.ts".into(),
                    line: 22,
                    snippet: "fetch(dynamicUrl)".into(),
                },
                reason: "dynamic URL cannot be resolved statically".into(),
            }],
            discrepancies: vec![ContractDiscrepancy {
                endpoint: ep,
                kind: DiscrepancyKind::UndocumentedInOpenApi,
                detail: "Route exposed in routes/api.php:10 is missing from OpenAPI".into(),
            }],
        };

        let md = render_markdown(&report);
        assert!(md.contains("## Laine Impact Analysis"));
        assert!(md.contains("| ID | Severity | Confidence | Endpoint | Change | Consumers |"));
        assert!(md.contains("| `LAINE-001` | `HIGH` | `CONFIRMED` | `GET /customers/:id` |"));
        assert!(md.contains("1 direct, 1 indirect"));
        assert!(md.contains("<details>"));
        assert!(md.contains("billing-service/src/invoice.ts:9"));
        assert!(md.contains("return c.fullName;"));
        assert!(md.contains("accounting-service"));
        assert!(md.contains("POSSIBLE"));
        assert!(md.contains("### Contract Discrepancies (1)"));
        assert!(md.contains("### Unresolved Calls (`UNKNOWN`) (1)"));
        assert!(md.contains("billing-service/src/legacy.ts:22"));
    }

    // Verifica el reporte compatible con una política evaluada.
    #[test]
    fn renders_markdown_for_compatible_report() {
        let mut report = AnalysisReport {
            schema_version: 1,
            target_repo: "customer-service".into(),
            base_rev: "1111111".into(),
            head_rev: "2222222".into(),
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
        };
        report.policy = Some(laine_core::policy::evaluate_policy(
            &report,
            &Default::default(),
        ));

        let md = render_markdown(&report);
        assert!(md.contains("## Laine Impact Analysis"));
        assert!(md.contains("POLICY PASSED (exit code 0)"));
        assert!(md.contains("No breaking contract changes detected."));
        assert!(!md.contains("<details>"));
    }

    #[test]
    fn preserves_worktree_and_staged_revision_labels_without_truncation() {
        let report = AnalysisReport {
            schema_version: 1,
            target_repo: "cerebro-web".into(),
            base_rev: "abcdef1234567890".into(),
            head_rev: "WORKTREE".into(),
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
        };

        let term = render_terminal(&report, 10);
        assert!(
            term.contains("(abcdef1 -> WORKTREE)"),
            "expected full WORKTREE label, got:\n{term}"
        );
        assert!(!term.contains("WORKTRE)"));

        let md = render_markdown(&report);
        assert!(
            md.contains("`abcdef1` -> `WORKTREE`"),
            "expected full WORKTREE label in markdown, got:\n{md}"
        );
    }
}
