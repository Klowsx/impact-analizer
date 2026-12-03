# Laine Intermediate Representation (IR) & JSON Report Specification

- **Schema Version:** `1`
- **Status:** Stable through Laine `v0.2.0`
- **Authoritative Rust Definitions:** [`crates/laine-core/src/model.rs`](../crates/laine-core/src/model.rs), [`crates/laine-core/src/graph.rs`](../crates/laine-core/src/graph.rs), [`crates/laine-core/src/impact.rs`](../crates/laine-core/src/impact.rs)

---

## 1. Overview

Laine decouples language- and framework-specific static extractors from impact analysis and reporting through two formal layers:

1. **Multi-Language Intermediate Representation (IR) & Dependency Graph:** Normalized endpoints, contract changes, HTTP consumer calls, field reads, and unresolved dynamic calls ingested into a directed `petgraph::DiGraph`.
2. **Versioned JSON Report (`AnalysisReport`, `schema_version: 1`):** Byte-for-byte deterministic structured output consumed by CI gates, Pull Request bots, golden tests, and downstream tooling.

Laine 0.2.0 retains JSON `schema_version: 1` for `analyze`, `check`, and `simulate`. A simulation runs the same impact engine against a hypothetical change and its selected producer revision. The read-only MCP tool `laine_simulate_change` returns the same report structure.

---

## 2. Multi-Language IR & Graph Model

All producer extractors (OpenAPI 3.0/3.1, Express, Fastify, Laravel, FastAPI, Flask) and consumer extractors (TypeScript/JavaScript/Vue SFC, Python `requests`/`httpx`, Laravel `Http` and Guzzle) normalize their findings into the same language-agnostic graph primitives before impact analysis runs. Fastify code-first contracts from TypeBox, Zod, and JSON Schema use the same endpoint and field primitives as OpenAPI. Services can share a Git checkout and select their source files with `subdir` and `include`.

### 2.1 Path Normalization & Canonical Route Keys

Every framework expresses path parameters differently. Laine normalizes paths in two stages:

1. **Normalized Display Path (`EndpointId.normalized_path`):**
   - Leading slash enforced, trailing slash trimmed (except root `/`).
   - All parameter syntaxes normalize to `:param`:
     - OpenAPI: `/customers/{id}` -> `/customers/:id`
     - Express: `/customers/:id` -> `/customers/:id`
     - Laravel: `/customers/{id?}` -> `/customers/:id`
     - FastAPI: `/customers/{id:int}` -> `/customers/:id`
     - Flask: `/customers/<int:id>` -> `/customers/:id`
     - Consumer templates (JS/TS `${id}`, Python f-strings `{id}`): `/customers/:id`
2. **Canonical Route Key (`canonical_route_key`):**
   - Replaces every parameter segment (`:id`, `{id}`) with a positional wildcard `*` (e.g., `/customers/:customerId` -> `/customers/*`).
   - Graph matching (`routes_match`) compares segment-by-segment where `*` matches either another `*` or a concrete literal (e.g., `/customers/1024`), ensuring parameter renames do not cause false breaking changes and polyglot producers/consumers align accurately.

### 2.2 Graph Nodes (`GraphNode`)

| Node Variant | Identifying Fields | Role |
|---|---|---|
| `Repository` | `name` | Logical service / Git repository declared under `[[services]]`. |
| `File` | `repo`, `path` | Source file inside a repository (POSIX-normalized relative path). |
| `Endpoint` | `service`, `method`, `canonical_path`, `display_path` | HTTP endpoint exposed by a producer or targeted by a consumer. |
| `SchemaField` | `service`, `method`, `canonical_path`, `field_path` | Flattened JSON field path (e.g., `fullName`, `address.city`, `items[].price`). |

### 2.3 Graph Edges (`GraphEdge`)

| Edge Variant | Direction | Payload | Meaning |
|---|---|---|---|
| `Contains` | `Repository -> File` | _(none)_ | File belongs to repository. |
| `Exposes` | `Repository -> Endpoint` | _(none)_ | Producer service exposes an HTTP endpoint. |
| `ReturnsField` | `Endpoint -> SchemaField` | _(none)_ | Endpoint returns a response schema field. |
| `Consumes` | `File -> Endpoint` | `revision`, `line`, `snippet` | Consumer file invokes an HTTP endpoint. |
| `ReadsField` | `File -> SchemaField` | `revision`, `line`, `snippet`, `call_file`, `call_line`, `confidence` | Consumer file reads or declares a typed contract on a response field. |

Field matching is prefix-aware: if a parent object field (`address`) is removed or changes type, consumer reads of nested children (`address.city`, `address.zip`) or array elements (`items[].name` when `items` changes) are matched automatically.

---

## 3. JSON Report Schema (`schema_version: 1`)

The [official IR v1 JSON Schema](../schemas/ir-v1.schema.json) uses Draft 2020-12 and validates both `AnalysisReport` and `CliErrorReport` from `laine analyze` and `laine check`.

### 3.1 Top-Level Object: `AnalysisReport`

| Field | JSON Type | Required | Serialization Rules | Description |
|---|---|---|---|---|
| `schema_version` | `integer` (`u32`) | Yes | Always `1` for this specification | Major schema version for forward/backward compatibility. |
| `target_repo` | `string` | Yes | — | Name of the producer repository whose diff was analyzed. |
| `base_rev` | `string` | Yes | Resolved Git commit ID or the `WORKTREE` / `STAGED` pseudo-revision | Base snapshot before the change. |
| `head_rev` | `string` | Yes | Resolved Git commit ID or the `WORKTREE` / `STAGED` pseudo-revision | Head snapshot after the change. |
| `policy` | `object` | For CLI analysis | Omitted by reports produced without workspace policy | The policy decision for the reported findings and unresolved calls. |
| `exit_code` | `integer` | For CLI analysis | `0` or `2`, matching the process | The effective exit code of a completed analysis. |
| `workspace` | `object` | For CLI analysis | `repo_roots` is present only with `--include-repo-roots` | Local workspace identifier and optional checkout map. |
| `consumer_revisions` | `object` | For CLI analysis | Map from service name to commit SHA, `STAGED`, or `WORKTREE` | Snapshots searched for client code, including the producer checkout. |
| `coverage` | `object` | For CLI analysis | Omitted by reports produced without workspace extraction | `complete` and the counts for `producer_base`, `producer_head`, and `consumers`. |
| `diagnostics` | `array` | No | Omitted when empty | Source extraction failures ordered by repository, revision, and file. |
| `stats` | [`AnalysisStats`](#32-analysisstats) | Yes | — | Deterministic structural counts for the run. |
| `findings` | `Array<`[`ImpactFinding`](#35-impactfinding)`>` | Yes | May be empty `[]` | Detected breaking contract changes and their direct/indirect consumers. |
| `unresolved_calls` | `Array<`[`UnresolvedCall`](#38-unresolvedcall)`>` | Yes | Sorted by `(repo, file, line, reason)` | Dynamic or unresolvable consumer HTTP calls (`UNKNOWN`). |
| `discrepancies` | `Array<`[`ContractDiscrepancy`](#39-contractdiscrepancy)`>` | No | Omitted when empty (`skip_serializing_if`) | Mismatches between OpenAPI spec and extracted backend code routes. |

> **Note on volatile metrics:** Wall-clock timings (such as `elapsed_ms`) are intentionally excluded from `AnalysisReport` JSON and rendered only in terminal output so repeated runs on identical commits remain byte-for-byte identical.

`policy` contains `should_fail`, `exit_code`, `blocking_findings`, `blocking_unresolved_calls`, and `reason`. `exit_code` is `0` when policy passes or `2` when it blocks, matching the CLI process. A report can include findings below the configured threshold or be blocked by unresolved calls with zero findings.

Coverage counts discovered, read, analyzed, and failed source files. When a known read or parse error leaves coverage incomplete, diagnostics include `repo`, `revision`, `file`, `stage`, `code`, and `remediation`. Route removals require complete route extraction on both sides. OpenAPI changes can still be reported if both OpenAPI snapshots were analyzed. The policy decision applies to the evidence collected. `dataflow_limit_reached` identifies files with cross-file TypeScript summaries that would require additional propagation rounds. Laravel declarations that cannot be determined statically report `route_declaration_unresolved` and the source `line` when available. OpenAPI references are read from the same revision as the main specification. An unresolved reference or cycle includes its `file`, `line` when available, and `json_pointer`. Operations with unresolved schemas are skipped for the schema diff. Fields declared in only some `oneOf` or `anyOf` alternatives are conditional.

`workspace.id` is a stable identifier for the resolved configuration path on the local machine. Evidence paths are relative to their repositories. Add `--include-repo-roots` to a JSON analysis to map those repository names to absolute local checkouts.

`base_rev` and `head_rev` contain the revisions resolved by the CLI. Git refs such as `main`, `HEAD`, tags, and abbreviated SHAs are reported as full lowercase commit IDs (40 hexadecimal characters for SHA-1 and 64 for SHA-256). The local pseudo-revisions are preserved as uppercase `WORKTREE` (the current on-disk files) or `STAGED` (the Git index). Evidence, extraction diagnostics, and `consumer_revisions` use the same revision format.

### 3.2 `AnalysisStats`

| Field | JSON Type | Description |
|---|---|---|
| `repositories` | `integer` (`usize`) | Total repositories configured and inspected. |
| `files_analyzed` | `integer` (`usize`) | Total source and contract files analyzed across repositories. |
| `graph_nodes` | `integer` (`usize`) | Total deduplicated nodes in the `DependencyGraph`. |
| `graph_edges` | `integer` (`usize`) | Total directed edges in the `DependencyGraph`. |

### 3.3 Core Enums

#### `HttpMethod` (`UPPERCASE`)
`"GET"` | `"POST"` | `"PUT"` | `"PATCH"` | `"DELETE"` | `"HEAD"` | `"OPTIONS"` | `"TRACE"`

#### `Confidence` (`UPPERCASE`)
Ordered from weakest to strongest:
- `"UNKNOWN"` — Static target could not be resolved (e.g., runtime-computed URL or unmapped environment variable). Surfaced in `unresolved_calls`.
- `"POSSIBLE"` — Indirect transitive downstream repository depending on a directly affected consumer (`indirect_consumers`).
- `"LIKELY"` — Strong structural evidence inferred via a typed contract annotation (e.g., TypeScript generic `fetch<CustomerResponse>()` where the interface declares the field, even without an inline property access at the call site).
- `"CONFIRMED"` — Direct, verifiable static evidence in both the producer contract/route and consumer AST/scanner (e.g., direct endpoint call or concrete field read like `customer.fullName`, `customer["fullName"]`, destructuring, or 1-level helper propagation).

#### `Severity` (`UPPERCASE`)
Ordered from lowest to highest:
- `"LOW"` — Reserved for informational / low-blast-radius findings.
- `"MEDIUM"` — Breaking producer contract change with **no** statically detected direct consumers in the workspace.
- `"HIGH"` — Breaking response field, request field, or required parameter change with **one or more** direct consumers.
- `"CRITICAL"` — Entire endpoint removed (`endpoint_removed`) with **one or more** direct consumers.

### 3.4 `EndpointId` & `Evidence`

#### `EndpointId`
| Field | JSON Type | Description |
|---|---|---|
| `service` | `string` | Producer service name from `laine.toml`. |
| `method` | [`HttpMethod`](#httpmethod-uppercase) | Uppercase HTTP verb. |
| `normalized_path` | `string` | Normalized path using `:param` placeholders (e.g., `"/customers/:id"`). |

#### `Evidence`
| Field | JSON Type | Description |
|---|---|---|
| `repo` | `string` | Repository name containing the evidence. |
| `revision` | `string` | Resolved Git commit ID, `WORKTREE`, or `STAGED` for the source file. |
| `file` | `string` | Repository-relative POSIX path (e.g., `"src/invoices/customer.ts"`). |
| `line` | `integer` (`usize`) | 1-based line number in the source file. |
| `snippet` | `string` | Trimmed source line or concise contract description at `line`. |

### 3.5 `ImpactFinding`

| Field | JSON Type | Required | Serialization Rules | Description |
|---|---|---|---|---|
| `id` | `string` | Yes | Format `"LAINE-001"`, `"LAINE-002"`, ... | Deterministic sequential finding identifier within the report. |
| `change` | [`ContractChange`](#36-contractchange) | Yes | Internally tagged by `"kind"` | Structured description of the breaking producer change. |
| `severity` | [`Severity`](#severity-uppercase) | Yes | — | Blast-radius classification. |
| `confidence` | [`Confidence`](#confidence-uppercase) | Yes | — | Certainty level of the producer change (`"CONFIRMED"`). |
| `producer_evidence` | `ProducerEvidence` | Yes | — | Source in base for removals and response type changes. Source in head for request changes. |
| `producer_evidence_comparison` | `ProducerEvidence` | No | Present for type changes | Source for the other revision of the type change. |
| `consumers` | `Array<`[`AffectedConsumer`](#37-affectedconsumer--indirectconsumer)`>` | Yes | Sorted deterministically | Direct consumer sites affected by this change. |
| `indirect_consumers` | `Array<`[`IndirectConsumer`](#37-affectedconsumer--indirectconsumer)`>` | No | Omitted when empty (`skip_serializing_if`) | Transitive downstream repositories discovered via cycle-safe BFS. |

`ProducerEvidence` includes `repo`, `revision`, `file` and `description`. OpenAPI evidence includes a `json_pointer` to the declaration, which may be inside a referenced component. When the source has a verified location, `line` is one-based and `span` records its start and exclusive end with one-based lines and columns. Code routes provide a line when the extractor supplies it. `snippet` is reserved for literal source and is empty when omitted.

### 3.6 `ContractChange`

Internally tagged enum (`#[serde(tag = "kind", rename_all = "snake_case")]`). Backwards-compatible additive changes (new endpoints, new response fields, new optional request fields, new optional parameters) are intentionally excluded.

| `kind` | Additional Fields | Producer Evidence Line Source | Matched Consumers |
|---|---|---|---|
| `"endpoint_removed"` | `endpoint: EndpointId` | Base spec / route file | Every caller with a `Consumes` edge to the endpoint. |
| `"response_field_removed"` | `endpoint: EndpointId`, `status_code: string`, `field_path: string`, `previous_type: string` | Base spec | Consumers with `ReadsField` edge matching `field_path` (or nested child). |
| `"response_field_type_changed"` | `endpoint: EndpointId`, `status_code: string`, `field_path: string`, `previous_type: string`, `new_type: string` | Base spec | Consumers with `ReadsField` edge matching `field_path` (or nested child). |
| `"response_field_made_optional"` | `endpoint: EndpointId`, `status_code: string`, `field_path: string` | Head spec with base comparison | Consumers with matching field reads. |
| `"body_type_changed"` | `endpoint: EndpointId`, `status_code?: string`, `previous_type: string`, `new_type: string` | Base spec for a response, head spec for a request | Callers with incompatible or unverified request arguments, or possible response consumers. `status_code` is present for responses. |
| `"request_parameter_type_changed"` | `endpoint: EndpointId`, `location: string`, `name: string`, `previous_type: string`, `new_type: string` | Head spec with base comparison | Endpoint callers with incompatible or unresolved parameter values. |
| `"request_field_added_required"` | `endpoint: EndpointId`, `field_path: string`, `field_type: string` | Head spec (fallback: base) | Endpoint callers with missing, incompatible, or unresolved arguments. |
| `"request_field_type_changed"` | `endpoint: EndpointId`, `field_path: string`, `previous_type: string`, `new_type: string` | Head spec (fallback: base) | Endpoint callers with incompatible or unverified field values. |
| `"required_parameter_added"` | `endpoint: EndpointId`, `location: string`, `name: string`, `param_type: string` | Head spec (fallback: base) | Endpoint callers with missing, incompatible, or unresolved arguments. |

### 3.7 `AffectedConsumer` & `IndirectConsumer`

For request changes, the consumer's evidence and dependency path identify the argument by
section and contract name, for example `Incompatible HTTP body argument "customer.tenant"`
or `Unverified HTTP header argument "X-Mode"`. Root request body changes use `"<root>"`.
Evidence points to the argument, its enclosing section, or the call site,
using the most specific available source line.
Header name matching is case-insensitive. Request values are excluded from evidence.

Direct calls in Vue script blocks use the same argument extraction as TypeScript and JavaScript.
The cross-file pass tracks response reads. It does not resolve request values passed through
wrapper parameters. Recognized endpoint calls with unverified arguments remain `POSSIBLE`.
Opaque values such as a `Headers` instance and ambiguous query collisions also remain unverified.

#### `AffectedConsumer`
| Field | JSON Type | Description |
|---|---|---|
| `repo` | `string` | Consuming repository name. |
| `evidence` | [`Evidence`](#34-endpointid--evidence) | Exact file, commit SHA, 1-based line, and snippet of the call or field read. |
| `confidence` | [`Confidence`](#confidence-uppercase) | `"CONFIRMED"` for direct calls/reads, `"LIKELY"` for typed generic contracts. |
| `dependency_path` | `Array<string>` | Ordered trace from endpoint through HTTP call site to field read / typed contract. |

#### `IndirectConsumer`
| Field | JSON Type | Description |
|---|---|---|
| `repo` | `string` | Transitive downstream repository name (excluding target producer and direct consumers). |
| `confidence` | [`Confidence`](#confidence-uppercase) | Always `"POSSIBLE"`. |
| `via_repo` | `string` | Direct consumer repository through which this downstream dependency flows. |
| `dependency_chain` | `Array<string>` | Cycle-safe repository hop chain starting from `via_repo` to `repo`. |

### 3.8 `UnresolvedCall`

| Field | JSON Type | Description |
|---|---|---|
| `repo` | `string` | Repository containing the unresolved call. |
| `evidence` | [`Evidence`](#34-endpointid--evidence) | Exact commit SHA, file, line, and snippet of the dynamic HTTP call. |
| `reason` | `string` | Human-readable explanation (e.g., dynamic variable URL, unmapped `[env]` variable). |

### 3.9 `ContractDiscrepancy`

Emitted when a producer configures both `openapi` and `routes` in `laine.toml`:

| Field | JSON Type | Description |
|---|---|---|
| `endpoint` | [`EndpointId`](#34-endpointid--evidence) | The mismatched endpoint. |
| `kind` | `"undocumented_in_open_api"` \| `"missing_in_code"` | `undocumented_in_open_api`: route exists in code but is absent from OpenAPI. `missing_in_code`: endpoint is declared in OpenAPI but not found in extracted route code. |
| `detail` | `string` | Human-readable explanation including code file and line when applicable. |

---

## 4. Confidence vs. Severity Matrix

Laine strictly separates **how sure we are** (`Confidence`) from **how severe the blast radius is** (`Severity`):

| Producer Change | Direct Consumers Found | Finding `severity` | Consumer `confidence` |
|---|---|---|---|
| `endpoint_removed` | `>= 1` | `CRITICAL` | `CONFIRMED` |
| `endpoint_removed` | `0` | `MEDIUM` | _(none)_ |
| `response_field_removed` / `response_field_type_changed` | `>= 1` (AST/scanner field read) | `HIGH` | `CONFIRMED` |
| `response_field_removed` / `response_field_type_changed` | `>= 1` (TS generic type contract only) | `HIGH` | `LIKELY` |
| `response_field_removed` / `response_field_type_changed` | `0` | `MEDIUM` | _(none)_ |
| Request field, body, or parameter change | `>= 1` (static argument proves incompatibility) | `HIGH` | Up to `CONFIRMED` |
| Request field, body, or parameter change | `>= 1` (argument is unavailable or dynamic) | `HIGH` | `POSSIBLE` |
| Request field, body, or parameter change | `0` | `MEDIUM` | _(none)_ |
| Transitive downstream repo (consumer of a direct consumer) | `>= 1` | Inherited from finding | `POSSIBLE` (in `indirect_consumers`) |
| Unresolvable dynamic HTTP call | N/A | N/A (policy-configurable) | `UNKNOWN` (in `unresolved_calls`) |

---

## 5. Complete `schema_version: 1` JSON Example

```json
{
  "schema_version": 1,
  "target_repo": "customer-service",
  "base_rev": "1a2b3c4d5e6f78901234567890abcdef12345678",
  "head_rev": "9f8e7d6c5b4a3210fedcba0987654321fedcba09",
  "stats": {
    "repositories": 4,
    "files_analyzed": 12,
    "graph_nodes": 26,
    "graph_edges": 31
  },
  "findings": [
    {
      "id": "LAINE-001",
      "change": {
        "kind": "response_field_removed",
        "endpoint": {
          "service": "customer-service",
          "method": "GET",
          "normalized_path": "/customers/:id"
        },
        "status_code": "200",
        "field_path": "fullName",
        "previous_type": "string"
      },
      "severity": "HIGH",
      "confidence": "CONFIRMED",
      "producer_evidence": {
        "repo": "customer-service",
        "revision": "1a2b3c4d5e6f78901234567890abcdef12345678",
        "file": "openapi.yaml",
        "line": 24,
        "json_pointer": "/components/schemas/Customer/properties/fullName",
        "description": "Response field fullName (string)",
        "snippet": ""
      },
      "consumers": [
        {
          "repo": "billing-service",
          "evidence": {
            "repo": "billing-service",
            "revision": "abcdef1234567890abcdef1234567890abcdef12",
            "file": "src/invoices/customer.ts",
            "line": 8,
            "snippet": "return `Invoice for ${customer.fullName}`;"
          },
          "confidence": "CONFIRMED",
          "dependency_path": [
            "GET /customers/:id",
            "HTTP call @ billing-service/src/invoices/customer.ts:6",
            "read `fullName` @ billing-service/src/invoices/customer.ts:8"
          ]
        }
      ],
      "indirect_consumers": [
        {
          "repo": "finance-portal",
          "confidence": "POSSIBLE",
          "via_repo": "billing-service",
          "dependency_chain": [
            "billing-service",
            "finance-portal"
          ]
        }
      ]
    },
    {
      "id": "LAINE-002",
      "change": {
        "kind": "required_parameter_added",
        "endpoint": {
          "service": "customer-service",
          "method": "POST",
          "normalized_path": "/customers"
        },
        "location": "header",
        "name": "X-Tenant-Id",
        "param_type": "string"
      },
      "severity": "HIGH",
      "confidence": "CONFIRMED",
      "producer_evidence": {
        "repo": "customer-service",
        "revision": "9f8e7d6c5b4a3210fedcba0987654321fedcba09",
        "file": "openapi.yaml",
        "line": 42,
        "description": "Required header parameter X-Tenant-Id (string)",
        "snippet": ""
      },
      "consumers": [
        {
          "repo": "python-sync-worker",
          "evidence": {
            "repo": "python-sync-worker",
            "revision": "11223344556677889900aabbccddeeff11223344",
            "file": "workers/sync.py",
            "line": 19,
            "snippet": "res = httpx.post(f\"{BASE_URL}/customers\", json=payload)"
          },
          "confidence": "CONFIRMED",
          "dependency_path": [
            "POST /customers",
            "HTTP call @ python-sync-worker/workers/sync.py:19"
          ]
        }
      ]
    }
  ],
  "unresolved_calls": [
    {
      "repo": "billing-service",
      "evidence": {
        "repo": "billing-service",
        "revision": "abcdef1234567890abcdef1234567890abcdef12",
        "file": "src/legacy/sync.ts",
        "line": 5,
        "snippet": "return fetch(dynamicEndpoint);"
      },
      "reason": "dynamic URL expression cannot be resolved statically"
    }
  ],
  "discrepancies": [
    {
      "endpoint": {
        "service": "customer-service",
        "method": "POST",
        "normalized_path": "/internal/reindex"
      },
      "kind": "undocumented_in_open_api",
      "detail": "Route exposed in src/routes/internal.ts:14 is missing from the OpenAPI contract"
    }
  ]
}
```

---

## 6. Exit Codes & Policy Evaluation

`laine analyze` uses explicit process exit codes so CI pipelines can distinguish clean builds, breaking contract violations, and runtime/configuration failures:

| Exit Code | Meaning | When Returned |
|---|---|---|
| `0` | **Compatible / Pass** | No breaking changes were detected, or all findings fell below the configured `[policy]` blocking thresholds. |
| `2` | **Breaking Change / Policy Failure** | One or more findings triggered the active `[policy]` blocking rules (default: `fail_on = "low"`, meaning any breaking contract finding fails the check). |
| `1` | **Configuration or Runtime Error** | Invalid `laine.toml`, missing service or Git revision, malformed OpenAPI spec, unreadable repository, or I/O error. |
| `64` | **Invalid Command Usage** | An analysis flag is invalid or a required argument is missing. |

In JSON mode, `analyze`, `check`, and `simulate` write an error document on stdout for exit codes `1` and `64`. It has `schema_version`, `status: "error"`, `exit_code`, and `diagnostics`. Each diagnostic has a stable `code` and `remediation` plus a human-readable `message`. A completed analysis has the report fields above and an exit code of `0` or `2`.

Policy behavior is controlled via the optional `[policy]` table in `laine.toml`:
- `fail_on` (`"low"` | `"medium"` | `"high"` | `"critical"`, default `"low"`): Minimum finding `Severity` that triggers exit code `2`.
- `ignore_endpoints` (`Array<string>`, default `[]`): Exact paths, single-segment wildcards (`"/internal/*"`), recursive prefix globs (`"/internal/**"`), or method-qualified patterns (`"GET /health"`) filtered out before policy evaluation.
- `fail_on_unresolved` (`boolean`, default `false`): When `true`, any `UnresolvedCall` (`UNKNOWN`) also triggers exit code `2`.

---

## 7. Determinism Guarantees

Laine enforces strict reproducibility for identical Git snapshots, workspace, `laine.toml` options, and binary version:

1. **Ordered Collections:** OpenAPI endpoints (`BTreeMap<EndpointId, EndpointContract>`), response/request schemas, parameters, code route maps, indirect consumer maps, and deduplicated consumer hits (`BTreeMap`) eliminate `HashMap` iteration randomness.
2. **Explicit Stable Sorting:** `consumers_of_endpoint`, `transitive_dependent_paths`, and `unresolved_calls` are explicitly sorted by `(repo, file, line, ...)` prior to report assembly.
3. **Immutable Git Snapshots:** Files in committed snapshots are read directly from Git objects (`git show` / `git cat-file --batch`) using resolved commit IDs.
4. **No Volatile Fields:** Timestamps, host-specific absolute paths, and wall-clock durations are excluded from JSON serialization.

## 8. Other Version 1 CLI JSON Reports

### 8.1 `laine consumers` (`EndpointConsumersReport`)

`laine consumers --format json` returns `schema_version: 1` and `exit_code: 0` for a completed endpoint lookup. The report identifies the producer snapshot with `service` and `producer_revision`, and records the query in `method`, `queried_path`, `normalized_path`, and optional `field`.

`in_catalog`, `matched_endpoints`, and optional `producer_evidence` describe the producer catalog match. The report includes direct `consumers`, `unresolved_calls`, and optional `indirect_consumers` and `fields_read`. Use `coverage` and optional `diagnostics` to assess source extraction, and `consumer_revisions`, `workspace`, and `stats` to identify the snapshots and scope. An endpoint can be absent from the producer catalog and still have consumer evidence. Runtime or configuration failures and invalid arguments produce a `CliErrorReport` with exit code `1` or `64`, respectively.

### 8.2 `laine workspace validate` (`WorkspaceValidationReport`)

`laine workspace validate --format json` returns `schema_version: 1`, `valid`, `strict`, `exit_code`, aggregate counts in `summary`, and per-target results in `workspaces`. Each entry includes `config_path`, an optional registered `workspace` name, `valid`, `services_checked`, `errors`, `warnings`, and `issues`. Each issue has `severity` (`ERROR` or `WARNING`), `code`, `message`, `remediation`, and optional `service` and `field`.

Validation exits `0` if the selected workspaces pass and `1` if any fail. With `--strict`, warnings also cause failure and retain their `WARNING` severity. Invalid arguments produce a `CliErrorReport` with exit code `64`.

## 9. SARIF 2.1.0 Output

`laine analyze`, `laine check`, and `laine simulate` accept `--format sarif`. The output uses the SARIF 2.1.0 schema and records the Laine release in `runs[].tool.driver.version`. JSON consumers can continue using `--format json` for the version 1 IR report.

Results use stable `laine/…` rule IDs and `partialFingerprints["laine/v1"]`. Critical and high findings map to `error`, medium to `warning`, and low to `note`. Unresolved HTTP calls use `laine/unresolved-http-call` at `note` level or `warning` when they block policy. Locations use checkout-relative POSIX URIs and one-based coordinates where source evidence is available. Related locations reference comparison revisions and direct consumers. Cross-repository consumer URIs carry the service name as a prefix.

Successful analysis writes SARIF to stdout and exits `0` or `2` according to policy. Runtime and argument errors write diagnostics to stderr and leave stdout empty. Use `--no-snippets` to omit source text for shared reports.
