//! Tests unitaires et d'intégration de l'authentification Bearer (`litemcp::auth::bearer`)
//! et du vérificateur composite (`litemcp::auth::AnyVerifier`).

use litemcp::auth::bearer::{
    BearerToken, BearerVerifier, MAX_TOKEN_LEN, MIN_TOKEN_LEN, WWW_AUTHENTICATE_BEARER,
    extract_bearer,
};
use litemcp::auth::{
    AnyVerifier, AuthContext, AuthError, AuthResponse, AuthVerdict, ProofMethod, TestVerifier,
    VerifiedRequest, Verifier, WWW_AUTHENTICATE,
};
use litemcp::server::ServerBuilder;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TOK_A: &str = "tok_alpha_0123456789abcdef0123456789";
const TOK_B: &str = "tok_bravo_fedcba9876543210fedcba9876";

fn strict_tools_call(tool: &str) -> Vec<u8> {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": {},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }
    })
    .to_string()
    .into_bytes()
}

fn http_exchange(addr: std::net::SocketAddr, raw_request: &str) -> String {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    stream.write_all(raw_request.as_bytes()).expect("write");
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

#[test]
fn token_validation_et_zero_fuite_debug() {
    assert_eq!(
        BearerToken::new("", TOK_A).unwrap_err().reason(),
        "client_id_invalid"
    );
    assert_eq!(
        BearerToken::new("bad\nclient", TOK_A).unwrap_err().reason(),
        "client_id_invalid"
    );
    assert_eq!(
        BearerToken::new("a".repeat(129), TOK_A)
            .unwrap_err()
            .reason(),
        "client_id_invalid"
    );
    assert_eq!(
        BearerToken::new("cli", "short_token_123")
            .unwrap_err()
            .reason(),
        "token_too_short"
    );
    assert_eq!(
        BearerToken::new("cli", "a".repeat(MIN_TOKEN_LEN - 1))
            .unwrap_err()
            .reason(),
        "token_too_short"
    );
    assert_eq!(
        BearerToken::new("cli", "a".repeat(MAX_TOKEN_LEN + 1))
            .unwrap_err()
            .reason(),
        "token_too_long"
    );
    assert_eq!(
        BearerToken::new("cli", "tok with space 0123456789abcdef")
            .unwrap_err()
            .reason(),
        "token_malformed"
    );
    assert_eq!(
        BearerToken::new("cli", "tok_with_newline_\n0123456789abcd")
            .unwrap_err()
            .reason(),
        "token_malformed"
    );

    let tok = BearerToken::new("agent-1", TOK_A)
        .expect("valide")
        .with_label("Agent 1")
        .with_issuer("arena")
        .with_rights(["trade", "market.read", "trade"]);
    assert_eq!(tok.client(), "agent-1");
    assert_eq!(tok.label(), Some("Agent 1"));
    assert_eq!(tok.issuer(), "arena");
    assert_eq!(tok.rights(), ["market.read", "trade"]);

    let dbg_tok = format!("{tok:?}");
    assert!(
        !dbg_tok.contains(TOK_A),
        "Debug ne doit jamais exposer le secret"
    );
    assert!(dbg_tok.contains("[REDACTED]"));

    let verifier = BearerVerifier::new().with_token(tok);
    let dbg_ver = format!("{verifier:?}");
    assert!(!dbg_ver.contains(TOK_A));
    assert!(dbg_ver.contains("token_count: 1"));
}

#[test]
fn bearer_rfc6750_et_durcissement_entetes() {
    let verifier = BearerVerifier::new()
        .with_token(
            BearerToken::new("alpha", TOK_A)
                .unwrap()
                .with_right("r.alpha"),
        )
        .with_token(
            BearerToken::new("bravo", TOK_B)
                .unwrap()
                .with_issuer("desk")
                .with_right("r.bravo"),
        );

    // Absent
    let req = VerifiedRequest::new("POST", "/mcp", "127.0.0.1:80", &[], b"{}");
    assert_eq!(
        verifier.verify(&req).unwrap_err().reason(),
        "authorization_missing"
    );

    // Dupliqué (même si l'un est valide) -> refusé
    let dup = [
        ("Authorization", format!("Bearer {TOK_A}")),
        ("authorization", format!("Bearer {TOK_B}")),
    ];
    let dup_ref: Vec<(&str, &str)> = dup.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let req = VerifiedRequest::new("POST", "/mcp", "127.0.0.1:80", &dup_ref, b"{}");
    assert_eq!(
        verifier.verify(&req).unwrap_err().reason(),
        "authorization_duplicate"
    );

    // Mauvais schéma
    let basic = [("Authorization", "Basic dXNlcjpwYXNz")];
    let req = VerifiedRequest::new("POST", "/mcp", "127.0.0.1:80", &basic, b"{}");
    assert_eq!(
        verifier.verify(&req).unwrap_err().reason(),
        "authorization_not_bearer"
    );

    // Jeton avec espace interne
    let bad = [("Authorization", "Bearer abc def ghijklmnopqrstuvwxyz")];
    let req = VerifiedRequest::new("POST", "/mcp", "127.0.0.1:80", &bad, b"{}");
    assert_eq!(
        verifier.verify(&req).unwrap_err().reason(),
        "bearer_token_malformed"
    );

    // Schéma insensible à la casse
    let lower_val = format!("bearer   {TOK_B}  ");
    let lower = [("authorization", lower_val.as_str())];
    let req = VerifiedRequest::new("POST", "/mcp", "127.0.0.1:80", &lower, b"{}");
    assert_eq!(extract_bearer(&req).unwrap(), TOK_B);
    let ctx = verifier.verify(&req).expect("accepté");
    assert_eq!(ctx.client(), "bravo");
    assert!(ctx.has_right("r.bravo"));
    assert!(!ctx.has_right("r.alpha"));
    assert_eq!(
        ctx.proof(),
        &ProofMethod::Token {
            issuer: "desk".to_string()
        }
    );

    // Mauvais jeton de même longueur
    let wrong_val = format!("Bearer {}X", &TOK_A[..TOK_A.len() - 1]);
    let wrong = [("Authorization", wrong_val.as_str())];
    let req = VerifiedRequest::new("POST", "/mcp", "127.0.0.1:80", &wrong, b"{}");
    assert_eq!(
        verifier.verify(&req).unwrap_err().reason(),
        "bearer_token_invalid"
    );

    // Vérificateur vide -> échec fermé
    let empty = BearerVerifier::new();
    assert!(empty.is_empty());
    let ok_val = format!("Bearer {TOK_A}");
    let ok_hdr = [("Authorization", ok_val.as_str())];
    let req = VerifiedRequest::new("POST", "/mcp", "127.0.0.1:80", &ok_hdr, b"{}");
    assert_eq!(
        empty.verify(&req).unwrap_err().reason(),
        "bearer_token_invalid"
    );
}

#[test]
fn realm_validation_et_injection_crlf_bloquee() {
    let v = BearerVerifier::new()
        .with_realm("trading-desk")
        .expect("realm valide");
    assert_eq!(v.realm(), "trading-desk");
    assert_eq!(v.www_authenticate(), "Bearer realm=\"trading-desk\"");

    for bad in ["", "a\"b", "a\\b", "a\r\nb", &"x".repeat(65)] {
        assert_eq!(
            BearerVerifier::new().with_realm(bad).unwrap_err().reason(),
            "realm_invalid",
            "realm invalide attendu pour {bad:?}"
        );
    }

    let safe = AuthResponse::unauthorized_with_challenge("Bearer realm=\"ok\"\r\nX-Evil: 1");
    assert_eq!(safe.status, 401);
    assert_eq!(
        safe.headers,
        vec![("WWW-Authenticate".to_string(), WWW_AUTHENTICATE.to_string())]
    );
}

#[test]
fn dispatch_verified_et_droits_avec_bearer() {
    type VerdictLog = Arc<Mutex<Vec<(AuthVerdict, Option<String>)>>>;
    let verdicts: VerdictLog = Arc::new(Mutex::new(Vec::new()));
    let verdicts_hook = Arc::clone(&verdicts);

    let verifier = BearerVerifier::new()
        .with_token(
            BearerToken::new("reader", TOK_A)
                .unwrap()
                .with_right("data.read"),
        )
        .with_token(
            BearerToken::new("trader", TOK_B)
                .unwrap()
                .with_rights(["data.read", "order.place"]),
        );

    let core = ServerBuilder::new("desk", "1.0.0")
        .tool("place_order", "Place un ordre", |_| Ok(json!({"ok": true})))
        .require_right("place_order", "order.place")
        .verifier(Arc::new(verifier))
        .on_auth_decision(move |ev| {
            verdicts_hook
                .lock()
                .unwrap()
                .push((ev.verdict, ev.reason.map(String::from)));
        })
        .core();

    let body = strict_tools_call("place_order");

    // 1. Sans en-tête -> 401 + WWW-Authenticate: Bearer realm="litemcp"
    let req = VerifiedRequest::new("POST", "/mcp", "127.0.0.1:23080", &[], &body);
    let rep = core.dispatch_verified(&req);
    assert_eq!(rep.status, 401);
    assert_eq!(
        rep.headers,
        vec![(
            "WWW-Authenticate".to_string(),
            WWW_AUTHENTICATE_BEARER.to_string()
        )]
    );

    // 2. Jeton sans le droit `order.place` -> 403
    let auth_a = format!("Bearer {TOK_A}");
    let hdr_a = [
        ("Authorization", auth_a.as_str()),
        ("MCP-Protocol-Version", "2026-07-28"),
        ("Mcp-Method", "tools/call"),
        ("Mcp-Name", "place_order"),
    ];
    let req = VerifiedRequest::new("POST", "/mcp", "127.0.0.1:23080", &hdr_a, &body);
    let rep = core.dispatch_verified(&req);
    assert_eq!(
        rep.status,
        403,
        "body={}",
        String::from_utf8_lossy(&rep.body)
    );

    // 3. Jeton avec le droit `order.place` -> 200
    let auth_b = format!("Bearer {TOK_B}");
    let hdr_b = [
        ("Authorization", auth_b.as_str()),
        ("MCP-Protocol-Version", "2026-07-28"),
        ("Mcp-Method", "tools/call"),
        ("Mcp-Name", "place_order"),
    ];
    let req = VerifiedRequest::new("POST", "/mcp", "127.0.0.1:23080", &hdr_b, &body);
    let rep = core.dispatch_verified(&req);
    assert_eq!(
        rep.status,
        200,
        "body={}",
        String::from_utf8_lossy(&rep.body)
    );
    let v: Value = serde_json::from_slice(&rep.body).expect("json");
    assert_eq!(v["result"]["structuredContent"]["ok"], json!(true));

    let log = verdicts.lock().unwrap();
    assert_eq!(log[0].0, AuthVerdict::Unauthenticated);
    assert_eq!(log[0].1.as_deref(), Some("authorization_missing"));
    assert_eq!(log[1].0, AuthVerdict::RightMissing);
    assert_eq!(log[2].0, AuthVerdict::Allowed);
}

#[test]
fn http_reel_bearer_401_rfc9728_et_200() {
    let verifier = BearerVerifier::new()
        .with_realm("arena")
        .unwrap()
        .with_token(BearerToken::new("bot", TOK_A).unwrap().with_right("ping"));

    let bound = ServerBuilder::new("bearer-http", "1.0.0")
        .tool("ping", "Ping", |_| Ok(json!({"pong": true})))
        .require_right("ping", "ping")
        .verifier(Arc::new(verifier))
        .bind("127.0.0.1:0")
        .expect("bind");
    let addr = bound.local_addr().expect("local_addr");
    let handle = bound.handle();
    let join = std::thread::spawn(move || bound.serve());

    // 1. 401 avec WWW-Authenticate: Bearer realm="arena"
    let body = strict_tools_call("ping");
    let req401 = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nMCP-Protocol-Version: 2026-07-28\r\nMcp-Method: tools/call\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        String::from_utf8_lossy(&body)
    );
    let resp401 = http_exchange(addr, &req401);
    assert!(resp401.starts_with("HTTP/1.1 401 Unauthorized"));
    assert!(resp401.contains("WWW-Authenticate: Bearer realm=\"arena\"\r\n"));

    // 2. RFC 9728 /.well-known/oauth-protected-resource
    let req_meta = format!(
        "GET /.well-known/oauth-protected-resource HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    );
    let resp_meta = http_exchange(addr, &req_meta);
    assert!(resp_meta.starts_with("HTTP/1.1 200 OK"));
    let (_, meta_body) = resp_meta.split_once("\r\n\r\n").expect("body");
    let meta: Value = serde_json::from_str(meta_body).expect("json");
    assert_eq!(meta["www_authenticate"], "Bearer realm=\"arena\"");
    assert_eq!(meta["bearer_methods_supported"], json!(["header"]));
    assert!(meta.get("litemcp_signature_profile").is_none());

    // 3. 200 avec Authorization: Bearer
    let req200 = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TOK_A}\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nMCP-Protocol-Version: 2026-07-28\r\nMcp-Method: tools/call\r\nMcp-Name: ping\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        String::from_utf8_lossy(&body)
    );
    let resp200 = http_exchange(addr, &req200);
    assert!(resp200.starts_with("HTTP/1.1 200 OK"), "resp={resp200}");
    assert!(resp200.contains("\"pong\":true"));

    handle.shutdown();
    let _ = join.join();
}

#[test]
fn any_verifier_combine_defis_et_isole_paniques() {
    struct Panicking;
    impl Verifier for Panicking {
        fn verify(&self, _: &VerifiedRequest<'_>) -> Result<AuthContext, AuthError> {
            panic!("boom");
        }
    }

    // Vide -> échec fermé
    let empty = AnyVerifier::new();
    assert!(empty.is_empty());
    let req = VerifiedRequest::new("POST", "/mcp", "127.0.0.1:80", &[], b"{}");
    assert_eq!(
        empty.verify(&req).unwrap_err().reason(),
        "no_verifier_configured"
    );

    // Signature (panique ou refus) + Bearer -> défi combiné, Bearer accepté
    let bearer = BearerVerifier::single("bot", TOK_A).unwrap();
    let composite = AnyVerifier::new()
        .with(Arc::new(Panicking))
        .with(Arc::new(TestVerifier::new(|_| {
            Err(AuthError::new("signature_missing"))
        })))
        .with(Arc::new(bearer));
    assert_eq!(composite.len(), 3);
    assert_eq!(
        composite.www_authenticate(),
        format!("{WWW_AUTHENTICATE}, {WWW_AUTHENTICATE_BEARER}")
    );

    let auth_val = format!("Bearer {TOK_A}");
    let hdrs = [("Authorization", auth_val.as_str())];
    let req = VerifiedRequest::new("POST", "/mcp", "127.0.0.1:80", &hdrs, b"{}");
    let ctx = composite.verify(&req).expect("repli sur Bearer réussi");
    assert_eq!(ctx.client(), "bot");
}
