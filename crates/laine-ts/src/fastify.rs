use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use laine_core::model::{ExtractionFailure, HttpMethod, SourceSpan};
use laine_core::openapi::{
    ApiContract, ContractSource, EndpointContract, FieldSchema, ParameterSchema,
    normalize_union_type_labels,
};
use laine_core::routes::{
    ExtractedRoute, RouteExtraction, RouteMountGraph, RouteOperation, RouteTarget,
    normalize_route_path,
};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    ArrayExpressionElement, AssignmentExpression, AssignmentTarget, BindingPattern, CallExpression,
    ExportDefaultDeclaration, ExportDefaultDeclarationKind, Expression, FormalParameters, Function,
    IdentifierReference, ObjectExpression, ObjectPropertyKind, TSType, TSTypeAnnotation,
    TSTypeName, VariableDeclaration,
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_semantic::{ScopeFlags, Scoping, SemanticBuilder};
use oxc_span::{GetSpan, SourceType, Span};

use crate::module_resolver::{
    ImportedSymbol, ModuleResolver, ModuleSymbols, resolve_imported_symbol,
};

const MAX_SCHEMA_DEPTH: usize = 32;

#[derive(Debug, Default)]
pub struct FastifySnapshot {
    pub routes: RouteExtraction,
    pub contract: ApiContract,
    /// Schema diagnostics affect individual operations. Mount diagnostics live in the route graph.
    pub schema_diagnostics: Vec<(ContractSource, ExtractionFailure)>,
}

/// Extracts the routes in one file using the same rules as snapshot extraction.
pub fn extract_fastify_routes(
    service: &str,
    file_path: &str,
    source: &str,
    mount_prefix: Option<&str>,
) -> Result<Vec<ExtractedRoute>, Vec<String>> {
    let sources = BTreeMap::from([(file_path.to_owned(), source.to_owned())]);
    let resolver = ModuleResolver::from_git_snapshot(&[file_path.to_owned()], &BTreeMap::new());
    let (mut snapshot, mut parse_errors) =
        extract_fastify_snapshot(service, &sources, &resolver, mount_prefix, &BTreeSet::new());
    if let Some(errors) = parse_errors.remove(file_path) {
        return Err(errors);
    }
    if let Some(lines) = snapshot.routes.unresolved_mounts.remove(file_path) {
        return Err(lines
            .into_iter()
            .map(|line| format!("Unresolved Fastify route at {file_path}:{line}"))
            .collect());
    }
    Ok(snapshot.routes.routes)
}

/// Resolves routes, plugins and code-first schemas from the supplied source snapshot.
pub fn extract_fastify_snapshot(
    service: &str,
    sources: &BTreeMap<String, String>,
    resolver: &ModuleResolver,
    mount_prefix: Option<&str>,
    route_files: &BTreeSet<String>,
) -> (FastifySnapshot, BTreeMap<String, Vec<String>>) {
    let allocator = Allocator::default();
    let mut modules = BTreeMap::new();
    let mut parse_errors = BTreeMap::new();
    for (file, source) in sources {
        let source_type =
            SourceType::from_path(Path::new(file)).unwrap_or_else(|_| SourceType::ts());
        let parsed = Parser::new(&allocator, source, source_type).parse();
        if !parsed.diagnostics.is_empty() {
            parse_errors.insert(
                file.clone(),
                parsed
                    .diagnostics
                    .into_iter()
                    .map(|error| error.to_string())
                    .collect(),
            );
            continue;
        }
        let program = allocator.alloc(parsed.program);
        let semantic = SemanticBuilder::new().build(program);
        if !semantic.diagnostics.is_empty() {
            parse_errors.insert(
                file.clone(),
                semantic
                    .diagnostics
                    .into_iter()
                    .map(|error| error.to_string())
                    .collect(),
            );
            continue;
        }
        let mut facts = ModuleFacts::default();
        facts.symbols.collect(program, true);
        facts.visit_program(program);
        modules.insert(
            file.as_str(),
            Module {
                source,
                line_starts: std::iter::once(0)
                    .chain(source.match_indices('\n').map(|(offset, _)| offset + 1))
                    .collect(),
                scoping: semantic.semantic.into_scoping(),
                facts,
            },
        );
    }
    let snapshot = Project { modules, resolver }.extract(service, mount_prefix, route_files);
    (snapshot, parse_errors)
}

#[derive(Clone, Copy)]
enum Value<'a> {
    Expression(&'a Expression<'a>),
    Function(&'a Function<'a>),
}

#[derive(Clone, Copy)]
struct Site<'a> {
    file: &'a str,
    value: Value<'a>,
}

impl<'a> Site<'a> {
    /// Pairs a value with its module so imports and spans use the right file.
    fn new(file: &'a str, expression: &'a Expression<'a>) -> Self {
        Self {
            file,
            value: Value::Expression(expression),
        }
    }

    /// Returns the expression at this site, including through TS assertion wrappers.
    fn expression(self) -> Option<&'a Expression<'a>> {
        match self.value {
            Value::Expression(expression) => Some(expression.get_inner_expression()),
            Value::Function(_) => None,
        }
    }

    /// Locates the original expression or declaration in the module.
    fn span(self) -> Span {
        match self.value {
            Value::Expression(expression) => expression.span(),
            Value::Function(function) => function.span,
        }
    }
}

#[derive(Default)]
struct ModuleFacts<'a> {
    symbols: ModuleSymbols,
    bindings: BTreeMap<u32, Value<'a>>,
    require_bindings: BTreeMap<u32, ImportedSymbol>,
    cjs_exports: BTreeMap<String, Value<'a>>,
    default_export: Option<Value<'a>>,
    first_parameters: BTreeMap<u32, u32>,
    typed_receivers: BTreeMap<u32, u32>,
    typed_parameters: BTreeMap<u32, Vec<(usize, u32)>>,
    typed_plugins: Vec<&'a Expression<'a>>,
    calls: Vec<&'a CallExpression<'a>>,
}

impl ModuleFacts<'_> {
    /// Registra los parámetros que reciben la instancia en plugins y funciones auxiliares.
    fn record_parameters(&mut self, offset: u32, params: &FormalParameters<'_>) {
        for (index, parameter) in params.items.iter().enumerate() {
            let Some(id) = parameter.pattern.get_binding_identifier() else {
                continue;
            };
            if index == 0 {
                self.first_parameters.insert(id.span.start, offset);
            }
            if fastify_type(parameter.type_annotation.as_deref(), &self.symbols)
                == Some(FastifyType::Instance)
            {
                let target = if index == 0 { offset } else { id.span.start };
                self.typed_receivers.insert(id.span.start, target);
                self.typed_parameters
                    .entry(offset)
                    .or_default()
                    .push((index, target));
            }
        }
    }
}

#[derive(PartialEq, Eq)]
enum FastifyType {
    Instance,
    Plugin,
}

/// Identifica los tipos de Fastify, incluidos los genéricos y los alias importados.
fn fastify_type(
    annotation: Option<&TSTypeAnnotation<'_>>,
    symbols: &ModuleSymbols,
) -> Option<FastifyType> {
    let TSType::TSTypeReference(reference) = &annotation?.type_annotation else {
        return None;
    };
    let name = match &reference.type_name {
        TSTypeName::IdentifierReference(id) => symbols
            .imports
            .get(id.name.as_str())
            .map_or(id.name.as_str(), |import| import.name.as_str()),
        TSTypeName::QualifiedName(name) => name.right.name.as_str(),
        _ => return None,
    };
    match name {
        "FastifyInstance" => Some(FastifyType::Instance),
        "FastifyPluginAsync"
        | "FastifyPluginCallback"
        | "FastifyPluginAsyncTypebox"
        | "FastifyPluginCallbackTypebox" => Some(FastifyType::Plugin),
        _ => None,
    }
}

impl<'a> Visit<'a> for ModuleFacts<'a> {
    /// Indexa constantes, enlaces CommonJS y variables con tipos de Fastify.
    fn visit_variable_declaration(&mut self, declaration: &VariableDeclaration<'a>) {
        let declaration = self.alloc(declaration);
        for binding in &declaration.declarations {
            match fastify_type(binding.type_annotation.as_deref(), &self.symbols) {
                Some(FastifyType::Instance) => {
                    if let Some(id) = binding.id.get_binding_identifier() {
                        self.typed_receivers.insert(id.span.start, id.span.start);
                    }
                }
                Some(FastifyType::Plugin) => {
                    if let Some(init) = &binding.init {
                        self.typed_plugins.push(init);
                    }
                }
                None => {}
            }
        }
        if declaration.kind.is_const() {
            for binding in &declaration.declarations {
                let Some(init) = &binding.init else { continue };
                if let Some(id) = binding.id.get_binding_identifier() {
                    self.bindings.insert(id.span.start, Value::Expression(init));
                } else if let BindingPattern::ObjectPattern(pattern) = &binding.id
                    && let Some((specifier, None)) = require_reference(init)
                {
                    for property in &pattern.properties {
                        if let Some(id) = property.value.get_binding_identifier()
                            && let Some(name) = property
                                .key
                                .static_name()
                                .and_then(|name| name.into_cow_str())
                        {
                            self.require_bindings.insert(
                                id.span.start,
                                ImportedSymbol {
                                    specifier: specifier.to_owned(),
                                    name: name.to_string(),
                                },
                            );
                        }
                    }
                }
            }
        }
        walk::walk_variable_declaration(self, declaration);
    }

    /// Indexa las funciones declaradas y sus parámetros de Fastify.
    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        let function = self.alloc(function);
        if let Some(id) = &function.id {
            self.bindings
                .insert(id.span.start, Value::Function(function));
        }
        self.record_parameters(function.span.start, &function.params);
        walk::walk_function(self, function, flags);
    }

    /// Indexa los parámetros de Fastify en funciones flecha.
    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        self.record_parameters(arrow.span.start, &arrow.params);
        walk::walk_arrow_function_expression(self, arrow);
    }

    /// Keeps anonymous ESM default exports available for imported plugin or schema references.
    fn visit_export_default_declaration(&mut self, declaration: &ExportDefaultDeclaration<'a>) {
        let declaration = self.alloc(declaration);
        self.default_export = match &declaration.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(function) => {
                Some(Value::Function(function))
            }
            value => value.as_expression().map(Value::Expression),
        };
        walk::walk_export_default_declaration(self, declaration);
    }

    /// Records CommonJS default and named exports, including object-literal export tables.
    fn visit_assignment_expression(&mut self, assignment: &AssignmentExpression<'a>) {
        let assignment = self.alloc(assignment);
        if let AssignmentTarget::StaticMemberExpression(member) = &assignment.left {
            let expression = assignment.right.get_inner_expression();
            let value = Value::Expression(expression);
            if member.property.name == "exports" && is_identifier(&member.object, "module") {
                self.cjs_exports.insert("default".into(), value);
                if let Expression::ObjectExpression(object) = expression {
                    for property in properties(object).flatten() {
                        self.cjs_exports
                            .insert(property.name, Value::Expression(property.value));
                    }
                }
            } else if is_identifier(&member.object, "exports") || is_module_exports(&member.object)
            {
                self.cjs_exports
                    .insert(member.property.name.to_string(), value);
            }
        }
        walk::walk_assignment_expression(self, assignment);
    }

    /// Guarda las llamadas para resolver aplicaciones, montajes y rutas después de indexar el módulo.
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        let call = self.alloc(call);
        self.calls.push(call);
        walk::walk_call_expression(self, call);
    }
}

struct Module<'a> {
    source: &'a str,
    line_starts: Vec<usize>,
    scoping: Scoping,
    facts: ModuleFacts<'a>,
}

impl Module<'_> {
    /// Resolves a reference to the exact lexical binding, including shadowed parameters.
    fn binding(&self, identifier: &IdentifierReference<'_>) -> Option<u32> {
        let symbol = self
            .scoping
            .get_reference(identifier.reference_id.get()?)
            .symbol_id()?;
        Some(self.scoping.symbol_span(symbol).start)
    }

    /// Checks that a locally resolved symbol is the module's top-level binding.
    fn is_root_binding(&self, identifier: &IdentifierReference<'_>, offset: u32) -> bool {
        self.scoping
            .get_binding(self.scoping.root_scope_id(), identifier.name)
            .is_some_and(|symbol| self.scoping.symbol_span(symbol).start == offset)
    }

    /// Converts Oxc byte offsets to one-based source coordinates.
    fn position(&self, offset: u32) -> (usize, usize) {
        let offset = offset as usize;
        let line = self.line_starts.partition_point(|start| *start <= offset);
        let start = self.line_starts[line - 1];
        (line, self.source[start..offset].chars().count() + 1)
    }

    /// Retrieves the full declaration line for route evidence.
    fn snippet(&self, line: usize) -> String {
        let end = self
            .line_starts
            .get(line)
            .copied()
            .unwrap_or(self.source.len());
        self.source[self.line_starts[line - 1]..end]
            .trim()
            .to_owned()
    }
}

struct Project<'a> {
    modules: BTreeMap<&'a str, Module<'a>>,
    resolver: &'a ModuleResolver,
}

impl<'a> Project<'a> {
    /// Builds source evidence for a TypeScript or JavaScript declaration.
    fn source(&self, file: &str, span: Span) -> ContractSource {
        let module = &self.modules[file];
        let (line, column) = module.position(span.start);
        let (end_line, end_column) = module.position(span.end);
        ContractSource {
            file: file.to_owned(),
            pointer: String::new(),
            span: Some(SourceSpan {
                line,
                column,
                end_line,
                end_column,
            }),
        }
    }

    /// Resolves ESM exports through the shared resolver and falls back to CommonJS bindings.
    fn import(&self, file: &str, import: &ImportedSymbol) -> Option<Site<'a>> {
        if let Some((resolved_file, local)) = resolve_imported_symbol(
            file,
            import,
            &|path| self.modules.get(path).map(|module| &module.facts.symbols),
            &|importer, specifier| self.resolver.resolve_import(importer, specifier),
        ) {
            let (&file, module) = self.modules.get_key_value(resolved_file.as_str())?;
            let symbol = module
                .scoping
                .get_binding(module.scoping.root_scope_id(), local.as_str().into());
            let value = symbol
                .and_then(|symbol| {
                    module
                        .facts
                        .bindings
                        .get(&module.scoping.symbol_span(symbol).start)
                })
                .copied()
                .or_else(|| {
                    (local == "default")
                        .then_some(module.facts.default_export)
                        .flatten()
                })?;
            return Some(Site { file, value });
        }
        let target = self.resolver.resolve_import(file, &import.specifier)?;
        let (&file, module) = self.modules.get_key_value(target.as_str())?;
        let value = *module.facts.cjs_exports.get(&import.name)?;
        Some(Site { file, value })
    }

    /// Identifies imported values from ESM, namespace access or CommonJS require.
    fn import_reference(&self, site: Site<'a>) -> Option<ImportedSymbol> {
        let module = &self.modules[site.file];
        let expression = site.expression()?;
        if let Some((specifier, name)) = require_reference(expression) {
            return Some(ImportedSymbol {
                specifier: specifier.into(),
                name: name.unwrap_or("default").into(),
            });
        }
        if let Expression::Identifier(identifier) = expression {
            let offset = module.binding(identifier)?;
            if let Some(import) = module.facts.require_bindings.get(&offset) {
                return Some(import.clone());
            }
            if module.is_root_binding(identifier, offset) {
                let name = identifier.name.as_str();
                return module.facts.symbols.imports.get(name).cloned().or_else(|| {
                    module
                        .facts
                        .symbols
                        .namespace_imports
                        .get(name)
                        .map(|specifier| ImportedSymbol {
                            specifier: specifier.clone(),
                            name: "default".into(),
                        })
                });
            }
        }
        if let Some((object, name)) = member(expression)
            && let Expression::Identifier(identifier) = object.get_inner_expression()
            && let Some(offset) = module.binding(identifier)
        {
            if let Some(Value::Expression(init)) = module.facts.bindings.get(&offset)
                && let Some((specifier, None)) = require_reference(init)
            {
                return Some(ImportedSymbol {
                    specifier: specifier.into(),
                    name: name.into(),
                });
            }
            if module.is_root_binding(identifier, offset) {
                let specifier = module
                    .facts
                    .symbols
                    .namespace_imports
                    .get(identifier.name.as_str())?;
                return Some(ImportedSymbol {
                    specifier: specifier.clone(),
                    name: name.into(),
                });
            }
        }
        None
    }

    /// Follows a single immutable lexical or imported binding.
    fn binding_value(&self, site: Site<'a>) -> Option<Site<'a>> {
        if let Some(import) = self.import_reference(site) {
            return self.import(site.file, &import);
        }
        if let Expression::Identifier(identifier) = site.expression()? {
            let module = &self.modules[site.file];
            return Some(Site {
                file: site.file,
                value: *module.facts.bindings.get(&module.binding(identifier)?)?,
            });
        }
        None
    }

    /// Resolves a static value through aliases with a depth and cycle limit.
    fn resolve_value(&self, mut site: Site<'a>) -> Option<Site<'a>> {
        let mut active = BTreeSet::new();
        while active.len() < MAX_SCHEMA_DEPTH && active.insert((site.file, site.span().start)) {
            match self.binding_value(site) {
                Some(next) => site = next,
                None => return Some(site),
            }
        }
        None
    }

    /// Identifies factory functions and supported schema namespace aliases.
    fn package_value(&self, site: Site<'a>, packages: &[&str], names: &[&str]) -> bool {
        self.resolve_value(site).is_some_and(|site| {
            if let Some(import) = self.import_reference(site) {
                return packages.contains(&import.specifier.as_str()) && names.contains(&import.name.as_str());
            }
            matches!(site.expression(), Some(Expression::Identifier(id))
                if self.modules[site.file].binding(id).is_none() && names.contains(&id.name.as_str()))
        })
    }

    /// Identifica una instancia creada por Fastify, aunque todavía no tenga rutas.
    fn application(&self, file: &'a str, call: &CallExpression<'a>) -> Option<RouteTarget> {
        self.package_value(
            Site::new(file, &call.callee),
            &["fastify"],
            &["default", "fastify", "Fastify"],
        )
        .then(|| (file.to_owned(), format!("<fastify@{}>", call.span.start)))
    }

    /// Resuelve el receptor a través de alias, parámetros y proveedores de tipos.
    fn receiver(&self, mut site: Site<'a>) -> Option<RouteTarget> {
        let mut typed_target = None;
        for _ in 0..MAX_SCHEMA_DEPTH {
            let Some(expression) = site.expression() else {
                break;
            };
            if let Expression::Identifier(id) = expression {
                let module = &self.modules[site.file];
                if let Some(binding) = module.binding(id) {
                    if let Some(offset) = module.facts.first_parameters.get(&binding) {
                        return Some(plugin_target(site.file, *offset));
                    }
                    if let Some(offset) = module.facts.typed_receivers.get(&binding) {
                        typed_target = Some(plugin_target(site.file, *offset));
                    }
                }
            }
            if let Some(next) = self.binding_value(site) {
                site = next;
            } else if let Expression::CallExpression(call) = expression {
                if let Some((receiver, "withTypeProvider")) = member(&call.callee) {
                    site = Site::new(site.file, receiver);
                } else {
                    return self.application(site.file, call).or(typed_target);
                }
            } else {
                break;
            }
        }
        typed_target
    }

    /// Resuelve la función de un plugin, incluso si está envuelta en fastify-plugin.
    fn plugin(&self, mut site: Site<'a>) -> Option<(&'a str, u32)> {
        for _ in 0..MAX_SCHEMA_DEPTH {
            site = self.resolve_value(site)?;
            match site.value {
                Value::Function(function) => {
                    return function
                        .body
                        .as_ref()
                        .map(|_| (site.file, function.span.start));
                }
                Value::Expression(_) => match site.expression()? {
                    Expression::ArrowFunctionExpression(arrow) => {
                        return Some((site.file, arrow.span.start));
                    }
                    Expression::FunctionExpression(function) => {
                        return Some((site.file, function.span.start));
                    }
                    Expression::CallExpression(call)
                        if self.package_value(
                            Site::new(site.file, &call.callee),
                            &["fastify-plugin"],
                            &["default", "fp", "fastifyPlugin", "fastify-plugin"],
                        ) =>
                    {
                        site = Site::new(site.file, argument(call, 0)?)
                    }
                    _ => return None,
                },
            }
        }
        None
    }
}

/// Creates a stable target for named and anonymous plugin functions.
fn plugin_target(file: &str, offset: u32) -> RouteTarget {
    (file.to_owned(), format!("<plugin@{offset}>"))
}

/// Reads a positional argument when it is available as an expression.
fn argument<'a>(call: &'a CallExpression<'a>, index: usize) -> Option<&'a Expression<'a>> {
    call.arguments.get(index)?.as_expression()
}

/// Reads a static member call, including quoted bracket notation.
fn member<'a>(expression: &'a Expression<'a>) -> Option<(&'a Expression<'a>, &'a str)> {
    match expression.get_inner_expression() {
        Expression::StaticMemberExpression(member) => {
            Some((&member.object, member.property.name.as_str()))
        }
        Expression::ComputedMemberExpression(member) => {
            Some((&member.object, string(&member.expression)?))
        }
        _ => None,
    }
}

/// Matches an identifier without evaluating the JavaScript expression.
fn is_identifier(expression: &Expression<'_>, name: &str) -> bool {
    matches!(expression.get_inner_expression(), Expression::Identifier(id) if id.name == name)
}

/// Matches the CommonJS module export namespace.
fn is_module_exports(expression: &Expression<'_>) -> bool {
    member(expression)
        .is_some_and(|(object, name)| name == "exports" && is_identifier(object, "module"))
}

/// Reads a CommonJS import and its optional named member.
fn require_reference<'a>(expression: &'a Expression<'a>) -> Option<(&'a str, Option<&'a str>)> {
    let (expression, name) =
        member(expression).map_or((expression, None), |(object, name)| (object, Some(name)));
    if let Expression::CallExpression(call) = expression.get_inner_expression()
        && is_identifier(&call.callee, "require")
    {
        return Some((string(argument(call, 0)?)?, name));
    }
    None
}

/// Reads a string or a template literal with no substitutions.
fn string<'a>(expression: &'a Expression<'a>) -> Option<&'a str> {
    match expression.get_inner_expression() {
        Expression::StringLiteral(literal) => literal.value.as_str(),
        Expression::TemplateLiteral(literal) => literal.single_quasi()?.as_str(),
        _ => None,
    }
}

struct Property<'a> {
    name: String,
    value: &'a Expression<'a>,
    span: Span,
}

enum FastifyCall<'a> {
    Route(&'a str),
    Mount(RouteTarget, Option<&'a str>),
    UnresolvedMount,
}

/// Enumerates static properties and reports the spans of unsupported dynamic keys or spreads.
fn properties<'a>(
    object: &'a ObjectExpression<'a>,
) -> impl Iterator<Item = Result<Property<'a>, Span>> {
    object.properties.iter().map(|property| {
        let ObjectPropertyKind::ObjectProperty(property) = property else {
            return Err(property.span());
        };
        let name = property
            .key
            .static_name()
            .and_then(|name| name.into_cow_str())
            .ok_or(property.key.span())?;
        Ok(Property {
            name: name.into_owned(),
            value: &property.value,
            span: property.span,
        })
    })
}

impl<'a> Project<'a> {
    /// Expande los montajes y asocia cada ruta resuelta con su contrato original.
    fn extract(
        &self,
        service: &str,
        mount_prefix: Option<&str>,
        route_files: &BTreeSet<String>,
    ) -> FastifySnapshot {
        let mut graph = RouteMountGraph::default();
        let mut calls: BTreeMap<RouteTarget, Vec<_>> = BTreeMap::new();
        let mut pending = VecDeque::new();
        let mut scheduled = BTreeSet::new();
        let typed_plugins: BTreeSet<_> = self
            .modules
            .iter()
            .flat_map(|(&file, module)| {
                module
                    .facts
                    .typed_plugins
                    .iter()
                    .filter_map(move |init| self.plugin(Site::new(file, init)))
            })
            .collect();

        // Registra los receptores tipados incluso cuando no tienen un montaje conocido.
        for target in typed_plugins
            .iter()
            .map(|&(file, offset)| plugin_target(file, offset))
            .chain(self.modules.iter().flat_map(|(&file, module)| {
                module
                    .facts
                    .typed_receivers
                    .values()
                    .map(move |&offset| plugin_target(file, offset))
            }))
        {
            if scheduled.insert(target.clone()) {
                graph.add_router(target.clone(), Some(String::new()), 0);
                pending.push_back(target);
            }
        }

        for (&file, module) in &self.modules {
            for &call in &module.facts.calls {
                if let Some(target) = self.application(file, call) {
                    if scheduled.insert(target.clone()) {
                        graph.add_application(target.clone());
                        pending.push_back(target);
                    }
                    continue;
                }
                if let Some((receiver, name)) = member(&call.callee)
                    && (matches!(name, "register" | "route") || HttpMethod::parse(name).is_some())
                    && let Some(target) = self.receiver(Site::new(file, receiver))
                {
                    let kind = if name == "register" {
                        self.registration(file, call)
                    } else {
                        FastifyCall::Route(name)
                    };
                    calls.entry(target).or_default().push((file, call, kind));
                    continue;
                }

                // Una llamada directa pasa la instancia al parámetro sin agregar prefijo.
                if !call.arguments.is_empty()
                    && let Some((callee_file, offset)) = self.plugin(Site::new(file, &call.callee))
                {
                    let parameters = self.modules[callee_file]
                        .facts
                        .typed_parameters
                        .get(&offset)
                        .into_iter()
                        .flatten()
                        .copied();
                    let contextual = typed_plugins
                        .contains(&(callee_file, offset))
                        .then_some((0, offset));
                    for (index, target) in parameters.chain(contextual).collect::<BTreeSet<_>>() {
                        if let Some(parent) = argument(call, index)
                            .and_then(|arg| self.receiver(Site::new(file, arg)))
                        {
                            let mount =
                                FastifyCall::Mount(plugin_target(callee_file, target), Some(""));
                            calls.entry(parent).or_default().push((file, call, mount));
                        }
                    }
                }
            }
        }

        let mut operations = Vec::new();
        let mut schema_diagnostics = Vec::new();
        while let Some(target) = pending.pop_front() {
            for &(file, call, ref kind) in calls.get(&target).into_iter().flatten() {
                let line = self.modules[file].position(call.span.start).0;
                let name = match kind {
                    FastifyCall::Route(name) => name,
                    FastifyCall::Mount(child, Some(prefix)) => {
                        graph.add_mount(
                            target.clone(),
                            child.clone(),
                            (*prefix).into(),
                            file,
                            line,
                        );
                        if scheduled.insert(child.clone()) {
                            graph.add_router(child.clone(), Some(String::new()), line);
                            pending.push_back(child.clone());
                        }
                        continue;
                    }
                    FastifyCall::Mount(child, None) => {
                        graph.add_unresolved_mount(target.clone(), child.clone(), file, line);
                        continue;
                    }
                    FastifyCall::UnresolvedMount => {
                        graph.mark_unresolved(file, line);
                        continue;
                    }
                };
                let Some(route) = self.route(file, call, name) else {
                    graph.mark_unresolved(file, line);
                    continue;
                };
                if route.incomplete_methods {
                    graph.mark_unresolved(file, line);
                    // Expand the known path through mounts even when its method is unknown.
                    graph.add_operation(
                        target.clone(),
                        RouteOperation {
                            method: HttpMethod::Get,
                            path: route.path.to_owned(),
                            file: file.to_owned(),
                            line,
                            snippet: String::new(),
                        },
                    );
                }
                if route.methods.is_empty() {
                    continue;
                }
                let operation = operations.len();
                operations.push((file, call.span, route.options, None::<EndpointContract>));
                for method in route.methods {
                    graph.add_operation(
                        target.clone(),
                        RouteOperation {
                            method,
                            path: route.path.to_owned(),
                            file: file.to_owned(),
                            line,
                            // Carry the exact operation across mount expansion, even on shared lines.
                            snippet: operation.to_string(),
                        },
                    );
                }
            }
        }

        let mut routes = graph.resolve(service, mount_prefix, normalize_route_path, route_files);
        let mut contract = ApiContract::default();
        routes.routes.retain_mut(|route| {
            if route.snippet.is_empty() {
                contract.mark_path_incomplete(&route.endpoint.normalized_path);
                return false;
            }
            let Ok(index) = route.snippet.parse::<usize>() else {
                return false;
            };
            let Some((file, span, options, endpoint)) = operations.get_mut(index) else {
                return false;
            };
            route.snippet = self.modules[route.file.as_str()].snippet(route.line);
            // Evalúa el esquema una sola vez y solo si la ruta tiene un prefijo resuelto.
            let endpoint = endpoint.get_or_insert_with(|| {
                self.endpoint(file, *span, *options, &mut schema_diagnostics)
            });
            contract
                .endpoints
                .entry(route.endpoint.clone())
                .or_insert_with(|| endpoint.clone());
            true
        });
        schema_diagnostics.sort_by_key(|(source, _)| {
            let position = source
                .span
                .as_ref()
                .map(|span| (span.line, span.column, span.end_line, span.end_column));
            (source.file.clone(), position)
        });
        schema_diagnostics.dedup();
        FastifySnapshot {
            routes,
            contract,
            schema_diagnostics,
        }
    }

    /// Lee el destino y prefijo de un registro de plugin.
    fn registration(&self, file: &'a str, call: &'a CallExpression<'a>) -> FastifyCall<'a> {
        let child = argument(call, 0).and_then(|plugin| self.plugin(Site::new(file, plugin)));
        let prefix = if call.arguments.len() < 2 {
            Some("")
        } else {
            argument(call, 1).and_then(|options| self.registration_prefix(Site::new(file, options)))
        };
        match child {
            Some((child_file, offset)) => {
                FastifyCall::Mount(plugin_target(child_file, offset), prefix)
            }
            None => FastifyCall::UnresolvedMount,
        }
    }

    /// Reads the optional static prefix from registration options.
    fn registration_prefix(&self, options: Site<'a>) -> Option<&'a str> {
        let (file, object) = self.object(options)?;
        let mut prefix = Some("");
        for property in properties(object) {
            match property {
                Ok(property) if property.name == "prefix" => {
                    prefix = self.literal(Site::new(file, property.value));
                }
                Err(_) => prefix = None,
                _ => {}
            }
        }
        prefix
    }

    /// Reads either a shorthand operation or a full Fastify route options object.
    fn route(&self, file: &'a str, call: &'a CallExpression<'a>, name: &str) -> Option<Route<'a>> {
        let first = Site::new(file, argument(call, 0)?);
        if name != "route" {
            let options = argument(call, 1).map(|options| Site::new(file, options));
            // A two-argument function is a handler. A resolvable object is options.
            let options = options.filter(|options| {
                call.arguments.len() >= 3 || {
                    self.resolve_value(*options).is_some_and(|site| {
                        matches!(site.expression(), Some(Expression::ObjectExpression(_)))
                    })
                }
            });
            return Some(Route {
                methods: BTreeSet::from([HttpMethod::parse(name)?]),
                incomplete_methods: false,
                path: self.literal(first)?,
                options,
            });
        }
        let (file, object) = self.object(first)?;
        let mut method = None;
        let mut path = None;
        for property in properties(object) {
            match property {
                Ok(property) if property.name == "method" => {
                    method = Some(Site::new(file, property.value))
                }
                Ok(property) if property.name == "url" => {
                    path = self.literal(Site::new(file, property.value))
                }
                Err(_) => (method, path) = (None, None),
                _ => {}
            }
        }
        let parse = |site: Site<'a>| self.literal(site).and_then(HttpMethod::parse);
        let resolved = method.and_then(|method| self.resolve_value(method));
        let mut incomplete_methods = false;
        let methods: BTreeSet<_> = if let Some(method) = resolved
            && let Some(Expression::ArrayExpression(array)) = method.expression()
        {
            array
                .elements
                .iter()
                .filter_map(|element| {
                    let method = element
                        .as_expression()
                        .and_then(|value| parse(Site::new(method.file, value)));
                    incomplete_methods |= method.is_none();
                    method
                })
                .collect()
        } else {
            resolved.and_then(parse).into_iter().collect()
        };
        Some(Route {
            incomplete_methods: incomplete_methods || methods.is_empty(),
            methods,
            path: path?,
            options: Some(first),
        })
    }

    /// Resolves an object constant and keeps the module that contains its properties.
    fn object(&self, site: Site<'a>) -> Option<(&'a str, &'a ObjectExpression<'a>)> {
        let site = self.resolve_value(site)?;
        match site.expression()? {
            Expression::ObjectExpression(object) => Some((site.file, object)),
            _ => None,
        }
    }

    /// Resolves a string literal through immutable aliases.
    fn literal(&self, site: Site<'a>) -> Option<&'a str> {
        string(self.resolve_value(site)?.expression()?)
    }

    /// Adds contract evidence and records schema uncertainty separately from route coverage.
    fn endpoint(
        &self,
        file: &'a str,
        span: Span,
        options: Option<Site<'a>>,
        diagnostics: &mut Vec<(ContractSource, ExtractionFailure)>,
    ) -> EndpointContract {
        let mut endpoint = EndpointContract::default().with_source(self.source(file, span));
        let Some(options) = options else {
            return endpoint;
        };
        match self.property(options, "schema") {
            Ok(Some(schema)) => {
                for name in [
                    "body",
                    "querystring",
                    "query",
                    "headers",
                    "params",
                    "response",
                ] {
                    let result = match self.property(schema, name) {
                        Ok(Some(declaration)) => {
                            self.endpoint_schema(&mut endpoint, name, declaration, diagnostics)
                        }
                        Ok(None) => Ok(()),
                        Err(site) => Err(site),
                    };
                    if let Err(site) = result {
                        self.mark_schema_unresolved(
                            &mut endpoint,
                            diagnostics,
                            site.file,
                            site.span(),
                        );
                    }
                }
            }
            Ok(None) => {}
            Err(site) => {
                self.mark_schema_unresolved(&mut endpoint, diagnostics, site.file, site.span())
            }
        }
        endpoint
    }

    /// Records a schema diagnostic without changing route coverage.
    fn mark_schema_unresolved(
        &self,
        endpoint: &mut EndpointContract,
        diagnostics: &mut Vec<(ContractSource, ExtractionFailure)>,
        file: &str,
        span: Span,
    ) {
        endpoint.mark_incomplete();
        diagnostics.push((
            self.source(file, span),
            ExtractionFailure::RouteDeclarationUnresolved,
        ));
    }

    /// Reads the last matching key, accounting for possible overrides by dynamic keys.
    fn property(&self, site: Site<'a>, name: &str) -> Result<Option<Site<'a>>, Site<'a>> {
        let (file, object) = self.object(site).ok_or(site)?;
        let mut result = Ok(None);
        for property in properties(object) {
            match property {
                Ok(property) if property.name == name => {
                    result = Ok(Some(Site::new(file, property.value)))
                }
                Err(_) => result = Err(site),
                _ => {}
            }
        }
        result
    }

    /// Maps Fastify schema sections to their corresponding contract components.
    fn endpoint_schema(
        &self,
        endpoint: &mut EndpointContract,
        name: &str,
        site: Site<'a>,
        diagnostics: &mut Vec<(ContractSource, ExtractionFailure)>,
    ) -> Result<(), Site<'a>> {
        if name == "response" {
            let (file, object) = self.object(site).ok_or(site)?;
            for status in properties(object) {
                let status = match status {
                    Ok(status) => status,
                    Err(span) => {
                        self.mark_schema_unresolved(endpoint, diagnostics, file, span);
                        continue;
                    }
                };
                if !is_success_status(&status.name) {
                    continue;
                }
                match self.schema(Site::new(file, status.value), Direction::Response) {
                    Ok(shape) => {
                        let status = status.name.to_ascii_lowercase();
                        endpoint
                            .response_bodies
                            .insert(status.clone(), shape.body());
                        let mut fields = BTreeMap::new();
                        shape.flatten("", &mut fields);
                        endpoint.responses.insert(status, fields);
                    }
                    Err(site) => {
                        self.mark_schema_unresolved(endpoint, diagnostics, site.file, site.span());
                    }
                }
            }
            return Ok(());
        }
        let shape = self.schema(site, Direction::Request)?;
        if name == "body" {
            endpoint.request_body = Some(shape.body());
            shape.flatten("", &mut endpoint.request_fields);
        } else {
            let location = match name {
                "headers" => "header",
                "params" => "path",
                _ => "query",
            };
            if shape.label != "object" && shape.fields.is_empty() {
                return Err(site);
            }
            for (name, field) in shape.fields {
                let schema = ParameterSchema::new(
                    field.shape.label,
                    location == "path" || field.shape.required,
                )
                .with_sources(field.declaration, field.shape.source);
                endpoint
                    .parameters
                    .insert((location.to_owned(), name), schema);
            }
        }
        Ok(())
    }
}

struct Route<'a> {
    methods: BTreeSet<HttpMethod>,
    incomplete_methods: bool,
    path: &'a str,
    options: Option<Site<'a>>,
}

/// Matches numeric 2xx status codes and Fastify's 2xx wildcard.
fn is_success_status(status: &str) -> bool {
    status.eq_ignore_ascii_case("2xx")
        || matches!(status.as_bytes(), [b'2', b'0'..=b'9', b'0'..=b'9'])
}

#[derive(Clone, Copy)]
enum Direction {
    Request,
    Response,
}

struct Shape {
    label: String,
    source: ContractSource,
    zod: bool,
    required: bool,
    required_source: Option<ContractSource>,
    conditional: bool,
    fields: BTreeMap<String, Field>,
    items: Option<Box<Shape>>,
    required_names: BTreeMap<String, ContractSource>,
}

struct Field {
    declaration: ContractSource,
    shape: Shape,
}

#[derive(Clone, Copy)]
enum Combination {
    Union,
    Intersection,
}

impl Shape {
    /// Starts a simple schema node with its inferred type and exact declaration.
    fn new(label: impl Into<String>, source: ContractSource) -> Self {
        Self {
            label: label.into(),
            source,
            zod: false,
            required: true,
            required_source: None,
            conditional: false,
            fields: BTreeMap::new(),
            items: None,
            required_names: BTreeMap::new(),
        }
    }

    /// Records a requiredness modifier at the point where it is applied.
    fn set_required(&mut self, required: bool, source: ContractSource) {
        self.required = required;
        self.required_source = Some(source);
    }

    /// Retains null alongside the other canonical types.
    fn nullable(&mut self, source: ContractSource) {
        self.label = normalize_union_type_labels(&[std::mem::take(&mut self.label), "null".into()]);
        self.source = source;
    }

    /// Converts the root schema to a contract body.
    fn body(&self) -> FieldSchema {
        FieldSchema::new(self.label.clone(), false, false).with_sources(
            self.source.clone(),
            None,
            None,
        )
    }

    /// Emits nested object and array paths using the existing contract notation.
    fn flatten(self, prefix: &str, output: &mut BTreeMap<String, FieldSchema>) {
        for (name, mut field) in self.fields {
            let path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}.{name}")
            };
            field.shape.conditional |= self.conditional;
            let required = field.shape.required && !field.shape.conditional;
            output.insert(
                path.clone(),
                FieldSchema::new(field.shape.label.clone(), required, field.shape.conditional)
                    .with_sources(
                        field.declaration,
                        Some(field.shape.source.clone()),
                        field.shape.required_source.clone(),
                    ),
            );
            field.shape.flatten(&path, output);
        }
        if let Some(mut items) = self.items {
            items.conditional |= self.conditional;
            items.flatten(&format!("{prefix}[]"), output);
        }
    }

    /// Applies JSON Schema required lists after sibling allOf branches contribute properties.
    fn apply_required_names(&mut self) {
        for (name, source) in &self.required_names {
            if let Some(field) = self.fields.get_mut(name) {
                field.shape.set_required(true, source.clone());
            }
        }
    }

    /// Merges two branches, preserving conditional fields and nested array items.
    fn combine(
        mut self,
        mut other: Self,
        combination: Combination,
        source: &ContractSource,
    ) -> Self {
        let union = matches!(combination, Combination::Union);
        if self.label != other.label {
            self.label = if union {
                normalize_union_type_labels(&[self.label, other.label])
            } else {
                intersect_labels(&self.label, &other.label)
            };
            self.source = source.clone();
        }
        let required = if union {
            self.required && other.required
        } else {
            self.required || other.required
        };
        if self.required != other.required {
            self.set_required(required, source.clone());
        }
        self.conditional = if union {
            self.conditional || other.conditional
        } else {
            self.conditional && other.conditional
        };
        if union {
            for (name, field) in &mut self.fields {
                if !other.fields.contains_key(name) {
                    field.shape.conditional = true;
                    field.shape.set_required(false, source.clone());
                }
            }
        }
        for (name, mut field) in other.fields {
            if let Some(previous) = self.fields.remove(&name) {
                field.shape = previous.shape.combine(field.shape, combination, source);
                field.declaration = previous.declaration;
            } else if union {
                field.shape.conditional = true;
                field.shape.set_required(false, source.clone());
            }
            self.fields.insert(name, field);
        }
        self.items = match (self.items, other.items.take()) {
            (Some(left), Some(right)) => Some(Box::new(left.combine(*right, combination, source))),
            (Some(mut items), None) | (None, Some(mut items)) => {
                items.conditional |= union;
                Some(items)
            }
            (None, None) => None,
        };
        if union {
            self.required_names.clear();
        } else {
            self.required_names.extend(other.required_names);
            self.apply_required_names();
        }
        self
    }
}

/// Intersects canonical labels, keeping integer as the narrower numeric type.
fn intersect_labels(left: &str, right: &str) -> String {
    if left == "unknown" || right == "unknown" {
        return if left == "unknown" { right } else { left }.to_owned();
    }
    let mut common = Vec::new();
    for a in left.split(" | ") {
        for b in right.split(" | ") {
            if a == b || (a == "integer" && b == "number") {
                common.push(a.to_owned());
            } else if a == "number" && b == "integer" {
                common.push(b.to_owned());
            }
        }
    }
    normalize_union_type_labels(&common)
}

#[derive(Clone, Copy)]
enum Dialect {
    TypeBox,
    Zod,
}

struct SchemaEvaluator<'p, 'a> {
    project: &'p Project<'a>,
    direction: Direction,
    active: BTreeSet<(&'a str, u32, u32)>,
}

impl<'a> Project<'a> {
    /// Evaluates a schema independently so a dynamic component does not hide other components.
    fn schema(&self, site: Site<'a>, direction: Direction) -> Result<Shape, Site<'a>> {
        SchemaEvaluator {
            project: self,
            direction,
            active: BTreeSet::new(),
        }
        .evaluate(site)
    }
}

impl<'a> SchemaEvaluator<'_, 'a> {
    /// Bounds recursion through both nested syntax and cross-file schema references.
    fn evaluate(&mut self, site: Site<'a>) -> Result<Shape, Site<'a>> {
        let span = site.span();
        let key = (site.file, span.start, span.end);
        if self.active.len() >= MAX_SCHEMA_DEPTH || !self.active.insert(key) {
            return Err(site);
        }
        let result = if let Some(target) = self.project.binding_value(site) {
            self.evaluate(target)
        } else {
            match site.expression() {
                Some(Expression::CallExpression(call)) => self.call(site, call),
                Some(Expression::ObjectExpression(object)) => self.json_schema(site, object),
                _ => Err(site),
            }
        };
        self.active.remove(&key);
        result
    }

    /// Dispatches schema constructors and Zod chains through the same evaluator.
    fn call(&mut self, site: Site<'a>, call: &'a CallExpression<'a>) -> Result<Shape, Site<'a>> {
        let (receiver, method) = member(&call.callee).ok_or(site)?;
        let receiver = Site::new(site.file, receiver);
        if self
            .project
            .package_value(receiver, &["@sinclair/typebox", "typebox"], &["Type"])
        {
            self.constructor(site, call, method, Dialect::TypeBox)
        } else if self.project.package_value(
            receiver,
            &["zod", "zod/v3", "zod/v4"],
            &["z", "default"],
        ) {
            let mut shape = self.constructor(site, call, method, Dialect::Zod)?;
            shape.zod = true;
            Ok(shape)
        } else {
            let shape = self.evaluate(receiver)?;
            if !shape.zod {
                return Err(site);
            }
            self.zod_method(site, call, method, shape)
        }
    }

    /// Evaluates TypeBox and Zod constructors that share the contract representation.
    fn constructor(
        &mut self,
        site: Site<'a>,
        call: &'a CallExpression<'a>,
        method: &str,
        dialect: Dialect,
    ) -> Result<Shape, Site<'a>> {
        let source = self.project.source(site.file, site.span());
        let arg = |index| {
            argument(call, index)
                .map(|expression| Site::new(site.file, expression))
                .ok_or(site)
        };
        let primitive = match (dialect, method) {
            (Dialect::TypeBox, "String") | (Dialect::Zod, "string" | "enum") => Some("string"),
            (Dialect::TypeBox, "Number") | (Dialect::Zod, "number") => Some("number"),
            (Dialect::TypeBox, "Integer") | (Dialect::Zod, "int") => Some("integer"),
            (Dialect::TypeBox, "Boolean") | (Dialect::Zod, "boolean") => Some("boolean"),
            (Dialect::TypeBox, "Null") | (Dialect::Zod, "null") => Some("null"),
            _ => None,
        };
        if let Some(label) = primitive {
            return Ok(Shape::new(label, source));
        }
        let mut shape = match (dialect, method) {
            (Dialect::TypeBox, "Literal") | (Dialect::Zod, "literal") => {
                let literal = self.project.resolve_value(arg(0)?).ok_or(site)?;
                let label = literal_type(literal.expression().ok_or(literal)?).ok_or(literal)?;
                return Ok(Shape::new(label, source));
            }
            (Dialect::TypeBox, "Object") | (Dialect::Zod, "object") => {
                let mut shape = Shape::new("object", source);
                shape.fields = self.fields(arg(0)?, false)?;
                return Ok(shape);
            }
            (Dialect::TypeBox, "Array") | (Dialect::Zod, "array") => {
                let mut shape = Shape::new("array", source);
                shape.items = Some(Box::new(self.evaluate(arg(0)?)?));
                return Ok(shape);
            }
            (Dialect::TypeBox, "Union" | "Intersect" | "Composite") | (Dialect::Zod, "union") => {
                let combination = if matches!(method, "Union" | "union") {
                    Combination::Union
                } else {
                    Combination::Intersection
                };
                return self.variants(arg(0)?, combination, &source);
            }
            (Dialect::Zod, "intersection") => {
                let left = self.evaluate(arg(0)?)?;
                return Ok(left.combine(
                    self.evaluate(arg(1)?)?,
                    Combination::Intersection,
                    &source,
                ));
            }
            (
                Dialect::TypeBox,
                "Optional" | "Nullable" | "Partial" | "Required" | "Pick" | "Omit" | "Ref",
            ) => self.evaluate(arg(0)?)?,
            _ => return Err(site),
        };
        match method {
            "Optional" => shape.set_required(false, source),
            "Nullable" => shape.nullable(source),
            "Partial" | "Required" => {
                for field in shape.fields.values_mut() {
                    field
                        .shape
                        .set_required(method == "Required", source.clone());
                }
            }
            "Pick" | "Omit" => {
                let names = self.names(arg(1)?)?;
                shape
                    .fields
                    .retain(|name, _| names.contains(name) == (method == "Pick"));
            }
            "Ref" => {}
            _ => unreachable!("TypeBox modifier was matched before evaluation"),
        }
        Ok(shape)
    }

    /// Aplica los modificadores de Zod que afectan al esquema inferido.
    fn zod_method(
        &mut self,
        site: Site<'a>,
        call: &'a CallExpression<'a>,
        method: &str,
        mut shape: Shape,
    ) -> Result<Shape, Site<'a>> {
        let source = self.project.source(site.file, site.span());
        let arg = || {
            argument(call, 0)
                .map(|expression| Site::new(site.file, expression))
                .ok_or(site)
        };
        match method {
            "int" if shape.label == "number" => {
                shape.label = "integer".into();
                shape.source = source;
            }
            "optional" => shape.set_required(false, source),
            "nonoptional" => shape.set_required(true, source),
            "nullable" => shape.nullable(source),
            "nullish" => {
                shape.nullable(source.clone());
                shape.set_required(false, source);
            }
            "default" if !call.arguments.is_empty() => {
                shape.set_required(matches!(self.direction, Direction::Response), source);
            }
            "array" => {
                let mut array = Shape::new("array", source);
                array.zod = true;
                array.items = Some(Box::new(shape));
                shape = array;
            }
            "extend" if shape.label == "object" => shape.fields.extend(self.fields(arg()?, false)?),
            "merge" if shape.label == "object" => {
                let other = self.evaluate(arg()?)?;
                if !other.zod || other.label != "object" {
                    return Err(arg()?);
                }
                shape.fields.extend(other.fields);
            }
            "pick" | "omit" if shape.label == "object" => {
                let names = self.mask(arg()?)?;
                shape
                    .fields
                    .retain(|name, _| names.contains(name) == (method == "pick"));
            }
            "partial" | "required" if shape.label == "object" => {
                let names = if call.arguments.is_empty() {
                    None
                } else {
                    Some(self.mask(arg()?)?)
                };
                for (name, field) in &mut shape.fields {
                    if names.as_ref().is_none_or(|names| names.contains(name)) {
                        field
                            .shape
                            .set_required(method == "required", source.clone());
                    }
                }
            }
            // Las validaciones y los metadatos conservan el tipo y la estructura.
            "min" | "max" | "length" | "email" | "uuid" | "url" | "regex" | "trim"
            | "toLowerCase" | "toUpperCase" | "nonempty" | "positive" | "negative"
            | "nonnegative" | "nonpositive" | "finite" | "safe" | "multipleOf" | "step" | "gt"
            | "gte" | "lt" | "lte" | "includes" | "startsWith" | "endsWith" | "describe"
            | "meta" | "strict" | "passthrough" | "strip" | "readonly" | "brand" | "refine"
            | "superRefine" => {}
            _ => return Err(site),
        }
        Ok(shape)
    }

    /// Converts JSON Schema literals and combines composition keywords with local constraints.
    fn json_schema(
        &mut self,
        site: Site<'a>,
        object: &'a ObjectExpression<'a>,
    ) -> Result<Shape, Site<'a>> {
        let source = self.project.source(site.file, site.span());
        let properties: BTreeMap<_, _> = properties(object)
            .map(|property| {
                property
                    .map(|p| (p.name, Site::new(site.file, p.value)))
                    .map_err(|_| site)
            })
            .collect::<Result<_, _>>()?;
        if let Some(reference) = properties.get("$ref") {
            return Err(*reference);
        }
        let mut shape = Shape::new("unknown", source.clone());
        if let Some(&ty) = properties.get("type") {
            let resolved = self.project.resolve_value(ty).ok_or(ty)?;
            let labels = match resolved.expression() {
                Some(Expression::ArrayExpression(_)) => self
                    .string_entries(resolved)?
                    .into_iter()
                    .map(|(value, _)| value.to_owned())
                    .collect(),
                _ => vec![self.project.literal(resolved).ok_or(ty)?.to_owned()],
            };
            if labels.iter().any(|label| {
                !matches!(
                    label.as_str(),
                    "string" | "integer" | "number" | "boolean" | "null" | "object" | "array"
                )
            }) {
                return Err(ty);
            }
            shape.label = normalize_union_type_labels(&labels);
            shape.source = self.project.source(resolved.file, resolved.span());
        }
        if let Some(&fields) = properties.get("properties") {
            if shape.label == "unknown" {
                shape.label = "object".into();
            }
            shape.fields = self.fields(fields, true)?;
        }
        if let Some(&items) = properties.get("items") {
            if shape.label == "unknown" {
                shape.label = "array".into();
            }
            shape.items = Some(Box::new(self.evaluate(items)?));
        }
        if let Some(&required) = properties.get("required") {
            shape.required_names = self
                .string_entries(required)?
                .into_iter()
                .map(|(name, site)| (name.to_owned(), self.project.source(site.file, site.span())))
                .collect();
            shape.apply_required_names();
        }
        for (key, combination) in [
            ("allOf", Combination::Intersection),
            ("anyOf", Combination::Union),
            ("oneOf", Combination::Union),
        ] {
            if let Some(&variants) = properties.get(key) {
                let branches = self.variants(variants, combination, &source)?;
                shape = shape.combine(branches, Combination::Intersection, &source);
            }
        }
        if let Some(&nullable) = properties.get("nullable") {
            match self
                .project
                .resolve_value(nullable)
                .and_then(Site::expression)
            {
                Some(Expression::BooleanLiteral(literal)) if literal.value => {
                    shape.nullable(source)
                }
                Some(Expression::BooleanLiteral(_)) => {}
                _ => return Err(nullable),
            }
        }
        Ok(shape)
    }

    /// Evaluates object properties and keeps declaration spans distinct from type spans.
    fn fields(
        &mut self,
        site: Site<'a>,
        optional_by_default: bool,
    ) -> Result<BTreeMap<String, Field>, Site<'a>> {
        let (file, object) = self.project.object(site).ok_or(site)?;
        let mut fields = BTreeMap::new();
        for property in properties(object) {
            let property = property.map_err(|_| site)?;
            let mut shape = self.evaluate(Site::new(file, property.value))?;
            if optional_by_default {
                shape.required = false;
            }
            fields.insert(
                property.name,
                Field {
                    declaration: self.project.source(file, property.span),
                    shape,
                },
            );
        }
        Ok(fields)
    }

    /// Evaluates a non-empty list of schema branches in source order.
    fn variants(
        &mut self,
        site: Site<'a>,
        combination: Combination,
        source: &ContractSource,
    ) -> Result<Shape, Site<'a>> {
        let (file, entries) = self.entries(site)?;
        let mut entries = entries.iter().map(|entry| {
            entry
                .as_expression()
                .map(|expression| Site::new(file, expression))
                .ok_or(site)
        });
        let first = self.evaluate(entries.next().ok_or(site)??)?;
        entries.try_fold(first, |shape, branch| {
            Ok(shape.combine(self.evaluate(branch?)?, combination, source))
        })
    }

    /// Resolves a concrete array used by combinators or key lists.
    fn entries(
        &self,
        site: Site<'a>,
    ) -> Result<(&'a str, &'a [ArrayExpressionElement<'a>]), Site<'a>> {
        let resolved = self.project.resolve_value(site).ok_or(site)?;
        match resolved.expression() {
            Some(Expression::ArrayExpression(array)) => Ok((resolved.file, &array.elements)),
            _ => Err(site),
        }
    }

    /// Reads an immutable list of strings and the location of each list member.
    fn string_entries(&self, site: Site<'a>) -> Result<Vec<(&'a str, Site<'a>)>, Site<'a>> {
        let (file, entries) = self.entries(site)?;
        entries
            .iter()
            .map(|entry| {
                let entry = Site::new(file, entry.as_expression().ok_or(site)?);
                Ok((self.project.literal(entry).ok_or(entry)?, entry))
            })
            .collect()
    }

    /// Reads TypeBox key lists and unions of literal keys used by Pick and Omit.
    fn names(&self, site: Site<'a>) -> Result<BTreeSet<String>, Site<'a>> {
        let resolved = self.project.resolve_value(site).ok_or(site)?;
        if let Some(Expression::CallExpression(call)) = resolved.expression()
            && let Some((receiver, method)) = member(&call.callee)
            && self.project.package_value(
                Site::new(resolved.file, receiver),
                &["@sinclair/typebox", "typebox"],
                &["Type"],
            )
        {
            let arg = Site::new(resolved.file, argument(call, 0).ok_or(site)?);
            if method == "Literal" {
                return Ok(BTreeSet::from([self
                    .project
                    .literal(arg)
                    .ok_or(arg)?
                    .to_owned()]));
            }
            if method == "Union" {
                let (file, entries) = self.entries(arg)?;
                return entries
                    .iter()
                    .map(|entry| {
                        let entry = Site::new(file, entry.as_expression().ok_or(arg)?);
                        let selected = self.project.resolve_value(entry).ok_or(entry)?;
                        if let Some(Expression::CallExpression(call)) = selected.expression()
                            && let Some((receiver, "Literal")) = member(&call.callee)
                            && self.project.package_value(
                                Site::new(selected.file, receiver),
                                &["@sinclair/typebox", "typebox"],
                                &["Type"],
                            )
                        {
                            let literal = Site::new(selected.file, argument(call, 0).ok_or(entry)?);
                            return self
                                .project
                                .literal(literal)
                                .map(str::to_owned)
                                .ok_or(literal);
                        }
                        Err(entry)
                    })
                    .collect();
            }
        }
        Ok(self
            .string_entries(site)?
            .into_iter()
            .map(|(name, _)| name.to_owned())
            .collect())
    }

    /// Reads the true keys from a Zod object mask.
    fn mask(&self, site: Site<'a>) -> Result<BTreeSet<String>, Site<'a>> {
        let (file, object) = self.project.object(site).ok_or(site)?;
        let mut names = BTreeSet::new();
        for property in properties(object) {
            let property = property.map_err(|_| site)?;
            let flag = Site::new(file, property.value);
            match self.project.resolve_value(flag).and_then(Site::expression) {
                Some(Expression::BooleanLiteral(literal)) if literal.value => {
                    names.insert(property.name);
                }
                Some(Expression::BooleanLiteral(_)) => {}
                _ => return Err(flag),
            }
        }
        Ok(names)
    }
}

/// Maps a schema literal to its canonical primitive label.
fn literal_type(expression: &Expression<'_>) -> Option<&'static str> {
    match expression.get_inner_expression() {
        Expression::StringLiteral(_) => Some("string"),
        Expression::BooleanLiteral(_) => Some("boolean"),
        Expression::NullLiteral(_) => Some("null"),
        Expression::NumericLiteral(literal) => Some(if literal.value.fract() == 0.0 {
            "integer"
        } else {
            "number"
        }),
        Expression::UnaryExpression(unary) if unary.operator.as_str() == "-" => {
            literal_type(&unary.argument).filter(|label| matches!(*label, "integer" | "number"))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use laine_core::model::ContractChange;
    use laine_core::openapi::diff_contracts;

    /// Builds the resolver from the same virtual files supplied to the extractor.
    fn snapshot(
        files: &[(&str, &str)],
        route_files: &[&str],
        prefix: Option<&str>,
    ) -> FastifySnapshot {
        let sources: BTreeMap<_, _> = files
            .iter()
            .map(|&(file, source)| (file.to_owned(), source.to_owned()))
            .collect();
        let resolver = ModuleResolver::from_git_snapshot(
            &sources.keys().cloned().collect::<Vec<_>>(),
            &BTreeMap::new(),
        );
        let route_files = route_files.iter().map(|file| (*file).to_owned()).collect();
        let (snapshot, parse_errors) =
            extract_fastify_snapshot("api", &sources, &resolver, prefix, &route_files);
        assert!(parse_errors.is_empty(), "{parse_errors:?}");
        snapshot
    }

    /// Looks up a contract operation by its expanded path and HTTP method.
    fn operation<'a>(
        snapshot: &'a FastifySnapshot,
        method: HttpMethod,
        path: &str,
    ) -> &'a EndpointContract {
        snapshot
            .contract
            .endpoints
            .iter()
            .find_map(|(key, endpoint)| {
                (key.method == method && key.normalized_path == path).then_some(endpoint)
            })
            .expect(path)
    }

    /// Exercises route overloads, aliased receivers, and typed application factories.
    #[test]
    fn extracts_shorthands_full_routes_and_type_provider_chains() {
        let source = r#"
import createFastify from 'fastify';
const app = createFastify().withTypeProvider<TypeBoxTypeProvider>();
const typed = app.withTypeProvider<ZodTypeProvider>();
const handle = () => {};
typed.get('/hooks/:id', handle);
typed.post('/hooks', { schema: { body: { type: 'string' } } }, handle);
typed.put('/hooks', { schema: { body: { type: 'integer' } }, handler: handle });
app.patch('/hooks', handle);
app.delete('/hooks', handle);
app.head('/hooks', handle);
app.options('/hooks', handle);
createFastify().withTypeProvider<ZodTypeProvider>().get('/direct', handle);
app.route({ method: ['GET', 'POST'], url: '/full', handler: handle });
const unrelated = { get() {} };
unrelated.get('/ignored', handle);
"#;
        let extracted = snapshot(&[("app.ts", source)], &[], Some("/api"));
        assert_eq!(extracted.routes.routes.len(), 10);
        assert!(extracted.routes.unresolved_mounts.is_empty());
        assert!(extracted.schema_diagnostics.is_empty());
        assert!(
            operation(&extracted, HttpMethod::Get, "/api/hooks/:id")
                .request_body
                .is_none()
        );
        assert_eq!(
            operation(&extracted, HttpMethod::Post, "/api/hooks")
                .request_body
                .as_ref()
                .unwrap()
                .field_type,
            "string"
        );
        assert_eq!(
            operation(&extracted, HttpMethod::Put, "/api/hooks")
                .request_body
                .as_ref()
                .unwrap()
                .field_type,
            "integer"
        );
        let full = operation(&extracted, HttpMethod::Post, "/api/full")
            .source()
            .unwrap();
        assert_eq!(
            full.span,
            Some(SourceSpan {
                line: 14,
                column: 1,
                end_line: 14,
                end_column: 70
            })
        );
        assert!(full.pointer.is_empty());
        assert_eq!(
            extract_fastify_routes("api", "app.ts", source, Some("/api")).unwrap(),
            extracted.routes.routes
        );
    }

    /// Checks stacked prefixes through ESM barrels, CommonJS exports and inline callbacks.
    #[test]
    fn resolves_cross_file_wrapped_plugins_and_inline_mounts() {
        let extracted = snapshot(
            &[
                (
                    "app.ts",
                    r#"
import { mountUsers } from './barrel';
const app = fastify();
app.register(mountUsers, { prefix: '/v1' });
app.register(mountUsers, { prefix: '/v2' });
app.register(async scoped => scoped.get('/ping', handler), { prefix: '/inline' });
"#,
                ),
                (
                    "barrel.ts",
                    "export { default as mountUsers } from './users';",
                ),
                (
                    "users.ts",
                    r#"
import fp from 'fastify-plugin';
const { routes: child } = require('./child.cjs');
const wrap = fp;
export default wrap(async (instance) => {
    const scoped = instance.withTypeProvider<ZodTypeProvider>();
    const localBody = { type: 'number' };
    scoped.get('/root', { schema: { response: { 200: localBody } } }, handler);
    scoped.register(child, { prefix: '/users' });
    function unrelated(instance) { instance.get('/shadowed', handler); }
});
"#,
                ),
                (
                    "child.cjs",
                    r#"
const fastifyPlugin = require('fastify-plugin');
module.exports = { routes: fastifyPlugin(function (app) {
    app.get('/:id', handler);
    app.register((server, _options, done) => {
        server.get('/all', handler);
        done();
    }, { prefix: '/list' });
}) };
"#,
                ),
            ],
            &[],
            Some("/api"),
        );
        let paths: BTreeSet<_> = extracted
            .routes
            .routes
            .iter()
            .map(|r| r.endpoint.normalized_path.as_str())
            .collect();
        assert_eq!(
            paths,
            BTreeSet::from([
                "/api/inline/ping",
                "/api/v1/root",
                "/api/v1/users/:id",
                "/api/v1/users/list/all",
                "/api/v2/root",
                "/api/v2/users/:id",
                "/api/v2/users/list/all",
            ])
        );
        assert!(
            extracted.routes.unresolved_mounts.is_empty(),
            "{:?}",
            extracted.routes.unresolved_mounts
        );
        assert!(extracted.schema_diagnostics.is_empty());
        assert_eq!(
            operation(&extracted, HttpMethod::Get, "/api/v2/root").response_bodies["200"]
                .field_type,
            "number"
        );
        assert_eq!(
            operation(&extracted, HttpMethod::Get, "/api/v1/users/:id")
                .source()
                .unwrap()
                .file,
            "child.cjs"
        );
    }

    /// Comprueba que los plugins tipados se montan una sola vez con el prefijo declarado.
    #[test]
    fn mounts_typed_plugins_without_standalone_duplicates() {
        let app = r#"import users, { audit } from './plugins';
const app: FastifyInstance = fastify();
app.register(users, { prefix: '/users' });
app.register(audit, { prefix: '/audit' });"#;
        let plugins = r#"import type { FastifyInstance as Instance, FastifyPluginAsync } from 'fastify';
export default async function users(app: Instance<RawServer>) {
    app.get('/list', handler);
}
export const audit: FastifyPluginAsync = async app => app.get('/events', handler);"#;
        let extracted = snapshot(
            &[("app.ts", app), ("plugins.ts", plugins)],
            &[],
            Some("/api"),
        );
        assert!(extracted.routes.unresolved_mounts.is_empty());
        let mut paths: Vec<_> = extracted
            .routes
            .routes
            .iter()
            .map(|route| route.endpoint.normalized_path.as_str())
            .collect();
        paths.sort_unstable();
        assert_eq!(paths, ["/api/audit/events", "/api/users/list"]);
        assert_eq!(extracted.contract.endpoints.len(), 2);
    }

    /// Comprueba que las llamadas directas heredan el prefijo de la instancia que reciben.
    #[test]
    fn binds_direct_helpers_to_the_callers_instance() {
        let app = r#"import { registerUserRoutes, registerStatus } from './helpers';
const app = fastify();
app.register(scoped => {
    registerUserRoutes(scoped);
    registerStatus(handler, scoped.withTypeProvider<Provider>());
}, { prefix: '/v1' });"#;
        let helpers = r#"export function registerUserRoutes(fastify: FastifyInstance) {
    const app: FastifyInstance = fastify;
    app.get('/users', handler);
}
export const registerStatus = (handler, app: FastifyInstance) => app.get('/status', handler);"#;
        let extracted = snapshot(&[("app.ts", app), ("helpers.ts", helpers)], &[], None);
        assert!(extracted.routes.unresolved_mounts.is_empty());
        let paths: Vec<_> = extracted
            .routes
            .routes
            .iter()
            .map(|route| route.endpoint.normalized_path.as_str())
            .collect();
        assert_eq!(paths, ["/v1/users", "/v1/status"]);
    }

    /// Verifica el comportamiento del grafo para plugins sin montar y para instancias externas.
    #[test]
    fn reports_unmounted_typed_receivers_with_an_app_or_an_explicit_file_list() {
        let plugins = r#"export default async function users(app: FastifyInstance) {
    app.get('/users', handler);
}
export const audit: FastifyPluginAsync = async app => app.get('/audit', handler);
export const health: FastifyPluginCallback = (app, _, done) => { app.get('/health', handler); done(); };
export const search: FastifyPluginAsyncTypebox = async app => app.get('/search', handler);
export const tag: FastifyPluginCallbackTypebox = (app, _, done) => { app.get('/tag', handler); done(); };
declare const other: FastifyInstance;
other.get('/other', handler);"#;
        let standalone = snapshot(&[("plugins.ts", plugins)], &[], Some("/api"));
        assert!(standalone.routes.unresolved_mounts.is_empty());
        assert_eq!(standalone.routes.routes.len(), 6);
        operation(&standalone, HttpMethod::Get, "/api/users");

        for extracted in [
            snapshot(&[("plugins.ts", plugins)], &["plugins.ts"], None),
            snapshot(
                &[
                    ("app.ts", "const app = fastify();"),
                    ("plugins.ts", plugins),
                ],
                &[],
                None,
            ),
        ] {
            assert!(extracted.routes.routes.is_empty());
            assert_eq!(
                extracted.routes.unresolved_mounts["plugins.ts"],
                BTreeSet::from([2, 4, 5, 6, 7, 9])
            );
        }
    }

    /// Conserva el montaje estático cuando el mismo plugin también tiene un prefijo dinámico.
    #[test]
    fn keeps_only_resolved_mounts_of_a_typed_plugin() {
        let source = r#"export const users: FastifyPluginAsync = async app => {
    app.register(routes, { prefix: process.env.PREFIX });
};
const routes: FastifyPluginAsync = async app => app.get('/users', handler);"#;
        let dynamic = snapshot(&[("plugins.ts", source)], &[], None);
        assert!(dynamic.routes.routes.is_empty());
        assert_eq!(
            dynamic.routes.unresolved_mounts["plugins.ts"],
            BTreeSet::from([2])
        );

        let source = source.replace(
            "    app.register(routes, { prefix: process.env.PREFIX });",
            "    app.register(routes, { prefix: process.env.PREFIX });\n    app.register(routes, { prefix: '/v1' });",
        );
        let mixed = snapshot(&[("plugins.ts", &source)], &[], None);
        assert_eq!(mixed.routes.routes.len(), 1);
        assert_eq!(mixed.routes.routes[0].endpoint.normalized_path, "/v1/users");
        assert_eq!(
            mixed.routes.unresolved_mounts["plugins.ts"],
            BTreeSet::from([2])
        );
    }

    /// Verifies unresolved mounts keep their declaration lines and never invent a prefix.
    #[test]
    fn diagnoses_dynamic_missing_and_cyclic_mounts() {
        let extracted = snapshot(
            &[(
                "app.ts",
                r#"const app = fastify();
app.register((scoped) => scoped.get('/hidden', handler), { prefix: process.env.PREFIX });
app.register(missingPlugin, { prefix: '/missing' });
app.register(first, { prefix: '/nested' });
function first(app) { app.register(second, { prefix: '/a' }); }
function second(app) { app.register(first, { prefix: '/b' }); }
app.get('/known', handler);"#,
            )],
            &[],
            None,
        );
        assert_eq!(extracted.routes.routes.len(), 1);
        assert_eq!(
            extracted.routes.routes[0].endpoint.normalized_path,
            "/known"
        );
        let lines = &extracted.routes.unresolved_mounts["app.ts"];
        assert!(lines.contains(&2));
        assert!(lines.contains(&3));
        assert!(lines.contains(&5) || lines.contains(&6));
        assert!(extracted.schema_diagnostics.is_empty());
    }

    /// Verifies configured route scope and module parse failures are separate.
    #[test]
    fn reports_excluded_plugin_routes_and_parse_errors() {
        let app = "const app = require('fastify')(); app.register(require('./plugin'));";
        let plugin = "module.exports = (app) => app.get('/in-plugin', handler);";
        let extracted = snapshot(
            &[("app.cjs", app), ("plugin.js", plugin)],
            &["app.cjs"],
            None,
        );
        assert!(extracted.routes.routes.is_empty());
        assert_eq!(
            extracted.routes.unresolved_mounts["app.cjs"],
            BTreeSet::from([1])
        );
        let sources = BTreeMap::from([
            ("broken.ts".into(), "const = ;".into()),
            ("app.cjs".into(), app.into()),
        ]);
        let resolver = ModuleResolver::from_git_snapshot(
            &sources.keys().cloned().collect::<Vec<_>>(),
            &BTreeMap::new(),
        );
        let (extracted, parse_errors) =
            extract_fastify_snapshot("api", &sources, &resolver, None, &BTreeSet::new());
        assert!(!parse_errors["broken.ts"].is_empty());
        assert_eq!(
            extracted.routes.unresolved_mounts["app.cjs"],
            BTreeSet::from([1])
        );
    }

    /// Checks TypeBox reference provenance and directional schema changes across snapshots.
    #[test]
    fn diffs_typebox_objects_with_imported_schemas_and_exact_sources() {
        let app = r#"import { Type as T } from '@sinclair/typebox';
import { Body, Query, Reply } from './schemas';
const server = fastify().withTypeProvider<TypeBoxTypeProvider>();
server.post('/users/:id', { schema: {
    body: Body,
    querystring: Query,
    headers: T.Object({ token: T.Optional(T.String()) }),
    params: T.Object({ id: T.Optional(T.Integer()) }),
    response: { 200: T.Ref(Reply), '201': T.Array(Reply), '2xx': T.Null(), 400: makeError() },
} }, handler);"#;
        let base_schemas = r#"import { Type } from '@sinclair/typebox';
export const Body = Type.Object({ id: Type.Integer() });
export const Query = Type.Object({ page: Type.Optional(Type.Integer()) });
export const Reply = Type.Object({
    display: Type.String(),
    count: Type.Number(),
    name: Type.String(),
});"#;
        let head_schemas = r#"import { Type } from '@sinclair/typebox';
export const Body = Type.Object({ id: Type.Integer(), enabled: Type.Boolean() });
export const Query = Type.Object({ page: Type.Integer() });
export const Reply = Type.Object({
    count: Type.Boolean(),
    name: Type.Optional(Type.String()),
});"#;
        let base = snapshot(&[("app.ts", app), ("schemas.ts", base_schemas)], &[], None);
        let head = snapshot(&[("app.ts", app), ("schemas.ts", head_schemas)], &[], None);
        let endpoint = operation(&base, HttpMethod::Post, "/users/:id");
        assert!(!endpoint.is_incomplete(), "{:?}", base.schema_diagnostics);
        assert_eq!(endpoint.request_fields["id"].field_type, "integer");
        assert!(!endpoint.parameters[&("header".into(), "token".into())].required);
        assert!(endpoint.parameters[&("path".into(), "id".into())].required);
        assert_eq!(endpoint.response_bodies["201"].field_type, "array");
        assert_eq!(endpoint.responses["201"]["[].name"].field_type, "string");
        assert_eq!(endpoint.response_bodies["2xx"].field_type, "null");
        assert!(!endpoint.responses.contains_key("400"));

        let changes = diff_contracts(&base.contract, &head.contract);
        assert_eq!(changes.len(), 8, "{changes:?}");
        let removed = changes.iter().find(|change| matches!(change, ContractChange::ResponseFieldRemoved { status_code, field_path, .. } if status_code == "200" && field_path == "display")).unwrap();
        let source = base.contract.source_for_change(removed).unwrap();
        assert_eq!(source.file, "schemas.ts");
        assert!(source.pointer.is_empty());
        assert_eq!(
            source.span,
            Some(SourceSpan {
                line: 5,
                column: 5,
                end_line: 5,
                end_column: 27
            })
        );
        let type_change = changes.iter().find(|change| matches!(change, ContractChange::ResponseFieldTypeChanged { status_code, field_path, .. } if status_code == "200" && field_path == "count")).unwrap();
        assert_eq!(
            head.contract.source_for_change(type_change).unwrap().span,
            Some(SourceSpan {
                line: 5,
                column: 12,
                end_line: 5,
                end_column: 26
            })
        );
        let optional = changes.iter().find(|change| matches!(change, ContractChange::ResponseFieldMadeOptional { status_code, field_path, .. } if status_code == "200" && field_path == "name")).unwrap();
        assert_eq!(
            head.contract.source_for_change(optional).unwrap().span,
            Some(SourceSpan {
                line: 6,
                column: 11,
                end_line: 6,
                end_column: 39
            })
        );
        assert!(changes.iter().any(|change| matches!(change, ContractChange::RequestFieldAddedRequired { field_path, .. } if field_path == "enabled")));
        let parameter = changes.iter().find(|change| matches!(change, ContractChange::RequiredParameterAdded { location, name, .. } if location == "query" && name == "page")).unwrap();
        assert_eq!(
            head.contract.source_for_change(parameter).unwrap().span,
            Some(SourceSpan {
                line: 3,
                column: 36,
                end_line: 3,
                end_column: 56
            })
        );
    }

    /// Checks TypeBox mapped types, nested intersections and conditional union members.
    #[test]
    fn evaluates_typebox_composition_and_mapped_types() {
        let extracted = snapshot(
            &[(
                "app.ts",
                r#"
const { Type } = require('@sinclair/typebox');
const base = Type.Object({ one: Type.Literal(1), two: Type.Boolean(), three: Type.Optional(Type.Null()) });
const keys = Type.Union([Type.Literal('one'), Type.Literal('three')]);
const selected = Type.Required(Type.Pick(base, keys));
const remainder = Type.Partial(Type.Omit(base, ['one', 'three']));
const combined = Type.Composite([selected, remainder]);
const both = Type.Intersect([combined, Type.Object({ one: Type.Number(), list: Type.Array(base) })]);
const variant = Type.Union([both, Type.Object({ variant: Type.String() })]);
const app = fastify();
app.get('/test', { schema: { response: {
    200: both, 201: variant, 202: Type.Nullable(Type.Union([Type.Integer(), Type.Number()])),
} } }, handler);
"#,
            )],
            &[],
            None,
        );
        let contract = operation(&extracted, HttpMethod::Get, "/test");
        assert!(
            !contract.is_incomplete(),
            "{:?}",
            extracted.schema_diagnostics
        );
        assert!(contract.responses["200"]["three"].required);
        assert!(!contract.responses["200"]["two"].required);
        assert_eq!(contract.responses["200"]["one"].field_type, "integer");
        assert_eq!(contract.responses["200"]["list[].three"].field_type, "null");
        assert!(contract.responses["201"]["list[].three"].conditional);
        assert!(contract.responses["201"]["variant"].conditional);
        assert_eq!(contract.response_bodies["202"].field_type, "null | number");
    }

    /// Verifies Zod chains, masks, requiredness and response defaults after parsing.
    #[test]
    fn evaluates_zod_modifiers_and_default_direction() {
        let app = r#"
import * as z from 'zod';
const app = fastify().withTypeProvider<ZodTypeProvider>();
const raw = z.object({
    id: z.number().int(),
    note: z.string().optional(),
    maybe: z.string().nullable(),
    mode: z.enum(['a', 'b']).default('a'),
    state: z.literal(null).nullish(),
});
const common = raw.extend({ list: z.array(z.boolean()), removed: z.string() }).omit({ removed: true });
const reduced = common.pick({ id: true, note: true }).partial({ id: true }).required({ note: true });
const paired = z.intersection(reduced, z.object({ count: z.number() }));
const merged = paired.merge(z.object({ tags: z.union([z.string(), z.null()]).array() }));
app.post('/zod', { schema: { body: common, query: reduced, response: { 200: common, 201: merged } } }, handler);
"#;
        let extracted = snapshot(&[("app.ts", app)], &[], None);
        let endpoint = operation(&extracted, HttpMethod::Post, "/zod");
        assert!(
            !endpoint.is_incomplete(),
            "{:?}",
            extracted.schema_diagnostics
        );
        assert_eq!(endpoint.request_fields["id"].field_type, "integer");
        assert_eq!(endpoint.request_fields["maybe"].field_type, "null | string");
        assert!(endpoint.request_fields["maybe"].required);
        assert!(!endpoint.request_fields["note"].required);
        assert!(!endpoint.request_fields["state"].required);
        assert!(!endpoint.request_fields["mode"].required);
        assert!(endpoint.responses["200"]["mode"].required);
        assert_eq!(endpoint.responses["201"]["tags"].field_type, "array");
        assert!(!endpoint.parameters[&("query".into(), "id".into())].required);
        assert!(endpoint.parameters[&("query".into(), "note".into())].required);
        assert!(!endpoint.responses["200"].contains_key("removed"));

        let head = app
            .replace("z.number().int()", "z.string()")
            .replace("z.string().nullable()", "z.string().nullish()");
        let head = snapshot(&[("app.ts", &head)], &[], None);
        let changes = diff_contracts(&extracted.contract, &head.contract);
        assert!(changes.iter().any(|change| matches!(change, ContractChange::RequestFieldTypeChanged { field_path, .. } if field_path == "id")));
        assert!(changes.iter().any(|change| matches!(change, ContractChange::ResponseFieldMadeOptional { field_path, .. } if field_path == "maybe")));
    }

    /// Comprueba que las validaciones conservan los tipos y las transformaciones quedan incompletas.
    #[test]
    fn preserves_zod_types_through_validation_and_metadata_chains() {
        let app = r#"import { z } from 'zod';
const app = fastify();
app.post('/users', { schema: { body: z.object({
    email: z.string().email().trim().min(3).describe("User email"),
    age: z.number().int().min(0).max(150),
}).strict().refine(isValid) } }, handler);"#;
        let extracted = snapshot(&[("app.ts", app)], &[], None);
        let endpoint = operation(&extracted, HttpMethod::Post, "/users");
        assert!(!endpoint.is_incomplete());
        assert!(extracted.schema_diagnostics.is_empty());
        assert_eq!(endpoint.request_fields["email"].field_type, "string");
        assert_eq!(endpoint.request_fields["age"].field_type, "integer");

        for modifier in [".transform(Number)", ".pipe(z.number())"] {
            let app = app.replace(".describe(\"User email\")", modifier);
            let extracted = snapshot(&[("app.ts", &app)], &[], None);
            assert!(operation(&extracted, HttpMethod::Post, "/users").is_incomplete());
            assert_eq!(extracted.schema_diagnostics.len(), 1);
        }
    }

    /// Checks required arrays, tuple-free items, and JSON Schema branch composition.
    #[test]
    fn diffs_json_schema_literals_with_compositions_and_arrays() {
        let app = r#"
const item = { type: 'object', allOf: [
    { properties: { name: { type: 'string', nullable: true }, code: { type: ['number', 'integer'] } } },
    { required: ['name', 'code'] }
] };
const app = fastify();
app.get('/json', { schema: { response: { 200: { type: 'array', items: item }, 201: {
    anyOf: [{ properties: { left: { type: 'string' } }, required: ['left'] },
            { properties: { right: { type: 'boolean' } }, required: ['right'] }],
    oneOf: [{ properties: { mixed: { type: 'integer' } }, required: ['mixed'] },
            { properties: { mixed: { type: 'number' } }, required: ['mixed'] }],
} } } }, handler);
"#;
        let base = snapshot(&[("app.ts", app)], &[], None);
        let endpoint = operation(&base, HttpMethod::Get, "/json");
        assert!(!endpoint.is_incomplete(), "{:?}", base.schema_diagnostics);
        assert_eq!(
            endpoint.responses["200"]["[].name"].field_type,
            "null | string"
        );
        assert_eq!(endpoint.responses["200"]["[].code"].field_type, "number");
        assert!(endpoint.responses["200"]["[].name"].required);
        assert!(endpoint.responses["201"]["left"].conditional);
        assert!(endpoint.responses["201"]["right"].conditional);
        assert!(endpoint.responses["201"]["mixed"].required);
        assert_eq!(endpoint.responses["201"]["mixed"].field_type, "number");
        let head = app
            .replace("'name', 'code'", "'code'")
            .replace("'number', 'integer'", "'string'");
        let head = snapshot(&[("app.ts", &head)], &[], None);
        let changes = diff_contracts(&base.contract, &head.contract);
        assert_eq!(changes.len(), 2, "{changes:?}");
        assert!(changes.iter().any(|change| matches!(change, ContractChange::ResponseFieldTypeChanged { field_path, .. } if field_path == "[].code")));
        assert!(changes.iter().any(|change| matches!(change, ContractChange::ResponseFieldMadeOptional { field_path, .. } if field_path == "[].name")));
    }

    /// Keeps endpoint removal detection active when some schema expressions are dynamic.
    #[test]
    fn marks_only_the_dynamic_endpoint_incomplete() {
        let base = r#"
const app = fastify();
app.get('/dynamic', { schema: { response: { 200: Type.Object({ important: Type.String() }) } } }, handler);
app.get('/removed', { schema: { response: { 200: Type.Object({ item: Type.String() }) } } }, handler);
app.get('/stable', handler);"#;
        let head = r#"
const app = fastify();
app.get('/dynamic', { schema: { body: Type.Integer(), response: { 200: fromRuntime() } } }, handler);
app.get('/stable', handler);"#;
        let base = snapshot(&[("app.ts", base)], &[], None);
        let head = snapshot(&[("app.ts", head)], &[], None);
        let operation_dynamic = operation(&head, HttpMethod::Get, "/dynamic");
        assert!(operation_dynamic.is_incomplete());
        assert!(operation_dynamic.request_body.is_some());
        assert!(!operation(&head, HttpMethod::Get, "/stable").is_incomplete());
        assert!(head.routes.unresolved_mounts.is_empty());
        assert_eq!(head.schema_diagnostics.len(), 1);
        assert_eq!(
            head.schema_diagnostics[0].1,
            ExtractionFailure::RouteDeclarationUnresolved
        );
        let changes = diff_contracts(&base.contract, &head.contract);
        assert_eq!(changes.len(), 1);
        assert!(
            matches!(&changes[0], ContractChange::EndpointRemoved { endpoint } if endpoint.normalized_path == "/removed")
        );
    }

    /// Uses a mounted literal URL to suppress removals only for an unresolved method list.
    #[test]
    fn preserves_known_methods_and_marks_only_the_unresolved_path() {
        let app = |methods: &str, removed: &str| {
            format!(
                r#"
const app = fastify();
app.register((scope) => {{
    scope.route({{ method: {methods}, url: '/users/:user', handler }});
    {removed}
}}, {{ prefix: '/v1' }});
"#
            )
        };
        let base = app("['GET', 'POST']", "scope.get('/deleted', handler);");
        let head = app("['GET', runtimeMethod]", "");
        let base = snapshot(&[("app.ts", &base)], &[], None);
        let head = snapshot(&[("app.ts", &head)], &[], None);
        assert_eq!(head.routes.routes.len(), 1);
        assert_eq!(head.routes.routes[0].endpoint.method, HttpMethod::Get);
        assert_eq!(head.routes.unresolved_mounts["app.ts"], BTreeSet::from([4]));
        let changes = diff_contracts(&base.contract, &head.contract);
        assert!(
            matches!(changes.as_slice(), [ContractChange::EndpointRemoved { endpoint }] if endpoint.normalized_path == "/v1/deleted")
        );
    }

    /// Rejects cycles and excessive alias indirection while handling shadowed schema constants.
    #[test]
    fn bounds_schema_resolution_and_preserves_lexical_bindings() {
        let mut app = String::from(
            "const app = fastify(); const loopA = loopB; const loopB = loopA; const Body = Type.String();",
        );
        for depth in 0..MAX_SCHEMA_DEPTH {
            let next = depth + 1;
            app.push_str(&format!("const level{depth} = level{next};"));
        }
        app.push_str(&format!("const level{MAX_SCHEMA_DEPTH} = Type.Null();"));
        app.push_str(
            r#"
app.post('/cycle', { schema: { body: loopA } }, handler);
app.post('/depth', { schema: { body: level0 } }, handler);
app.post('/outer', { schema: { body: Body } }, handler);
app.register((scoped) => {
    const Body = Type.Integer();
    scoped.post('/inner', { schema: { body: Body } }, handler);
});
"#,
        );
        let extracted = snapshot(&[("app.ts", &app)], &[], None);
        assert_eq!(extracted.schema_diagnostics.len(), 2);
        for path in ["/cycle", "/depth"] {
            assert!(operation(&extracted, HttpMethod::Post, path).is_incomplete());
        }
        for (path, label) in [("/outer", "string"), ("/inner", "integer")] {
            assert_eq!(
                operation(&extracted, HttpMethod::Post, path)
                    .request_body
                    .as_ref()
                    .unwrap()
                    .field_type,
                label
            );
        }
    }
}
