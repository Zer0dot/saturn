use super::*;
use saturn::mcp::remote::spec_from_row;
use saturn::tools::ToolResult;
use wiremock::matchers::basic_auth;

async fn workspace_read(scope: &'static str, tool: &'static str, args: Value, data: Value) {
    let mcp = MockServer::start().await;
    let issuer = MockServer::start().await;
    let token = MockServer::start().await;
    let server = format!("{}/mcp/v1self", mcp.uri());
    Mock::given(path("/.well-known/oauth-protected-resource/mcp/v1self"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resource": server, "authorization_servers": [format!("{}/", issuer.uri())],
            "bearer_methods_supported": ["header"], "scopes_supported": [scope, "other"]
        })))
        .mount(&mcp)
        .await;
    Mock::given(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": issuer.uri(),
            "authorization_endpoint": format!("{}/o/oauth2/v2/auth", issuer.uri()),
            "token_endpoint": format!("{}/token", token.uri()),
            "authorization_response_iss_parameter_supported": true,
            "response_types_supported": ["code"],
            "token_endpoint_auth_methods_supported": ["client_secret_post", "client_secret_basic"],
            "code_challenge_methods_supported": ["plain", "S256"]
        })))
        .mount(&issuer)
        .await;

    // Workspace exposes the catalog anonymously, but calls need a grant.
    let expected_args = args.clone();
    let payload = data.to_string();
    Mock::given(method("POST"))
        .and(path("/mcp/v1self"))
        .respond_with(move |req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let result = match body["method"].as_str().unwrap() {
                "initialize" => json!({"protocolVersion":body["params"]["protocolVersion"],
                    "capabilities":{"tools":{}},"serverInfo":{"name":"workspace","version":"1"}}),
                "tools/list" => json!({"tools":[{"name": tool,"inputSchema":{"type":"object"}}]}),
                "tools/call" => {
                    if req
                        .headers
                        .get("authorization")
                        .and_then(|h| h.to_str().ok())
                        != Some("Bearer refreshed")
                    {
                        return ResponseTemplate::new(401);
                    }
                    assert_eq!(body["params"]["name"], tool);
                    assert_eq!(body["params"]["arguments"], expected_args);
                    json!({"content":[{"type":"text","text":payload}]})
                }
                _ => return ResponseTemplate::new(202),
            };
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc":"2.0","id":body["id"],"result":result}))
        })
        .mount(&mcp)
        .await;
    let (app, state) = app_with_announcing_mcp().await;
    let cookie = common::make_test_cookie(&app, "owner").await.unwrap();
    let agent = common::create_test_agent(&state.pool, "workspace", None).await;
    let input =
        json!({"name":"workspace", "url":server, "oauth_guide":{"recommended_scopes":[scope]}});
    let ToolResult::Success(created) = common::exec_tool(
        &state.pool,
        &agent.id,
        "create_remote_mcp_integration",
        input,
    )
    .await
    else {
        panic!("creation failed");
    };
    assert_eq!(created["status"], "needs_authorization");
    let id = created["integration_id"].as_str().unwrap();
    let row = db::get_integration(&state.pool, id).await.unwrap().unwrap();
    let spec = spec_from_row(&state.pool, &state.credential_key, &row)
        .await
        .unwrap();
    assert!(matches!(
        state.mcp.register_remote(spec.clone()).await,
        Err(McpError::NeedsAuthorization(_))
    ));
    let setup = &common::body_json(authorize_request(&app, &cookie, id, None).await).await["setup"];
    assert_eq!(setup["secret_required"], true);
    let mut input = public_client_input(setup, scope);
    input["client_secret"] = json!("fixture-secret");
    let response = app
        .clone()
        .oneshot(common::json_req(
            Method::POST,
            &format!("/api/v1/integrations/{id}/mcp/authorize"),
            &cookie,
            &input,
        ))
        .await
        .unwrap();
    let (url, nonce) = read_authorization(response).await;
    assert_eq!(param(&url, "scope"), scope);
    assert_eq!(param(&url, "resource"), server);
    assert!(!url.as_str().contains("fixture-secret"));
    let challenge = param(&url, "code_challenge");
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(basic_auth("client-1", "fixture-secret"))
        .respond_with(move |req: &Request| {
            let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&req.body)
                .into_owned()
                .collect();
            let grant = match form["grant_type"].as_str() {
                "authorization_code" => {
                    assert_eq!(form["code"], "fixture-code");
                    let digest = Sha256::digest(form["code_verifier"].as_bytes());
                    let derived = base64::Engine::encode(
                        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                        digest,
                    );
                    assert_eq!(derived, challenge);
                    json!({"access_token":"initial", "refresh_token":"offline",
                        "expires_in":3599,"token_type":"Bearer","scope":scope})
                }
                "refresh_token" => {
                    assert_eq!(form["refresh_token"], "offline");
                    json!({"access_token":"refreshed",
                        "expires_in":3599,"token_type":"Bearer","scope":scope})
                }
                _ => return ResponseTemplate::new(400),
            };
            ResponseTemplate::new(200).set_body_json(grant)
        })
        .expect(2)
        .mount(&token)
        .await;
    let (status, page) = callback(
        &app,
        &format!("{cookie}; {nonce}"),
        &format!(
            "code=fixture-code&state={}&iss={}",
            param(&url, "state"),
            issuer.uri()
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(state.mcp.list_tools(id).await.unwrap()[0].name, tool);
    let result = state
        .mcp
        .call_tool(id, tool, args.as_object().cloned())
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(result).unwrap()["content"][0]["text"],
        data.to_string()
    );
    let restarted = McpSupervisor::new(state.pool.clone(), Default::default());
    assert_eq!(restarted.register_remote(spec).await.unwrap()[0].name, tool);
    restarted
        .call_tool(id, tool, args.as_object().cloned())
        .await
        .unwrap();
    let setup = &common::body_json(authorize_request(&app, &cookie, id, None).await).await["setup"];
    assert_eq!(setup["client_saved"], true);
    assert!(!setup.to_string().contains("fixture-secret"));
}

#[tokio::test]
async fn calendar_events_need_a_grant_despite_public_tool_discovery() {
    workspace_read(
        "https://www.googleapis.com/auth/calendar.events.readonly",
        "list_events",
        json!({"pageSize":1}),
        json!({"events":[{"id":"fixture-event"}]}),
    )
    .await;
}

#[tokio::test]
async fn gmail_search_needs_a_grant_despite_public_tool_discovery() {
    workspace_read(
        "https://www.googleapis.com/auth/gmail.messages.readonly",
        "search_threads",
        json!({"query":"subject:fixture", "pageSize":1, "view":"THREAD_VIEW_IDS_ONLY"}),
        json!({"threads":[{"id":"fixture-thread"}]}),
    )
    .await;
}
