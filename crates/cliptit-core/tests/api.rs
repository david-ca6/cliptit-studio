use cliptit_core::{ApiServer, Engine, MAX_REQUEST_BYTES, Project};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    time::{Duration, Instant},
};

fn request(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    extra_headers: &str,
    body: &str,
) -> (u16, Value, String) {
    let mut connection = TcpStream::connect(("127.0.0.1", port)).unwrap();
    connection
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let authorization = token
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    let payload = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n{authorization}{extra_headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    connection.write_all(payload.as_bytes()).unwrap();
    let mut response = String::new();
    connection.read_to_string(&mut response).unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, serde_json::from_str(body).unwrap(), headers.into())
}

#[test]
fn every_route_requires_bearer_auth_and_rejects_browser_origins() {
    let server = ApiServer::start(Engine::demo(), 0).unwrap();
    let discovery = server.discovery();
    assert!(discovery.url.starts_with("http://127.0.0.1:"));
    assert_eq!(discovery.token.len(), 64);
    for path in ["/health", "/state", "/commands", "/missing"] {
        let (status, body, _) = request(discovery.port, "GET", path, None, "", "");
        assert_eq!(status, 401);
        assert_eq!(body["error"]["code"], "unauthorized");
    }
    assert_eq!(
        request(discovery.port, "GET", "/state", Some("wrong-token"), "", "").0,
        401
    );
    let (status, body, headers) = request(
        discovery.port,
        "GET",
        "/state",
        Some(&discovery.token),
        "Origin: https://example.com\r\n",
        "",
    );
    assert_eq!(status, 403);
    assert_eq!(body["error"]["code"], "forbidden_origin");
    assert!(
        !headers
            .to_ascii_lowercase()
            .contains("access-control-allow-origin")
    );
    assert_eq!(
        request(
            discovery.port,
            "GET",
            "/state",
            Some(&discovery.token),
            "Authorization: Bearer duplicate\r\n",
            ""
        )
        .0,
        401
    );
    let (status, error, _) = request(
        discovery.port,
        "GET",
        "/state",
        Some(&discovery.token),
        "Host: attacker.example\r\n",
        "",
    );
    assert_eq!(status, 403);
    assert_eq!(error["error"]["code"], "forbidden_host");
}

#[test]
fn discovery_and_shared_commands_work_without_exposing_token() {
    let engine = Engine::demo();
    let server = ApiServer::start(engine.clone(), 0).unwrap();
    let discovery = server.discovery();
    let (status, body, _) = request(
        discovery.port,
        "GET",
        "/commands",
        Some(&discovery.token),
        "",
        "",
    );
    assert_eq!(status, 200);
    let commands = body["result"]["commands"].as_array().unwrap();
    for expected in [
        "seek",
        "search",
        "start_job",
        "import_artifact",
        "update_settings",
    ] {
        assert!(commands.iter().any(|entry| entry["command"] == expected));
    }
    let body = json!({"command":"seek","position_ms":340200}).to_string();
    let (status, response, _) = request(
        discovery.port,
        "POST",
        "/command",
        Some(&discovery.token),
        "Content-Type: application/json\r\n",
        &body,
    );
    assert_eq!(status, 200);
    assert_eq!(response["result"]["transport"]["position_ms"], 340200);
    assert_eq!(engine.snapshot().transport.position_ms, 340200);
    let (_, state, headers) = request(
        discovery.port,
        "GET",
        "/state",
        Some(&discovery.token),
        "",
        "",
    );
    assert!(!state.to_string().contains(&discovery.token));
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("cache-control: no-store")
    );
    let (status, error, _) = request(
        discovery.port,
        "POST",
        "/command",
        Some(&discovery.token),
        "",
        "{broken",
    );
    assert_eq!(status, 400);
    assert_eq!(error["ok"], false);
}

#[test]
fn request_size_is_bounded_before_command_parsing() {
    let server = ApiServer::start(Engine::new(Project::default()), 0).unwrap();
    let discovery = server.discovery();
    let mut connection = TcpStream::connect(("127.0.0.1", discovery.port)).unwrap();
    connection
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    write!(connection,"POST /command HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",discovery.port,discovery.token,MAX_REQUEST_BYTES + 1).unwrap();
    let mut response = String::new();
    connection.read_to_string(&mut response).unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    let status: u16 = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
    let error: Value = serde_json::from_str(body).unwrap();
    assert_eq!(status, 413);
    assert_eq!(error["error"]["code"], "request_too_large");
}

#[test]
fn explicit_shutdown_and_drop_release_the_loopback_port() {
    let mut server = ApiServer::start(Engine::demo(), 0).unwrap();
    let port = server.discovery().port;
    server.shutdown();
    server.shutdown();
    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
    drop(listener);
    let server = ApiServer::start(Engine::demo(), port).unwrap();
    drop(server);
    TcpListener::bind(("127.0.0.1", port)).unwrap();
}

#[test]
fn incomplete_request_body_has_a_deadline_and_does_not_block_shutdown() {
    let mut server = ApiServer::start(Engine::demo(), 0).unwrap();
    let mut connection = TcpStream::connect(("127.0.0.1", server.discovery().port)).unwrap();
    write!(connection,"POST /command HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Length: 1000\r\n\r\n{{",server.discovery().port,server.discovery().token).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let start = Instant::now();
    server.shutdown();
    assert!(start.elapsed() < Duration::from_secs(4));
}

#[test]
fn api_selects_saves_and_previews_a_clip_on_the_shared_source_clock() {
    let engine = Engine::demo();
    let server = ApiServer::start(engine.clone(), 0).unwrap();
    let discovery = server.discovery();
    let post = |body: Value| {
        let (status, body, _) = request(
            discovery.port,
            "POST",
            "/command",
            Some(&discovery.token),
            "Content-Type: application/json\r\n",
            &body.to_string(),
        );
        assert_eq!(status, 200, "{body}");
        body["result"].clone()
    };
    post(json!({"command":"seek","position_ms":42000}));
    assert_eq!(post(json!({"command":"set_in"}))["pending_in_ms"], 42000);
    post(json!({"command":"seek","position_ms":45250}));
    let range = post(json!({"command":"set_out"}))["selection"].clone();
    assert_eq!(range, json!({"start_ms":42000,"end_ms":45250}));
    let marker = post(json!({"command":"save_selection","expected_selection":range}));
    assert_eq!(
        marker["id"],
        engine.snapshot().project.markers.last().unwrap().id
    );
    post(json!({"command":"set_transport_clock","external":true}));
    post(json!({"command":"play_range","start_ms":marker["start_ms"],"end_ms":marker["end_ms"]}));
    let result = post(json!({"command":"sync_position","position_ms":45300}));
    assert_eq!(result["transport"]["position_ms"], 45250);
    assert_eq!(result["transport"]["playing"], false);
}

#[test]
fn api_edits_a_multitrack_sequence_and_returns_its_clock() {
    let engine = Engine::demo();
    let server = ApiServer::start(engine.clone(), 0).unwrap();
    let d = server.discovery();
    let post = |command: Value| {
        let (status, body, _) = request(
            d.port,
            "POST",
            "/command",
            Some(&d.token),
            "Content-Type: application/json\r\n",
            &command.to_string(),
        );
        assert_eq!(status, 200, "{body}");
        body["result"].clone()
    };
    let result = post(json!({"command":"open_editor","marker_id":"demo-marker-duck"}));
    let version = &result["editor"]["version"];
    post(
        json!({"command":"editor","expected_version":version,"action":{"op":"apply","action":{"op":"insert","track":2,"at_ms":1000,"start_ms":500,"end_ms":2000}}}),
    );
    post(json!({"command":"editor","action":{"op":"seek","position_ms":1100}}));
    let state = post(json!({"command":"get_state"}));
    assert_eq!(state["editor"]["position_ms"], 1100);
    assert_eq!(state["sequence"]["segments"][1]["track"], 2);
    assert_eq!(
        state["sequence"],
        state["project"]["sequences"]["demo-marker-duck"]
    );
    assert_eq!(state["sequence"], json!(engine.snapshot().sequence));
    post(json!({"command":"editor","action":{"op":"set_in"}}));
    post(json!({"command":"editor","action":{"op":"step_frame","direction":1}}));
    post(json!({"command":"editor","action":{"op":"set_out"}}));
    post(json!({"command":"editor","action":{"op":"set_rate","rate":-2.0}}));
    let result = post(json!({"command":"get_state"}));
    assert_eq!(result["editor"]["rate"], -2.);
    assert_eq!(
        result["editor"]["selection"],
        json!({"start_ms":1100,"end_ms":1134})
    );
    post(json!({"command":"editor","action":{"op":"save_moment","start_ms":1100,"end_ms":1134}}));
    let result = post(json!({"command":"get_state"}));
    assert!(result["editor"]["selection"].is_null());
    assert_eq!(result["project"]["sequences"].as_object().unwrap().len(), 2);
}
