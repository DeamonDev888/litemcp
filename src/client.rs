//! Client HTTP synchrone minimal pour le protocole MCP **2026-07-28** (stateless,
//! sans handshake, **zéro dépendance supplémentaire**).
//!
//! Conçu pour tous les consommateurs Rust de `litemcp` (orchestrateurs, routeurs
//! Discord, contrôleurs, tests d'intégration) : pose automatiquement les en-têtes
//! stricts (`MCP-Protocol-Version`, `Mcp-Method`, `Mcp-Name`), le bloc `_meta`,
//! l'en-tête `Authorization: Bearer …` optionnel, et déplie `structuredContent`
//! (ou le premier bloc texte JSON).
//!
//! ```no_run
//! use litemcp::client::Client;
//! use serde_json::json;
//!
//! let client = Client::new("http://127.0.0.1:23081/mcp");
//! let agents = client.call_tool("list_agents", json!({ "details": true }))?;
//! # Ok::<(), litemcp::client::ClientError>(())
//! ```

use std::fmt;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

use crate::protocol::{
    META_CLIENT_CAPABILITIES, META_PROGRESS_TOKEN, META_PROTOCOL_VERSION, NOTIFICATION_PROGRESS,
    PROTOCOL_VERSION,
};

/// Erreurs renvoyées par [`Client`].
#[derive(Debug)]
pub enum ClientError {
    /// URL invalide ou schéma non supporté (seul `http://` est géré par le client nu).
    InvalidUrl(String),
    /// Erreur réseau / socket / timeout.
    Io { url: String, source: std::io::Error },
    /// Réponse HTTP non-2xx.
    HttpStatus { status: u16, body: String },
    /// Réponse HTTP ou JSON illisible.
    InvalidResponse(String),
    /// Erreur JSON-RPC (`error` dans l'enveloppe).
    JsonRpc { code: i64, message: String },
    /// Outil exécuté mais terminé avec `isError: true`.
    ToolError { tool: String, payload: Value },
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(msg) => write!(f, "litemcp client: invalid URL: {msg}"),
            Self::Io { url, source } => write!(f, "litemcp client: I/O error ({url}): {source}"),
            Self::HttpStatus { status, body } => {
                write!(f, "litemcp client: HTTP {status}: {body}")
            }
            Self::InvalidResponse(msg) => write!(f, "litemcp client: invalid response: {msg}"),
            Self::JsonRpc { code, message } => {
                write!(f, "litemcp client: JSON-RPC error {code}: {message}")
            }
            Self::ToolError { tool, payload } => {
                write!(f, "litemcp client: tool '{tool}' failed: {payload}")
            }
        }
    }
}

impl std::error::Error for ClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Client HTTP/1.1 synchrone parlant MCP `2026-07-28` en profil strict.
pub struct Client {
    url: String,
    bearer: Option<String>,
    connect_timeout: Duration,
    read_timeout: Duration,
    next_id: AtomicU64,
}

impl Client {
    /// Crée un client ciblant `url` (ex. `"http://127.0.0.1:23081/mcp"`).
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            bearer: None,
            connect_timeout: Duration::from_secs(5),
            read_timeout: Duration::from_secs(60),
            next_id: AtomicU64::new(1),
        }
    }

    /// Ajoute un jeton `Authorization: Bearer <token>` (ignoré si vide ou espaces).
    #[must_use]
    pub fn bearer(mut self, token: impl Into<String>) -> Self {
        let tok = token.into();
        let trimmed = tok.trim();
        self.bearer = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        self
    }

    /// Règle le délai maximal de connexion TCP (défaut : 5 s).
    #[must_use]
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Règle le délai maximal d'attente de la réponse (défaut : 60 s).
    #[must_use]
    pub fn read_timeout(mut self, timeout: Duration) -> Self {
        self.read_timeout = timeout;
        self
    }

    /// URL cible du client.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Appelle `server/discover`.
    pub fn discover(&self) -> Result<Value, ClientError> {
        self.call_raw("server/discover", None, json!({}))
    }

    /// Appelle `tools/list`.
    pub fn list_tools(&self) -> Result<Value, ClientError> {
        self.call_raw("tools/list", None, json!({}))
    }

    /// Appelle `tools/call` pour `name` et déplie la charge utile JSON via
    /// [`extract_tool_payload`]. Si `result.isError == true`, renvoie [`ClientError::ToolError`].
    pub fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, ClientError> {
        let result = self.call_raw(
            "tools/call",
            Some(name),
            json!({
                "name": name,
                "arguments": arguments,
            }),
        )?;
        let payload = extract_tool_payload(&result);
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(ClientError::ToolError {
                tool: name.to_owned(),
                payload,
            });
        }
        Ok(payload)
    }

    /// Appelle `tools/call` avec un `progressToken` en demandant `text/event-stream` :
    /// chaque `notifications/progress` reçue sur le flux SSE est transmise à `on_progress`,
    /// puis le résultat final est déplié comme dans [`Client::call_tool`].
    pub fn call_tool_with_progress<F>(
        &self,
        name: &str,
        arguments: Value,
        mut on_progress: F,
    ) -> Result<Value, ClientError>
    where
        F: FnMut(Value),
    {
        let parsed = parse_http_url(&self.url)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let token = format!("litemcp-prog-{id}");

        let params = json!({
            "_meta": {
                META_PROTOCOL_VERSION: PROTOCOL_VERSION,
                META_CLIENT_CAPABILITIES: {},
                META_PROGRESS_TOKEN: token,
            },
            "name": name,
            "arguments": arguments,
        });

        let body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": params,
        }))
        .map_err(|e| ClientError::InvalidResponse(e.to_string()))?;

        let mut req = format!(
            "POST {} HTTP/1.1\r\n\
             Host: {}\r\n\
             Content-Type: application/json\r\n\
             Accept: text/event-stream, application/json\r\n\
             MCP-Protocol-Version: {PROTOCOL_VERSION}\r\n\
             Mcp-Method: tools/call\r\n\
             Mcp-Name: {name}\r\n",
            parsed.path, parsed.host_header
        );
        if let Some(tok) = &self.bearer {
            req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
        }
        req.push_str(&format!(
            "Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        ));

        let addr = (parsed.host.as_str(), parsed.port)
            .to_socket_addrs()
            .map_err(|source| ClientError::Io {
                url: self.url.clone(),
                source,
            })?
            .next()
            .ok_or_else(|| {
                ClientError::InvalidUrl(format!("unable to resolve host '{}'", parsed.host))
            })?;

        let mut stream =
            TcpStream::connect_timeout(&addr, self.connect_timeout).map_err(|source| {
                ClientError::Io {
                    url: self.url.clone(),
                    source,
                }
            })?;
        stream
            .set_read_timeout(Some(self.read_timeout))
            .map_err(|source| ClientError::Io {
                url: self.url.clone(),
                source,
            })?;
        stream
            .set_write_timeout(Some(Duration::from_secs(30)))
            .map_err(|source| ClientError::Io {
                url: self.url.clone(),
                source,
            })?;

        stream
            .write_all(req.as_bytes())
            .and_then(|()| stream.write_all(&body))
            .and_then(|()| stream.flush())
            .map_err(|source| ClientError::Io {
                url: self.url.clone(),
                source,
            })?;

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .map_err(|source| ClientError::Io {
                url: self.url.clone(),
                source,
            })?;

        let (status, content_type, resp_body) = parse_http_response_with_ct(&raw)?;
        if !(200..300).contains(&status) {
            let text = String::from_utf8_lossy(&resp_body);
            return Err(ClientError::HttpStatus {
                status,
                body: text.chars().take(300).collect(),
            });
        }

        let final_envelope = if content_type
            .to_ascii_lowercase()
            .contains("text/event-stream")
        {
            let text = String::from_utf8_lossy(&resp_body);
            let mut last_response: Option<Value> = None;
            for line in text.lines() {
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let trimmed = data.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(ev) = serde_json::from_str::<Value>(trimmed) {
                    if ev.get("method").and_then(Value::as_str) == Some(NOTIFICATION_PROGRESS) {
                        if let Some(p) = ev.get("params") {
                            on_progress(p.clone());
                        }
                    } else if ev.get("id").is_some() {
                        last_response = Some(ev);
                    }
                }
            }
            last_response.ok_or_else(|| {
                ClientError::InvalidResponse("SSE stream ended without JSON-RPC response".into())
            })?
        } else {
            serde_json::from_slice(&resp_body)
                .map_err(|e| ClientError::InvalidResponse(e.to_string()))?
        };

        if let Some(err) = final_envelope.get("error") {
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| err.to_string(), str::to_owned);
            return Err(ClientError::JsonRpc { code, message });
        }

        let result = final_envelope.get("result").cloned().unwrap_or(Value::Null);
        let payload = extract_tool_payload(&result);
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(ClientError::ToolError {
                tool: name.to_owned(),
                payload,
            });
        }
        Ok(payload)
    }

    /// Envoie un appel JSON-RPC MCP `2026-07-28` arbitraire et renvoie le champ `result`.
    pub fn call_raw(
        &self,
        method: &str,
        mcp_name: Option<&str>,
        mut params: Value,
    ) -> Result<Value, ClientError> {
        let parsed = parse_http_url(&self.url)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);

        let meta = json!({
            META_PROTOCOL_VERSION: PROTOCOL_VERSION,
            META_CLIENT_CAPABILITIES: {}
        });
        if let Some(obj) = params.as_object_mut() {
            obj.entry("_meta".to_owned()).or_insert(meta);
        } else {
            params = json!({ "_meta": meta });
        }

        let body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(|e| ClientError::InvalidResponse(e.to_string()))?;

        let mut req = format!(
            "POST {} HTTP/1.1\r\n\
             Host: {}\r\n\
             Content-Type: application/json\r\n\
             Accept: application/json\r\n\
             MCP-Protocol-Version: {PROTOCOL_VERSION}\r\n\
             Mcp-Method: {method}\r\n",
            parsed.path, parsed.host_header
        );
        if let Some(name) = mcp_name {
            req.push_str(&format!("Mcp-Name: {name}\r\n"));
        }
        if let Some(tok) = &self.bearer {
            req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
        }
        req.push_str(&format!(
            "Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        ));

        let addr = (parsed.host.as_str(), parsed.port)
            .to_socket_addrs()
            .map_err(|source| ClientError::Io {
                url: self.url.clone(),
                source,
            })?
            .next()
            .ok_or_else(|| {
                ClientError::InvalidUrl(format!("unable to resolve host '{}'", parsed.host))
            })?;

        let mut stream =
            TcpStream::connect_timeout(&addr, self.connect_timeout).map_err(|source| {
                ClientError::Io {
                    url: self.url.clone(),
                    source,
                }
            })?;
        stream
            .set_read_timeout(Some(self.read_timeout))
            .map_err(|source| ClientError::Io {
                url: self.url.clone(),
                source,
            })?;
        stream
            .set_write_timeout(Some(Duration::from_secs(30)))
            .map_err(|source| ClientError::Io {
                url: self.url.clone(),
                source,
            })?;

        stream
            .write_all(req.as_bytes())
            .and_then(|()| stream.write_all(&body))
            .and_then(|()| stream.flush())
            .map_err(|source| ClientError::Io {
                url: self.url.clone(),
                source,
            })?;

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .map_err(|source| ClientError::Io {
                url: self.url.clone(),
                source,
            })?;

        let (status, resp_body) = parse_http_response(&raw)?;
        if !(200..300).contains(&status) {
            let text = String::from_utf8_lossy(&resp_body);
            return Err(ClientError::HttpStatus {
                status,
                body: text.chars().take(300).collect(),
            });
        }

        let envelope: Value = serde_json::from_slice(&resp_body)
            .map_err(|e| ClientError::InvalidResponse(e.to_string()))?;

        if let Some(err) = envelope.get("error") {
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| err.to_string(), str::to_owned);
            return Err(ClientError::JsonRpc { code, message });
        }

        Ok(envelope.get("result").cloned().unwrap_or(Value::Null))
    }
}

/// Déplie la charge utile JSON d'un résultat `tools/call` LiteMCP :
/// `structuredContent` en priorité, sinon le premier bloc `content[0].text`
/// parsé comme JSON (ou en `Value::String` s'il s'agit de texte brut).
#[must_use]
pub fn extract_tool_payload(result: &Value) -> Value {
    if let Some(sc) = result.get("structuredContent") {
        return sc.clone();
    }
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str);

    match text {
        Some(t) => serde_json::from_str(t).unwrap_or_else(|_| Value::String(t.to_owned())),
        None => result.clone(),
    }
}

struct ParsedUrl {
    host: String,
    port: u16,
    host_header: String,
    path: String,
}

fn parse_http_url(url: &str) -> Result<ParsedUrl, ClientError> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| ClientError::InvalidUrl(format!("expected http:// URL, got '{url}'")))?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(ClientError::InvalidUrl("missing host".into()));
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped
            .find(']')
            .ok_or_else(|| ClientError::InvalidUrl("unclosed IPv6 literal".into()))?;
        let host = stripped[..end].to_owned();
        let after = &stripped[end + 1..];
        let port = match after.strip_prefix(':') {
            Some(p) => p
                .parse::<u16>()
                .map_err(|_| ClientError::InvalidUrl(format!("invalid port '{p}'")))?,
            None => 80,
        };
        (host, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| ClientError::InvalidUrl(format!("invalid port '{p}'")))?;
        (h.to_owned(), port)
    } else {
        (authority.to_owned(), 80)
    };
    Ok(ParsedUrl {
        host,
        port,
        host_header: authority.to_owned(),
        path: path.to_owned(),
    })
}

fn parse_http_response(raw: &[u8]) -> Result<(u16, Vec<u8>), ClientError> {
    let (status, _ct, body) = parse_http_response_with_ct(raw)?;
    Ok((status, body))
}

fn parse_http_response_with_ct(raw: &[u8]) -> Result<(u16, String, Vec<u8>), ClientError> {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| ClientError::InvalidResponse("missing HTTP header terminator".into()))?;
    let header_str = std::str::from_utf8(&raw[..header_end])
        .map_err(|e| ClientError::InvalidResponse(e.to_string()))?;
    let mut lines = header_str.lines();
    let status_line = lines
        .next()
        .ok_or_else(|| ClientError::InvalidResponse("empty HTTP status line".into()))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| {
            ClientError::InvalidResponse(format!("malformed status line: {status_line}"))
        })?;

    let mut is_chunked = false;
    let mut content_type = String::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            } else if k.trim().eq_ignore_ascii_case("content-type") {
                content_type = v.trim().to_owned();
            }
        }
    }

    let body_slice = &raw[header_end + 4..];
    let body = if is_chunked {
        decode_chunked(body_slice)?
    } else {
        body_slice.to_vec()
    };
    Ok((status, content_type, body))
}

fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>, ClientError> {
    let mut out = Vec::new();
    loop {
        let Some(crlf) = data.windows(2).position(|w| w == b"\r\n") else {
            return Err(ClientError::InvalidResponse(
                "truncated chunked body".into(),
            ));
        };
        let size_str = std::str::from_utf8(&data[..crlf])
            .map_err(|e| ClientError::InvalidResponse(e.to_string()))?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|_| ClientError::InvalidResponse(format!("bad chunk size '{size_str}'")))?;
        data = &data[crlf + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size + 2 {
            return Err(ClientError::InvalidResponse(
                "truncated chunk payload".into(),
            ));
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ToolError;
    use crate::server::ServerBuilder;

    #[test]
    fn roundtrip_discover_list_call_and_error() {
        let bound = ServerBuilder::new("test-client-srv", "1.0.0")
            .tool("echo", "Echoes input", |args| {
                let msg = args["msg"].as_str().unwrap_or("empty");
                Ok(json!({ "echoed": msg }))
            })
            .tool("fail", "Returns structured error", |_args| {
                Err(ToolError::rate_limited("slow down"))
            })
            .bind("127.0.0.1:0")
            .expect("bind");
        let addr = bound.local_addr().expect("addr");
        let handle = bound.handle();
        let srv = std::thread::spawn(move || {
            let _ = bound.serve();
        });

        let client = Client::new(format!("http://{addr}/mcp"));

        let disc = client.discover().expect("discover ok");
        assert!(
            disc.get("capabilities").is_some(),
            "discover response missing capabilities: {disc}"
        );

        let list = client.list_tools().expect("list_tools ok");
        let tools = list["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 2);

        let echoed = client
            .call_tool("echo", json!({ "msg": "bonjour" }))
            .expect("echo ok");
        assert_eq!(echoed, json!({ "echoed": "bonjour" }));

        let err = client.call_tool("fail", json!({})).unwrap_err();
        match err {
            ClientError::ToolError { tool, .. } => assert_eq!(tool, "fail"),
            other => panic!("expected ToolError, got {other:?}"),
        }

        handle.shutdown();
        let _ = srv.join();
    }

    #[test]
    fn call_tool_with_progress_receives_sse_notifications() {
        let bound = ServerBuilder::new("test-progress-srv", "1.0.0")
            .tool("work", "Reports progress", |_args| {
                crate::progress::report(1.0, Some(2.0), Some("step 1"));
                crate::progress::report(2.0, Some(2.0), Some("step 2"));
                Ok(json!({ "done": true }))
            })
            .bind("127.0.0.1:0")
            .expect("bind");
        let addr = bound.local_addr().expect("addr");
        let handle = bound.handle();
        let srv = std::thread::spawn(move || {
            let _ = bound.serve();
        });

        let client = Client::new(format!("http://{addr}/mcp"));
        let mut events = Vec::new();
        let res = client
            .call_tool_with_progress("work", json!({}), |ev| events.push(ev))
            .expect("progress call ok");
        assert_eq!(res, json!({ "done": true }));
        assert_eq!(events.len(), 2, "expected 2 progress events: {events:?}");

        handle.shutdown();
        let _ = srv.join();
    }
}
