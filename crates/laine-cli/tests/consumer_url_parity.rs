use std::collections::BTreeMap;

use laine_core::config::{CustomClientConfig, ServiceConfig};
use laine_core::model::HttpMethod;
use laine_core::php_consumer::{PhpConfigMap, PhpExtractContext, extract_php_file};
use laine_py::{PyExtractContext, extract_python_file};
use laine_ts::{ExtractContext, extract_file_with_context};

// All three extractors ignore absolute URLs outside the configured service bases.
#[test]
fn consumers_ignore_unmatched_static_external_urls() {
    let services = [ServiceConfig {
        subdir: None,
        include: Vec::new(),
        name: "internal".into(),
        path: "internal".into(),
        openapi: None,
        routes: None,
        base_urls: vec!["https://internal.example.test".into()],
    }];
    let env = BTreeMap::new();
    let ts = extract_file_with_context(
        "consumer.ts",
        "fetch('https://external.example.test/status');",
        ExtractContext {
            services: &services,
            clients: &[],
            env: &env,
        },
    )
    .unwrap();
    let py = extract_python_file(
        "consumer.py",
        "import httpx\nhttpx.get('https://external.example.test/status')\n",
        PyExtractContext {
            services: &services,
            clients: &[],
            env: &env,
        },
    );
    let php = extract_php_file(
        "consumer.php",
        "<?php Http::get('https://external.example.test/status');",
        PhpExtractContext {
            services: &services,
            clients: &[],
            env: &env,
            config_values: &PhpConfigMap::new(),
        },
    );
    assert_eq!(
        [
            (ts.calls.len(), ts.unresolved_calls.len()),
            (py.calls.len(), py.unresolved_calls.len()),
            (php.calls.len(), php.unresolved_calls.len()),
        ],
        [(0, 0); 3]
    );
}

// Check that TypeScript, Python, and PHP choose the same targets for env bases and custom wrappers.
#[test]
fn consumers_resolve_urls_and_report_ambiguity_identically() {
    let mut services = [
        ("zeta", "https://example.test/v2/"),
        ("root", "https://example.test"),
        ("mounted", "https://user:example@example.test/v1/?base=1"),
        ("alpha", "https://example.test/v2"),
    ]
    .map(|(name, base)| ServiceConfig {
        subdir: None,
        include: Vec::new(),
        name: name.into(),
        path: name.into(),
        openapi: None,
        routes: None,
        base_urls: vec![base.into()],
    });
    let clients = [CustomClientConfig {
        consumer_service: None,
        callee: "apiClient".into(),
        target_service: "root".into(),
        path_prefix: Some("/proxy//".into()),
    }];
    let env = BTreeMap::from([(
        "API_BASE".into(),
        " https://user:example@example.test/v1//?base=1#frag ".into(),
    )]);
    let ts = r#"
const client = axios.create({ baseURL: process.env.API_BASE });
client.get(' /orders//items/?limit=1#frag ');
fetch('https://user:example@example.test/v1/hello@world?limit=1#frag');
apiClient.get(' orders//items?limit=1#frag ');
apiClient.get('https://example.test/v1/override');
client.get('https://example.test/v2/tied');
"#;
    let py = r#"
import httpx
import os
client = httpx.Client(base_url=os.getenv("API_BASE"))
client.get(" /orders//items/?limit=1#frag ")
httpx.get("https://user:example@example.test/v1/hello@world?limit=1#frag")
apiClient.get(" orders//items?limit=1#frag ")
apiClient.get("https://example.test/v1/override")
client.get("https://example.test/v2/tied")
"#;
    let php = r#"<?php
$client = Http::baseUrl(env('API_BASE'));
$client->get(' /orders//items/?limit=1#frag ');
Http::get('https://user:example@example.test/v1/hello@world?limit=1#frag');
$apiClient->get(' orders//items?limit=1#frag ');
$apiClient->get('https://example.test/v1/override');
$client->get('https://example.test/v2/tied');
"#;
    let expected = [
        ("mounted", HttpMethod::Get, "/orders/items"),
        ("mounted", HttpMethod::Get, "/hello@world"),
        ("root", HttpMethod::Get, "/proxy/orders/items"),
        ("mounted", HttpMethod::Get, "/override"),
    ];
    let expected_reason = ["ambiguous service base URL (candidates: alpha, zeta)"];

    for _ in 0..2 {
        let ts = extract_file_with_context(
            "consumer.ts",
            ts,
            ExtractContext {
                services: &services,
                clients: &clients,
                env: &env,
            },
        )
        .unwrap();
        let py = extract_python_file(
            "consumer.py",
            py,
            PyExtractContext {
                services: &services,
                clients: &clients,
                env: &env,
            },
        );
        let php = extract_php_file(
            "consumer.php",
            php,
            PhpExtractContext {
                services: &services,
                clients: &clients,
                env: &env,
                config_values: &PhpConfigMap::new(),
            },
        );
        let ts_calls: Vec<_> = ts
            .calls
            .iter()
            .map(|call| {
                (
                    call.service.as_str(),
                    call.method,
                    call.normalized_path.as_str(),
                )
            })
            .collect();
        let py_calls: Vec<_> = py
            .calls
            .iter()
            .map(|call| {
                (
                    call.service.as_str(),
                    call.method,
                    call.normalized_path.as_str(),
                )
            })
            .collect();
        assert_eq!(ts_calls, expected);
        assert_eq!(py_calls, expected);
        let php_calls: Vec<_> = php
            .calls
            .iter()
            .map(|call| {
                (
                    call.service.as_str(),
                    call.method,
                    call.normalized_path.as_str(),
                )
            })
            .collect();
        assert_eq!(php_calls, expected);
        let ts_reasons: Vec<_> = ts
            .unresolved_calls
            .iter()
            .map(|call| &call.reason)
            .collect();
        let py_reasons: Vec<_> = py
            .unresolved_calls
            .iter()
            .map(|call| &call.reason)
            .collect();
        assert_eq!(ts_reasons, expected_reason);
        assert_eq!(py_reasons, expected_reason);
        let php_reasons: Vec<_> = php
            .unresolved_calls
            .iter()
            .map(|call| &call.reason)
            .collect();
        assert_eq!(php_reasons, expected_reason);
        services.reverse();
    }
}
