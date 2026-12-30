use reqwest::Client;
use serde_json::{Value, json};
use std::{
    net::TcpListener,
    process::{Child, Command, Stdio},
    time::Duration,
};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

struct McpProcess(Child);

type HeaderCase<'a> = (&'a str, &'a [(&'a str, &'a str)], Option<&'a str>, bool);

impl Drop for McpProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn start_mcp(api_url: &str, fallback_key: Option<&str>) -> (McpProcess, String) {
    start_mcp_with_hosts(api_url, fallback_key, None).await
}

async fn start_mcp_with_hosts(
    api_url: &str,
    fallback_key: Option<&str>,
    allowed_hosts: Option<&str>,
) -> (McpProcess, String) {
    let mut env = vec![("LAGO_API_URL", api_url)];
    env.extend(fallback_key.map(|key| ("LAGO_API_KEY", key)));
    env.extend(allowed_hosts.map(|hosts| ("MCP_ALLOWED_HOSTS", hosts)));
    spawn_mcp(&env).await
}

async fn spawn_mcp(env: &[(&str, &str)]) -> (McpProcess, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut command = Command::new(env!("CARGO_BIN_EXE_lago-mcp-server"));
    command
        .args(["sse", "--host", "127.0.0.1", "--port", &port.to_string()])
        .env_remove("LAGO_API_URL")
        .env_remove("LAGO_API_KEY")
        .env_remove("LAGO_REGION")
        .env_remove("MCP_ALLOWED_HOSTS")
        .envs(env.iter().copied())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut process = McpProcess(command.spawn().unwrap());
    let url = format!("http://127.0.0.1:{port}");
    let client = Client::new();
    for _ in 0..100 {
        assert!(
            process.0.try_wait().unwrap().is_none(),
            "MCP exited during startup"
        );
        if client.get(format!("{url}/health")).send().await.is_ok() {
            return (process, format!("{url}/mcp"));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("MCP did not become ready");
}

async fn post_tool(url: &str, tool: &str, headers: &[(&str, &str)]) -> reqwest::Response {
    post_mcp(
        url,
        json!({"jsonrpc":"2.0", "id":1, "method":"tools/call",
            "params":{"name":tool,"arguments":{}}}),
        headers,
    )
    .await
}

async fn post_mcp(url: &str, body: Value, headers: &[(&str, &str)]) -> reqwest::Response {
    let mut request = Client::new()
        .post(url)
        .timeout(Duration::from_secs(10))
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2025-03-26")
        .json(&body);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.send().await.unwrap()
}

async fn call_tool(url: &str, tool: &str, headers: &[(&str, &str)]) -> Value {
    mcp_result(post_tool(url, tool, headers).await).await
}

async fn mcp_result(response: reqwest::Response) -> Value {
    let body = response.error_for_status().unwrap().text().await.unwrap();
    let message: Value = serde_json::from_str(&body).unwrap_or_else(|_| {
        serde_json::from_str(
            body.lines()
                .find_map(|line| line.strip_prefix("data: "))
                .unwrap(),
        )
        .unwrap()
    });
    assert!(message.get("error").is_none(), "{message}");
    message["result"].clone()
}

#[tokio::test]
async fn writes_are_not_replayed_after_disconnect() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let api = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_url = format!("http://{}/api/v1", api.local_addr().unwrap());
    let (_process, url) = start_mcp(&api_url, None).await;
    let headers = &[("x-api-key", "test-key")];
    for (tool, path, lookup, args) in [
        (
            "create_invoice",
            "invoices",
            "list_customer_invoices",
            json!({
                "external_customer_id": "customer", "currency": "USD",
                "fees": [{"add_on_code": "setup", "units": 1}]
            }),
        ),
        (
            "create_payment",
            "payments",
            "list_customer_payments",
            json!({
                "invoice_id": "00000000-0000-0000-0000-000000000001",
                "amount_cents": 500, "reference": "test-payment"
            }),
        ),
        (
            "create_credit_note",
            "credit_notes",
            "list_credit_notes",
            json!({
                "invoice_id": "00000000-0000-0000-0000-000000000001",
                "reason": "other", "credit_amount_cents": 100, "refund_amount_cents": 0,
                "items": [{"fee_id": "00000000-0000-0000-0000-000000000002", "amount_cents": 100}]
            }),
        ),
        (
            "apply_coupon",
            "applied_coupons",
            "list_applied_coupons",
            json!({"external_customer_id": "customer", "coupon_code": "discount"}),
        ),
    ] {
        let body = json!({"jsonrpc":"2.0", "id":1, "method":"tools/call",
            "params":{"name":tool,"arguments":args}});
        // Keep accepting requests until the full MCP response stream ends.
        let call = async { mcp_result(post_mcp(&url, body, headers).await).await };
        tokio::pin!(call);
        let mut attempts = 0;
        let result = loop {
            tokio::select! {
                result = &mut call => break result,
                connection = api.accept() => {
                    let (stream, _) = connection.unwrap();
                    let mut line = String::new();
                    let mut reader = BufReader::new(stream);
                    reader.read_line(&mut line).await.unwrap();
                    assert!(line.starts_with(&format!("POST /api/v1/{path} ")), "{line}");
                    attempts += 1;
                    // Drop the connection after receiving the POST, without replying.
                }
            }
        };
        assert_eq!(result["isError"], true, "{tool}");
        assert_eq!(attempts, 1, "{tool}");
        let message = result["content"][0]["text"].as_str().unwrap();
        assert!(message.contains("outcome is unknown"), "{tool}: {message}");
        assert!(message.contains(lookup), "{tool}: {message}");
    }
}

async fn payment_error_message(status: u16, response_body: &str) -> String {
    let api = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/payments"))
        .respond_with(ResponseTemplate::new(status).set_body_string(response_body))
        .expect(1)
        .mount(&api)
        .await;
    let (_process, url) = start_mcp(&format!("{}/api/v1", api.uri()), None).await;
    let body = json!({"jsonrpc":"2.0", "id":1, "method":"tools/call",
    "params":{"name":"create_payment","arguments":{
        "invoice_id":"00000000-0000-0000-0000-000000000001",
        "amount_cents":500, "reference":"test-payment"
    }}});
    let result = mcp_result(post_mcp(&url, body, &[("x-api-key", "test-key")]).await).await;
    assert_eq!(result["isError"], true);
    result["content"][0]["text"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn unreadable_success_leaves_payment_outcome_unknown() {
    let message = payment_error_message(201, r#"{"payment":"#).await;
    assert!(message.contains("outcome is unknown"), "{message}");
    assert!(message.contains("list_customer_payments"), "{message}");
}

#[tokio::test]
async fn gateway_timeout_leaves_payment_outcome_unknown() {
    let message = payment_error_message(504, "Gateway Timeout").await;
    assert!(message.contains("outcome is unknown"), "{message}");
    assert!(message.contains("list_customer_payments"), "{message}");
}

#[tokio::test]
async fn api_rejections_keep_the_failure_message() {
    let message = payment_error_message(422, "invalid amount").await;
    assert!(
        message.starts_with("Failed to create payment:"),
        "{message}"
    );
    assert!(message.contains("invalid amount"), "{message}");
}

#[tokio::test]
async fn writes_advertise_non_idempotency() {
    let api = MockServer::start().await;
    let (_process, url) = start_mcp(&api.uri(), None).await;
    let body = json!({"jsonrpc":"2.0", "id":1, "method":"tools/list"});
    let result = mcp_result(post_mcp(&url, body, &[("x-api-key", "test-key")]).await).await;
    let tools = result["tools"].as_array().unwrap();
    for name in [
        "create_invoice",
        "create_payment",
        "create_credit_note",
        "apply_coupon",
    ] {
        let tool = tools.iter().find(|t| t["name"] == name).unwrap();
        assert_eq!(tool["annotations"]["idempotentHint"], false, "{name}");
    }
}

#[tokio::test]
async fn create_event_asks_for_a_transaction_id_that_survives_retries() {
    let api = MockServer::start().await;
    let (_process, url) = start_mcp(&api.uri(), None).await;
    let body = json!({"jsonrpc":"2.0", "id":1, "method":"tools/list"});
    let result = mcp_result(post_mcp(&url, body, &[("x-api-key", "test-key")]).await).await;
    let tools = result["tools"].as_array().unwrap();
    let schema = &tools.iter().find(|t| t["name"] == "create_event").unwrap()["inputSchema"];
    assert!(
        schema["required"]
            .as_array()
            .unwrap()
            .contains(&json!("transaction_id"))
    );
    let description = schema["properties"]["transaction_id"]["description"]
        .as_str()
        .unwrap()
        .to_lowercase();
    for rule in [
        "reuse the same value when retrying",
        "different value for each distinct event",
    ] {
        assert!(description.contains(rule), "{description}");
    }
}

#[tokio::test]
async fn api_key_headers_are_forwarded_upstream_with_precedence() {
    let api = MockServer::start().await;
    let api_url = format!("{}/api/v1", api.uri());
    let (_process, url) = start_mcp(&api_url, None).await;
    let (_fallback_process, fallback_url) = start_mcp(&api_url, Some("test-env-key")).await;

    // Exercise both shared configuration paths: SDK-backed customers and direct HTTP events.
    for (tool, resource) in [("list_customers", "customers"), ("list_events", "events")] {
        let cases: &[HeaderCase<'_>] = &[
            (
                &url,
                &[("x-lago-api-key", "test-legacy-key")],
                Some("test-legacy-key"),
                true,
            ),
            (
                &url,
                &[("x-api-key", "test-standard-key")],
                Some("test-standard-key"),
                true,
            ),
            (
                &url,
                &[("X-API-KEY", "test-standard-key")],
                Some("test-standard-key"),
                true,
            ),
            (
                &url,
                &[
                    ("x-lago-api-key", "test-legacy-key"),
                    ("x-api-key", "test-other-key"),
                ],
                Some("test-legacy-key"),
                true,
            ),
            (
                &url,
                &[("authorization", "Bearer test-bearer-key")],
                Some("test-bearer-key"),
                true,
            ),
            (
                &url,
                &[("Authorization", "bearer test-bearer-key")],
                Some("test-bearer-key"),
                true,
            ),
            (
                &url,
                &[
                    ("x-api-key", "test-standard-key"),
                    ("authorization", "Bearer test-bearer-key"),
                ],
                Some("test-standard-key"),
                true,
            ),
            (
                &url,
                &[
                    ("x-lago-api-key", "test-legacy-key"),
                    ("x-api-key", "test-standard-key"),
                    ("authorization", "Bearer test-bearer-key"),
                ],
                Some("test-legacy-key"),
                true,
            ),
            (
                &url,
                &[
                    ("x-api-key", ""),
                    ("authorization", "Bearer test-bearer-key"),
                ],
                Some("test-bearer-key"),
                true,
            ),
            (
                &url,
                &[("authorization", "Bearer invalid-key")],
                Some("invalid-key"),
                false,
            ),
            (
                &url,
                &[("x-api-key", "invalid-key")],
                Some("invalid-key"),
                false,
            ),
            (
                &url,
                &[("x-lago-api-key", "invalid-key")],
                Some("invalid-key"),
                false,
            ),
            (
                &url,
                &[
                    ("x-lago-api-key", "invalid-key"),
                    ("x-api-key", "test-standard-key"),
                ],
                Some("invalid-key"),
                false,
            ),
            (
                &fallback_url,
                &[("authorization", "Bearer test-bearer-key")],
                Some("test-bearer-key"),
                true,
            ),
            (
                &fallback_url,
                &[("x-api-key", "test-standard-key")],
                Some("test-standard-key"),
                true,
            ),
            (
                &fallback_url,
                &[("x-api-key", "invalid-key")],
                Some("invalid-key"),
                false,
            ),
        ];
        for (index, (endpoint, headers, expected_key, success)) in cases.iter().enumerate() {
            api.reset().await;
            if let Some(key) = expected_key {
                let response = if *success {
                    ResponseTemplate::new(200).set_body_json(json!({
                        resource: [], "meta": {"current_page":1,"total_pages":0,"total_count":0,"next_page":null,"prev_page":null}
                    }))
                } else {
                    ResponseTemplate::new(401)
                        .set_body_json(json!({"status":401,"error":"Unauthorized"}))
                };
                Mock::given(method("GET"))
                    .and(path(format!("/api/v1/{resource}")))
                    .and(header("Authorization", format!("Bearer {key}")))
                    .respond_with(response)
                    .expect(1)
                    .mount(&api)
                    .await;
            }
            let result = call_tool(endpoint, tool, headers).await;
            assert_eq!(
                result["isError"].as_bool().unwrap_or(false),
                !success,
                "{tool} case {index}: {result}"
            );
            let requests = api.received_requests().await.unwrap();
            assert_eq!(
                requests.len(),
                usize::from(expected_key.is_some()),
                "{tool} case {index}"
            );
            api.verify().await;
        }
    }
}

#[tokio::test]
async fn http_requests_without_an_api_key_are_rejected_with_401() {
    let api = MockServer::start().await;
    let api_url = format!("{}/api/v1", api.uri());
    let (_process, url) = start_mcp(&api_url, None).await;
    // The env key must never be used in HTTP mode, even when it is set.
    let (_fallback_process, fallback_url) = start_mcp(&api_url, Some("test-env-key")).await;

    let cases: &[&[(&str, &str)]] = &[
        &[],
        &[("x-api-key", "")],
        &[("x-lago-api-key", "  ")],
        &[("authorization", "Bearer ")],
        &[("authorization", "Basic dXNlcjpwYXNz")],
        &[("authorization", "test-bare-key")],
    ];
    for endpoint in [&url, &fallback_url] {
        for (index, headers) in cases.iter().enumerate() {
            let response = post_tool(endpoint, "list_customers", headers).await;
            assert_eq!(response.status(), 401, "case {index} on {endpoint}");
            assert_eq!(
                response.headers()["www-authenticate"],
                "Bearer",
                "case {index} on {endpoint}"
            );
        }
        let list = Client::new()
            .post(endpoint.as_str())
            .header("Accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc":"2.0", "id":1, "method":"tools/list"}))
            .send()
            .await
            .unwrap();
        assert_eq!(list.status(), 401, "tools/list on {endpoint}");
        let health = Client::new()
            .get(endpoint.replace("/mcp", "/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(health.status(), 200);
    }
    assert!(api.received_requests().await.unwrap().is_empty());
}

async fn mount_customers_ok(api: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/v1/customers"))
        .and(header("Authorization", "Bearer test-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "customers": [], "meta": {"current_page":1,"total_pages":0,"total_count":0,"next_page":null,"prev_page":null}
        })))
        .mount(api)
        .await;
}

#[tokio::test]
async fn host_and_origin_are_validated_when_allowed_hosts_is_set() {
    let api = MockServer::start().await;
    mount_customers_ok(&api).await;
    let api_url = format!("{}/api/v1", api.uri());
    let (_process, url) =
        start_mcp_with_hosts(&api_url, None, Some(" mcp.example.com , other.example.com")).await;

    let key = ("x-api-key", "test-key");
    let allowed: &[&[(&str, &str)]] = &[
        &[key, ("host", "mcp.example.com")],
        &[key, ("host", "other.example.com")],
        &[
            key,
            ("host", "mcp.example.com"),
            ("origin", "https://mcp.example.com"),
        ],
    ];
    for (index, headers) in allowed.iter().enumerate() {
        let response = post_tool(&url, "list_customers", headers).await;
        assert_eq!(response.status(), 200, "allowed case {index}");
    }

    let rejected: &[&[(&str, &str)]] = &[
        // Default Host sent by the client is 127.0.0.1:<port>, which is not listed.
        &[key],
        &[key, ("host", "evil.example.com")],
        &[
            key,
            ("host", "mcp.example.com"),
            ("origin", "https://evil.example.com"),
        ],
        &[
            key,
            ("host", "mcp.example.com"),
            ("origin", "http://mcp.example.com"),
        ],
    ];
    for (index, headers) in rejected.iter().enumerate() {
        let response = post_tool(&url, "list_customers", headers).await;
        assert_eq!(response.status(), 403, "rejected case {index}");
    }
}

#[tokio::test]
async fn host_and_origin_are_not_validated_when_allowed_hosts_is_unset() {
    let api = MockServer::start().await;
    mount_customers_ok(&api).await;
    let api_url = format!("{}/api/v1", api.uri());
    let (_process, url) = start_mcp(&api_url, None).await;

    let key = ("x-lago-api-key", "test-key");
    let cases: &[&[(&str, &str)]] = &[
        &[key],
        &[key, ("host", "evil.example.com")],
        &[key, ("origin", "https://evil.example.com")],
    ];
    for (index, headers) in cases.iter().enumerate() {
        let result = call_tool(&url, "list_customers", headers).await;
        assert!(
            !result["isError"].as_bool().unwrap_or(false),
            "case {index}: {result}"
        );
    }
}

#[tokio::test]
async fn header_key_is_used_when_lago_api_url_is_unset() {
    let api = MockServer::start().await;
    let api_url = format!("{}/api/v1", api.uri());
    // Region resolved from LAGO_REGION, with a server-side key that must not be used.
    let (_process, url) =
        spawn_mcp(&[("LAGO_REGION", &api_url), ("LAGO_API_KEY", "test-env-key")]).await;

    for (tool, resource) in [("list_customers", "customers"), ("list_events", "events")] {
        api.reset().await;
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/{resource}")))
            .and(header("Authorization", "Bearer test-standard-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                resource: [], "meta": {"current_page":1,"total_pages":0,"total_count":0,"next_page":null,"prev_page":null}
            })))
            .expect(1)
            .mount(&api)
            .await;
        let result = call_tool(&url, tool, &[("x-api-key", "test-standard-key")]).await;
        assert!(
            !result["isError"].as_bool().unwrap_or(false),
            "{tool}: {result}"
        );
        api.verify().await;
    }
}

fn customer_linked_to(provider: &str) -> Value {
    json!({
        "lago_id": "1a901a90-1a90-1a90-1a90-1a901a901a90",
        "external_id": format!("customer-{provider}"),
        "billing_entity_code": "default",
        "account_type": "customer",
        "applicable_timezone": "UTC",
        "created_at": "2026-12-15T14:14:10Z",
        "updated_at": "2026-12-15T14:14:10Z",
        "finalize_zero_amount_invoice": "inherit",
        "skip_invoice_custom_sections": false,
        "billing_configuration": {},
        "shipping_address": {},
        "metadata": [],
        "integration_customers": [{
            "lago_id": "2b902b90-2b90-2b90-2b90-2b902b902b90",
            "type": provider,
            "integration_code": "my_integration",
            "external_customer_id": "external-1",
            "sync_with_provider": true
        }]
    })
}

#[tokio::test]
async fn customers_linked_to_any_integration_are_listed() {
    // "new_provider" stands for a type added to the API after the locked lago-types.
    let providers = [
        "netsuite",
        "anrok",
        "avalara",
        "xero",
        "hubspot",
        "salesforce",
        "quickbooks",
        "new_provider",
    ];
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/customers"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "customers": providers.map(customer_linked_to),
            "meta": {"current_page":1,"total_pages":1,"total_count":8,"next_page":null,"prev_page":null}
        })))
        .mount(&api)
        .await;
    let (_process, url) = start_mcp(&format!("{}/api/v1", api.uri()), None).await;

    let result = call_tool(&url, "list_customers", &[("x-api-key", "test-key")]).await;

    assert!(!result["isError"].as_bool().unwrap_or(false), "{result}");
    let body: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    let listed: Vec<&str> = body["customers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|customer| {
            customer["integration_customers"][0]["integration_type"]
                .as_str()
                .unwrap()
        })
        .collect();
    assert_eq!(listed, providers);
}
