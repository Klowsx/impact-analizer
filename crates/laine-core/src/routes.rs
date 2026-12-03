use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::model::{ContractChange, ContractDiscrepancy, DiscrepancyKind, EndpointId, HttpMethod};
use crate::openapi::{ApiContract, canonical_route_key};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedRoute {
    pub endpoint: EndpointId,
    pub file: String,
    pub line: usize,
    pub snippet: String,
}

#[derive(Debug, Default)]
pub struct RouteExtraction {
    pub routes: Vec<ExtractedRoute>,
    pub unresolved_mounts: BTreeMap<String, BTreeSet<usize>>,
}

pub type RouteTarget = (String, String);

#[derive(Default)]
pub struct RouteMountGraph {
    applications: BTreeSet<RouteTarget>,
    routers: BTreeMap<RouteTarget, Option<String>>,
    parents: BTreeMap<RouteTarget, Vec<Mount>>,
    operations: Vec<(RouteTarget, RouteOperation)>,
    unresolved_mounts: BTreeMap<String, BTreeSet<usize>>,
}

struct Mount {
    parent: RouteTarget,
    prefix: Option<String>,
    file: String,
    line: usize,
}

pub struct RouteOperation {
    pub method: HttpMethod,
    pub path: String,
    pub file: String,
    pub line: usize,
    pub snippet: String,
}

type PrefixChains<'a> = Vec<Option<Vec<&'a str>>>;

impl RouteMountGraph {
    /// Registers an application as a root and recognizes it as a mount target.
    pub fn add_application(&mut self, target: RouteTarget) {
        self.applications.insert(target);
    }

    /// Registers a router and records a missing prefix as unresolved.
    pub fn add_router(&mut self, target: RouteTarget, prefix: Option<String>, line: usize) {
        if prefix.is_none() {
            self.mark_unresolved(&target.0, line);
        }
        self.routers.insert(target, prefix);
    }

    /// Records a route operation before its full path is known.
    pub fn add_operation(&mut self, target: RouteTarget, operation: RouteOperation) {
        self.operations.push((target, operation));
    }

    /// Registra un montaje con prefijo conocido para expandir las rutas del router.
    pub fn add_mount(
        &mut self,
        parent: RouteTarget,
        child: RouteTarget,
        prefix: String,
        file: &str,
        line: usize,
    ) {
        self.parents.entry(child).or_default().push(Mount {
            parent,
            prefix: Some(prefix),
            file: file.to_owned(),
            line,
        });
    }

    /// Registra el montaje dinámico sin publicar rutas con un prefijo supuesto.
    pub fn add_unresolved_mount(
        &mut self,
        parent: RouteTarget,
        child: RouteTarget,
        file: &str,
        line: usize,
    ) {
        self.mark_unresolved(file, line);
        self.parents.entry(child).or_default().push(Mount {
            parent,
            prefix: None,
            file: file.to_owned(),
            line,
        });
    }

    /// Records the source location of a mount that cannot be resolved.
    pub fn mark_unresolved(&mut self, file: &str, line: usize) {
        self.unresolved_mounts
            .entry(file.to_owned())
            .or_default()
            .insert(line);
    }

    /// Expande las rutas con prefijos conocidos y registra los montajes incompletos.
    pub fn resolve(
        mut self,
        service: &str,
        prefix: Option<&str>,
        normalize: fn(&[&str], &str) -> String,
        route_files: &BTreeSet<String>,
    ) -> RouteExtraction {
        let in_scope = |file: &str| route_files.is_empty() || route_files.contains(file);
        let allow_standalone = route_files.is_empty() && self.applications.is_empty();
        let mut unresolved_mounts = std::mem::take(&mut self.unresolved_mounts);
        let mut memo = BTreeMap::new();
        let mut active = BTreeSet::new();
        for target in self.parents.keys() {
            self.prefixes(
                target,
                allow_standalone,
                &mut memo,
                &mut active,
                &mut unresolved_mounts,
            );
        }
        let mut routes = Vec::new();
        let mut excluded_targets = Vec::new();
        for (target, operation) in &self.operations {
            if !in_scope(&operation.file) {
                excluded_targets.push(target);
                continue;
            }
            let chains = self.prefixes(
                target,
                allow_standalone,
                &mut memo,
                &mut active,
                &mut unresolved_mounts,
            );
            if chains.is_empty() {
                unresolved_mounts
                    .entry(operation.file.clone())
                    .or_default()
                    .insert(operation.line);
            }
            for chain in chains.into_iter().flatten() {
                let prefixes: Vec<_> = prefix.into_iter().chain(chain).collect();
                routes.push(ExtractedRoute {
                    endpoint: EndpointId {
                        service: service.to_owned(),
                        method: operation.method,
                        normalized_path: normalize(&prefixes, &operation.path),
                    },
                    file: operation.file.clone(),
                    line: operation.line,
                    snippet: operation.snippet.clone(),
                });
            }
        }
        // Report listed mount sites that lead to excluded operations, including through nested routers.
        let mut visited = BTreeSet::new();
        while let Some(target) = excluded_targets.pop() {
            if !visited.insert(target) {
                continue;
            }
            for mount in self.parents.get(target).into_iter().flatten() {
                if in_scope(&mount.file) {
                    unresolved_mounts
                        .entry(mount.file.clone())
                        .or_default()
                        .insert(mount.line);
                }
                excluded_targets.push(&mount.parent);
            }
        }
        RouteExtraction {
            routes,
            unresolved_mounts,
        }
    }

    /// Recorre los montajes hasta la raíz y conserva las cadenas de prefijo desconocido.
    fn prefixes<'a>(
        &'a self,
        target: &'a RouteTarget,
        allow_standalone: bool,
        memo: &mut BTreeMap<&'a RouteTarget, PrefixChains<'a>>,
        active: &mut BTreeSet<&'a RouteTarget>,
        unresolved_mounts: &mut BTreeMap<String, BTreeSet<usize>>,
    ) -> PrefixChains<'a> {
        if let Some(chains) = memo.get(target) {
            return chains.clone();
        }
        active.insert(target);
        let router = self.routers.get(target);
        let mut chains = Vec::new();
        if let Some(mounts) = self.parents.get(target) {
            for mount in mounts {
                let Some(prefix) = mount.prefix.as_deref() else {
                    chains.push(None);
                    continue;
                };
                if active.contains(&mount.parent) {
                    unresolved_mounts
                        .entry(mount.file.clone())
                        .or_default()
                        .insert(mount.line);
                    continue;
                }
                for chain in self.prefixes(
                    &mount.parent,
                    allow_standalone,
                    memo,
                    active,
                    unresolved_mounts,
                ) {
                    chains.push(chain.map(|mut chain| {
                        chain.push(prefix);
                        chain
                    }));
                }
            }
        } else if router.is_none() || allow_standalone {
            // Allow standalone extraction when the caller did not configure an explicit file list.
            chains.push(Some(Vec::new()));
        }
        if let Some(prefix) = router {
            match prefix {
                Some(prefix) => chains
                    .iter_mut()
                    .flatten()
                    .for_each(|chain| chain.push(prefix)),
                None => chains.clear(),
            }
        }
        active.remove(target);
        memo.insert(target, chains.clone());
        chains
    }
}

/// Joins optional prefixes and normalizes Laravel `{param}` / `{param?}` or Express `:param`
/// segments into Laine's canonical display path (e.g. `/corp/bookings/:id`, `/corp/:accion/:param?`).
pub fn normalize_route_path(prefixes: &[&str], raw_path: &str) -> String {
    let mut segments = Vec::new();

    for part in prefixes.iter().copied().chain(std::iter::once(raw_path)) {
        for raw_seg in part.trim().split('/') {
            let seg = raw_seg.trim();
            if seg.is_empty() {
                continue;
            }
            if seg.starts_with('{') && seg.ends_with('}') && seg.len() > 2 {
                let inner = &seg[1..seg.len() - 1];
                segments.push(format!(":{inner}"));
            } else {
                segments.push(seg.to_string());
            }
        }
    }

    if segments.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", segments.join("/"))
    }
}

/// Compares producer routes extracted from code between `base` and `head`.
/// Returns `ContractChange::EndpointRemoved` for every route present in `base` and missing in `head`.
pub fn diff_routes(base: &[ExtractedRoute], head: &[ExtractedRoute]) -> Vec<ContractChange> {
    let base_map = index_routes(base);
    let head_map = index_routes(head);

    let mut changes = Vec::new();
    for (key, route) in base_map {
        if !head_map.contains_key(&key) {
            changes.push(ContractChange::EndpointRemoved {
                endpoint: route.endpoint,
            });
        }
    }
    changes
}

/// Detects mismatches between an OpenAPI specification and routes extracted from backend code.
pub fn detect_openapi_discrepancies(
    openapi: &ApiContract,
    code_routes: &[ExtractedRoute],
) -> Vec<ContractDiscrepancy> {
    let mut openapi_keys: BTreeMap<(String, HttpMethod, String), EndpointId> = BTreeMap::new();
    for endpoint in openapi.endpoints.keys() {
        let key = (
            endpoint.service.clone(),
            endpoint.method,
            canonical_route_key(&endpoint.normalized_path),
        );
        openapi_keys.entry(key).or_insert_with(|| endpoint.clone());
    }

    let code_keys = index_routes(code_routes);
    let mut discrepancies = Vec::new();

    for (key, route) in &code_keys {
        if !openapi_keys.contains_key(key) {
            discrepancies.push(ContractDiscrepancy {
                endpoint: route.endpoint.clone(),
                kind: DiscrepancyKind::UndocumentedInOpenApi,
                detail: format!(
                    "Route exposed in {}:{} is missing from the OpenAPI contract",
                    route.file, route.line
                ),
            });
        }
    }

    for (key, endpoint) in &openapi_keys {
        if !code_keys.contains_key(key) {
            discrepancies.push(ContractDiscrepancy {
                endpoint: endpoint.clone(),
                kind: DiscrepancyKind::MissingInCode,
                detail: "Endpoint declared in OpenAPI was not found in extracted route code"
                    .to_string(),
            });
        }
    }

    discrepancies
}

fn index_routes(
    routes: &[ExtractedRoute],
) -> BTreeMap<(String, HttpMethod, String), ExtractedRoute> {
    let mut map = BTreeMap::new();
    for route in routes {
        let key = (
            route.endpoint.service.clone(),
            route.endpoint.method,
            canonical_route_key(&route.endpoint.normalized_path),
        );
        map.entry(key).or_insert_with(|| route.clone());
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openapi::extract_contract;

    fn mk_route(method: HttpMethod, path: &str) -> ExtractedRoute {
        ExtractedRoute {
            endpoint: EndpointId {
                service: "customer-service".into(),
                method,
                normalized_path: path.into(),
            },
            file: "routes/api.php".into(),
            line: 10,
            snippet: format!("Route::{}('{path}')", method.as_str().to_lowercase()),
        }
    }

    #[test]
    fn preserves_optional_parameter_markers_in_normalized_route_path() {
        assert_eq!(
            normalize_route_path(&["/api"], "corp/{accion}/{param?}"),
            "/api/corp/:accion/:param?"
        );
        assert_eq!(
            normalize_route_path(&["/api"], "web/{accion}/{param?}/{param2?}"),
            "/api/web/:accion/:param?/:param2?"
        );
    }

    #[test]
    fn diffs_removed_routes_ignoring_parameter_renames() {
        let base = vec![
            mk_route(HttpMethod::Get, "/customers/:id"),
            mk_route(HttpMethod::Post, "/corp/listBooking"),
        ];
        let head = vec![
            mk_route(HttpMethod::Get, "/customers/:customerId"),
            mk_route(HttpMethod::Post, "/corp/abortLocalBooking"),
        ];

        let changes = diff_routes(&base, &head);
        assert_eq!(changes.len(), 1);
        assert_eq!(
            changes[0],
            ContractChange::EndpointRemoved {
                endpoint: EndpointId {
                    service: "customer-service".into(),
                    method: HttpMethod::Post,
                    normalized_path: "/corp/listBooking".into(),
                }
            }
        );
    }

    #[test]
    fn detects_discrepancies_between_openapi_and_code_routes() {
        let spec = r#"
openapi: 3.0.3
paths:
  /customers/{id}:
    get:
      responses:
        '200':
          description: ok
  /legacy/ghost:
    get:
      responses:
        '200':
          description: ok
"#;
        let openapi = extract_contract("customer-service", spec).unwrap();
        let code_routes = vec![
            mk_route(HttpMethod::Get, "/customers/:id"),
            mk_route(HttpMethod::Post, "/internal/secret"),
        ];

        let discrepancies = detect_openapi_discrepancies(&openapi, &code_routes);
        assert_eq!(discrepancies.len(), 2);
        assert!(discrepancies.iter().any(|d| {
            d.kind == DiscrepancyKind::UndocumentedInOpenApi
                && d.endpoint.normalized_path == "/internal/secret"
        }));
        assert!(discrepancies.iter().any(|d| {
            d.kind == DiscrepancyKind::MissingInCode
                && d.endpoint.normalized_path == "/legacy/ghost"
        }));
    }
}
