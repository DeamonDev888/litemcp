//! Client HTTP/HTTPS synchrone minimal pour le protocole MCP **2026-07-28**
//! (stateless, sans handshake, **zéro dépendance supplémentaire** en HTTP ;
//! **TLS 1.3 strict** derrière la feature `tls`).
//!
//! Conçu pour tous les consommateurs Rust de `litemcp` (orchestrateurs, routeurs
//! Discord, contrôleurs, tests d'intégration) : pose automatiquement les en-têtes
//! stricts (`MCP-Protocol-Version`, `Mcp-Method`, `Mcp-Name`), le bloc `_meta`,
//! l'en-tête `Authorization: Bearer …` optionnel, et déplie `structuredContent`
//! (ou le premier bloc texte JSON).
//!
//! En HTTPS (feature `tls`), la vérification du serveur est **toujours**
//! exigée (aucune option « ignorer le certificat ») : fournissez soit
//! [`Client::pinned`] ([`crate::auth::PinnedServer`]), soit une autorité /
//! un certificat racine via [`Client::root_cert_pem`] ou
//! [`Client::root_cert_der`].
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
    /// URL invalide ou schéma non supporté (`http://`, ou `https://` avec la feature `tls`).
    InvalidUrl(String),
    /// Erreur de configuration ou de vérification TLS 1.3 (feature `tls`).
    #[cfg(feature = "tls")]
    Tls(String),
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
            #[cfg(feature = "tls")]
            Self::Tls(msg) => write!(f, "litemcp client: TLS error: {msg}"),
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

/// Borne par défaut d'une réponse lue par [`Client`].
const DEFAULT_MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// Client HTTP/1.1 (et HTTPS/TLS 1.3 avec la feature `tls`) synchrone parlant
/// MCP `2026-07-28` en profil strict.
pub struct Client {
    url: String,
    bearer: Option<String>,
    connect_timeout: Duration,
    read_timeout: Duration,
    max_response_bytes: usize,
    next_id: AtomicU64,
    #[cfg(feature = "tls")]
    pinned: Option<crate::auth::PinnedServer>,
    #[cfg(feature = "tls")]
    root_certs: Vec<rustls::pki_types::CertificateDer<'static>>,
    #[cfg(feature = "tls-native-roots")]
    use_native_roots: bool,
    #[cfg(feature = "tls-webpki-roots")]
    use_webpki_roots: bool,
    #[cfg(feature = "tls")]
    tls_server_name: Option<String>,
}

impl Client {
    /// Crée un client ciblant `url` (ex. `"http://127.0.0.1:23081/mcp"` ou,
    /// avec la feature `tls`, `"https://127.0.0.1:23081/mcp"`).
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            bearer: None,
            connect_timeout: Duration::from_secs(5),
            read_timeout: Duration::from_secs(60),
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            next_id: AtomicU64::new(1),
            #[cfg(feature = "tls")]
            pinned: None,
            #[cfg(feature = "tls")]
            root_certs: Vec::new(),
            #[cfg(feature = "tls-native-roots")]
            use_native_roots: false,
            #[cfg(feature = "tls-webpki-roots")]
            use_webpki_roots: false,
            #[cfg(feature = "tls")]
            tls_server_name: None,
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

    /// Taille maximale d'une réponse (en-têtes compris), 64 Mio par défaut.
    /// Au-delà, l'appel échoue avec [`ClientError::InvalidResponse`] : un serveur
    /// ne peut pas épuiser la mémoire du client.
    #[must_use]
    pub fn max_response_bytes(mut self, max: usize) -> Self {
        self.max_response_bytes = max;
        self
    }

    fn read_response(&self, stream: impl Read) -> Result<Vec<u8>, ClientError> {
        let max = self.max_response_bytes;
        let mut raw = Vec::new();
        stream
            .take((max as u64).saturating_add(1))
            .read_to_end(&mut raw)
            .map_err(|source| ClientError::Io {
                url: self.url.clone(),
                source,
            })?;
        if raw.len() > max {
            return Err(ClientError::InvalidResponse(format!(
                "response larger than {max} bytes"
            )));
        }
        Ok(raw)
    }

    /// Épingle l'empreinte SHA-256 du certificat feuille du serveur
    /// ([`crate::auth::PinnedServer`]) — feature `tls`.
    ///
    /// Vérifie l'empreinte en temps constant **et** la signature du handshake
    /// TLS 1.3 : idéal pour un certificat auto-signé ou éphémère
    /// (`TlsConfig::self_signed_ephemeral`), sans autorité de certification.
    #[cfg(feature = "tls")]
    #[must_use]
    pub fn pinned(mut self, pin: crate::auth::PinnedServer) -> Self {
        self.pinned = Some(pin);
        self
    }

    /// Ajoute un ou plusieurs certificats racines/autorités au format **PEM**
    /// pour la vérification WebPKI en TLS 1.3 — feature `tls`.
    ///
    /// # Erreurs
    ///
    /// [`ClientError::Tls`] si le PEM est invalide ou ne contient aucun
    /// certificat.
    #[cfg(feature = "tls")]
    pub fn root_cert_pem(mut self, pem: &[u8]) -> Result<Self, ClientError> {
        use rustls::pki_types::{CertificateDer, pem::PemObject};

        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| ClientError::Tls("invalid PEM certificate".into()))?;
        if certs.is_empty() {
            return Err(ClientError::Tls("no certificate found in PEM".into()));
        }
        self.root_certs.extend(certs);
        Ok(self)
    }

    /// Ajoute un certificat racine/autorité (ou certificat feuille auto-signé)
    /// au format **DER** pour la vérification WebPKI en TLS 1.3 — feature `tls`.
    ///
    /// # Erreurs
    ///
    /// [`ClientError::Tls`] si le DER est vide.
    #[cfg(feature = "tls")]
    pub fn root_cert_der(mut self, der: Vec<u8>) -> Result<Self, ClientError> {
        if der.is_empty() {
            return Err(ClientError::Tls("empty DER certificate".into()));
        }
        self.root_certs
            .push(rustls::pki_types::CertificateDer::from(der));
        Ok(self)
    }

    /// Active le magasin de certificats racines du système d'exploitation
    /// (Windows, macOS, Linux) pour la vérification WebPKI en TLS 1.3 —
    /// feature `tls-native-roots`.
    ///
    /// Combinable avec [`Self::root_cert_pem`] / [`Self::root_cert_der`].
    #[cfg(feature = "tls-native-roots")]
    #[must_use]
    pub fn with_native_roots(mut self) -> Self {
        self.use_native_roots = true;
        self
    }

    /// Active le jeu de certificats racines publiques Mozilla embarqué
    /// (`webpki-roots`) pour la vérification WebPKI en TLS 1.3 —
    /// feature `tls-webpki-roots`.
    ///
    /// Indépendant du magasin de l'OS (utile en conteneur minimal / `scratch`).
    /// Combinable avec [`Self::root_cert_pem`] / [`Self::root_cert_der`].
    #[cfg(feature = "tls-webpki-roots")]
    #[must_use]
    pub fn with_webpki_roots(mut self) -> Self {
        self.use_webpki_roots = true;
        self
    }

    /// Remplace le nom SNI / attendu dans le certificat (par défaut l'hôte de
    /// l'URL) — utile pour joindre `https://127.0.0.1:…` avec un certificat
    /// émis pour `"localhost"` vérifié par [`Self::root_cert_pem`] ou
    /// [`Self::root_cert_der`].
    #[cfg(feature = "tls")]
    #[must_use]
    pub fn tls_server_name(mut self, server_name: impl Into<String>) -> Self {
        let name = server_name.into();
        let trimmed = name.trim();
        self.tls_server_name = (!trimmed.is_empty()).then(|| trimmed.to_owned());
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

        let raw = self.send_http_request(&parsed, &req, &body)?;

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

        let raw = self.send_http_request(&parsed, &req, &body)?;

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

    fn send_http_request(
        &self,
        parsed: &ParsedUrl,
        req: &str,
        body: &[u8],
    ) -> Result<Vec<u8>, ClientError> {
        let addrs: Vec<_> = (parsed.host.as_str(), parsed.port)
            .to_socket_addrs()
            .map_err(|source| ClientError::Io {
                url: self.url.clone(),
                source,
            })?
            .collect();
        if addrs.is_empty() {
            return Err(ClientError::InvalidUrl(format!(
                "unable to resolve host '{}'",
                parsed.host
            )));
        }

        let mut last_err = None;
        let mut tcp = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, self.connect_timeout) {
                Ok(s) => {
                    tcp = Some(s);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let stream = match tcp {
            Some(s) => s,
            None => {
                return Err(ClientError::Io {
                    url: self.url.clone(),
                    source: last_err.unwrap_or_else(|| {
                        std::io::Error::new(std::io::ErrorKind::NotConnected, "connect failed")
                    }),
                });
            }
        };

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

        if parsed.is_https {
            #[cfg(feature = "tls")]
            {
                let mut tls_stream = self.wrap_tls(parsed, stream)?;
                tls_stream
                    .write_all(req.as_bytes())
                    .and_then(|()| tls_stream.write_all(body))
                    .and_then(|()| tls_stream.flush())
                    .map_err(|source| ClientError::Io {
                        url: self.url.clone(),
                        source,
                    })?;
                return self.read_response(tls_stream);
            }
            #[cfg(not(feature = "tls"))]
            {
                return Err(ClientError::InvalidUrl(
                    "https:// requires the 'tls' feature".into(),
                ));
            }
        }

        let mut stream = stream;
        stream
            .write_all(req.as_bytes())
            .and_then(|()| stream.write_all(body))
            .and_then(|()| stream.flush())
            .map_err(|source| ClientError::Io {
                url: self.url.clone(),
                source,
            })?;
        self.read_response(stream)
    }

    #[cfg(feature = "tls")]
    fn wrap_tls(
        &self,
        parsed: &ParsedUrl,
        stream: TcpStream,
    ) -> Result<rustls::StreamOwned<rustls::ClientConnection, TcpStream>, ClientError> {
        use std::sync::Arc;

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let builder = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| ClientError::Tls(format!("TLS 1.3 setup failed: {e}")))?;

        let mut config = if let Some(pin) = &self.pinned {
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(PinnedCertVerifier {
                    pin: pin.clone(),
                    provider,
                }))
                .with_no_client_auth()
        } else {
            let mut roots = rustls::RootCertStore::empty();
            for cert in &self.root_certs {
                roots
                    .add(cert.clone())
                    .map_err(|e| ClientError::Tls(format!("invalid root certificate: {e}")))?;
            }
            #[cfg(feature = "tls-native-roots")]
            if self.use_native_roots {
                let loaded = rustls_native_certs::load_native_certs();
                let (added, _ignored) = roots.add_parsable_certificates(loaded.certs);
                if added == 0 && !loaded.errors.is_empty() {
                    return Err(ClientError::Tls(format!(
                        "failed to load native root certificates: {}",
                        loaded.errors[0]
                    )));
                }
            }
            #[cfg(feature = "tls-webpki-roots")]
            if self.use_webpki_roots {
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            }
            if roots.is_empty() {
                return Err(ClientError::Tls(
                    "https:// requires .pinned(...), .root_cert_pem(...)/.root_cert_der(...), .with_native_roots(), or .with_webpki_roots()".into(),
                ));
            }
            builder.with_root_certificates(roots).with_no_client_auth()
        };
        config.alpn_protocols = vec![b"http/1.1".to_vec()];

        let sni = self
            .tls_server_name
            .as_deref()
            .unwrap_or(parsed.host.as_str())
            .to_owned();
        let server_name = rustls::pki_types::ServerName::try_from(sni)
            .map_err(|_| ClientError::Tls("invalid TLS server name".into()))?;
        let conn = rustls::ClientConnection::new(Arc::new(config), server_name)
            .map_err(|e| ClientError::Tls(format!("TLS client init failed: {e}")))?;
        Ok(rustls::StreamOwned::new(conn, stream))
    }
}

/// Vérificateur `rustls` par épinglage d'empreinte SHA-256
/// ([`crate::auth::PinnedServer`]) — TLS 1.3 uniquement.
///
/// Ne contourne jamais la cryptographie du handshake : l'empreinte du
/// certificat feuille est comparée en temps constant **et** la signature
/// TLS 1.3 est vérifiée avec les algorithmes `ring`.
#[cfg(feature = "tls")]
#[derive(Debug)]
struct PinnedCertVerifier {
    pin: crate::auth::PinnedServer,
    provider: std::sync::Arc<rustls::crypto::CryptoProvider>,
}

#[cfg(feature = "tls")]
impl rustls::client::danger::ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let observed = crate::tls::CertificateFingerprint::of_der(end_entity.as_ref()).to_hex();
        self.pin
            .verify(&observed)
            .map_err(|_| rustls::Error::General("certificate fingerprint mismatch".into()))?;
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::PeerIncompatible(
            rustls::PeerIncompatible::Tls12NotOfferedOrEnabled,
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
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
    is_https: bool,
    host: String,
    port: u16,
    host_header: String,
    path: String,
}

fn parse_http_url(url: &str) -> Result<ParsedUrl, ClientError> {
    let (is_https, default_port, rest) = if let Some(rest) = url.strip_prefix("http://") {
        (false, 80u16, rest)
    } else if let Some(rest) = url.strip_prefix("https://") {
        #[cfg(not(feature = "tls"))]
        {
            let _ = rest;
            return Err(ClientError::InvalidUrl(
                "https:// requires the 'tls' feature".into(),
            ));
        }
        #[cfg(feature = "tls")]
        (true, 443u16, rest)
    } else {
        return Err(ClientError::InvalidUrl(format!(
            "expected http:// or https:// URL, got '{url}'"
        )));
    };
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
            None => default_port,
        };
        (host, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| ClientError::InvalidUrl(format!("invalid port '{p}'")))?;
        (h.to_owned(), port)
    } else {
        (authority.to_owned(), default_port)
    };
    Ok(ParsedUrl {
        is_https,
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
    fn une_reponse_trop_grande_est_refusee() {
        let client = Client::new("http://127.0.0.1:1/mcp").max_response_bytes(8);
        assert_eq!(client.read_response(&b"12345678"[..]).unwrap(), b"12345678");
        let err = client.read_response(&b"123456789"[..]).unwrap_err();
        assert!(matches!(err, ClientError::InvalidResponse(_)), "{err}");
    }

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

    #[cfg(not(feature = "tls"))]
    #[test]
    fn https_url_rejected_without_tls_feature() {
        let client = Client::new("https://127.0.0.1:23081/mcp");
        let err = client.discover().unwrap_err();
        assert!(matches!(err, ClientError::InvalidUrl(_)), "got {err:?}");
    }

    #[cfg(feature = "tls")]
    #[test]
    fn https_requires_pin_or_root_cert() {
        let tls = crate::tls::TlsConfig::self_signed_ephemeral("localhost").expect("tls");
        let bound = ServerBuilder::new("tls-fail-closed", "1.0.0")
            .tls(tls)
            .bind("127.0.0.1:0")
            .expect("bind");
        let addr = bound.local_addr().expect("addr");
        let handle = bound.handle();
        let srv = std::thread::spawn(move || {
            let _ = bound.serve();
        });

        let client = Client::new(format!("https://{addr}/mcp"));
        let err = client.discover().unwrap_err();
        assert!(matches!(err, ClientError::Tls(_)), "got {err:?}");

        handle.shutdown();
        let _ = srv.join();
    }

    #[cfg(feature = "tls")]
    #[test]
    fn https_roundtrip_with_pinned_server_and_sse_progress() {
        let tls = crate::tls::TlsConfig::self_signed_ephemeral("localhost").expect("tls");
        let bound = ServerBuilder::new("tls-client-srv", "1.0.0")
            .tool("echo", "Echoes input", |args| {
                Ok(json!({ "echoed": args["msg"].as_str().unwrap_or("") }))
            })
            .tool("work", "Reports progress", |_args| {
                crate::progress::report(1.0, Some(1.0), Some("done"));
                Ok(json!({ "ok": true }))
            })
            .tls(tls)
            .bind("127.0.0.1:0")
            .expect("bind");
        let addr = bound.local_addr().expect("addr");
        let fp = bound
            .certificate_fingerprint()
            .expect("fingerprint")
            .to_hex();
        let handle = bound.handle();
        let srv = std::thread::spawn(move || {
            let _ = bound.serve();
        });

        let pin = crate::auth::PinnedServer::new(&fp).expect("pin");
        let client = Client::new(format!("https://{addr}/mcp")).pinned(pin);

        let echoed = client
            .call_tool("echo", json!({ "msg": "salut tls" }))
            .expect("https echo ok");
        assert_eq!(echoed, json!({ "echoed": "salut tls" }));

        let mut events = Vec::new();
        let res = client
            .call_tool_with_progress("work", json!({}), |ev| events.push(ev))
            .expect("https progress ok");
        assert_eq!(res, json!({ "ok": true }));
        assert_eq!(events.len(), 1);

        // Mauvaise empreinte → refusé au handshake TLS.
        let other = crate::tls::TlsConfig::self_signed_ephemeral("localhost").expect("other");
        let bad_pin =
            crate::auth::PinnedServer::new(&other.fingerprint().to_hex()).expect("bad pin");
        let bad_client = Client::new(format!("https://{addr}/mcp")).pinned(bad_pin);
        assert!(bad_client.discover().is_err());

        handle.shutdown();
        let _ = srv.join();
    }

    #[cfg(feature = "tls")]
    #[test]
    fn https_roundtrip_with_root_cert_der_and_server_name() {
        let tls = crate::tls::TlsConfig::self_signed_ephemeral("localhost").expect("tls");
        let cert_der = tls.certificate_der().to_vec();
        let bound = ServerBuilder::new("tls-root-srv", "1.0.0")
            .tool("ping", "Ping", |_args| Ok(json!({ "pong": true })))
            .tls(tls)
            .bind("127.0.0.1:0")
            .expect("bind");
        let addr = bound.local_addr().expect("addr");
        let handle = bound.handle();
        let srv = std::thread::spawn(move || {
            let _ = bound.serve();
        });

        assert!(
            Client::new(format!("https://{addr}/mcp"))
                .root_cert_der(Vec::new())
                .is_err()
        );
        assert!(
            Client::new(format!("https://{addr}/mcp"))
                .root_cert_pem(b"not a pem")
                .is_err()
        );

        let client = Client::new(format!("https://{addr}/mcp"))
            .root_cert_der(cert_der)
            .expect("root der")
            .tls_server_name("localhost");
        let pong = client.call_tool("ping", json!({})).expect("ping ok");
        assert_eq!(pong, json!({ "pong": true }));

        handle.shutdown();
        let _ = srv.join();
    }

    #[cfg(feature = "tls")]
    #[test]
    fn gateway_bind_tls_serves_dynamic_tools_over_https() {
        let gw = crate::gateway::Gateway::shared(ServerBuilder::new("gw-tls", "1.0.0").tool(
            "ping",
            "Ping",
            |_args| Ok(json!({ "pong": true })),
        ));
        let tls = crate::tls::TlsConfig::self_signed_ephemeral("localhost").expect("tls");
        let server = gw.bind_tls("127.0.0.1:0", tls).expect("bind_tls");
        let addr = server.local_addr().expect("addr");
        let fp = server
            .certificate_fingerprint()
            .expect("gateway fingerprint")
            .to_hex();
        let handle = server.handle();
        let srv = std::thread::spawn(move || {
            let _ = server.serve();
        });

        let pin = crate::auth::PinnedServer::new(&fp).expect("pin");
        let client = Client::new(format!("https://{addr}/mcp")).pinned(pin);

        assert_eq!(
            client.call_tool("ping", json!({})).expect("ping"),
            json!({ "pong": true })
        );

        // Ajout d'un outil à chaud → immédiatement visible en HTTPS.
        gw.edit(|b| {
            b.tool("dynamic", "Outil ajouté à chaud", |args| {
                Ok(json!({ "v": args["v"] }))
            })
        });
        assert_eq!(
            client
                .call_tool("dynamic", json!({ "v": 42 }))
                .expect("dynamic"),
            json!({ "v": 42 })
        );

        handle.shutdown();
        let _ = srv.join();
    }

    #[cfg(feature = "tls-webpki-roots")]
    #[test]
    fn with_webpki_roots_rejects_self_signed_and_combines_with_custom_root() {
        let tls = crate::tls::TlsConfig::self_signed_ephemeral("localhost").expect("tls");
        let cert_der = tls.certificate_der().to_vec();
        let bound = ServerBuilder::new("tls-webpki-srv", "1.0.0")
            .tool("ping", "Ping", |_args| Ok(json!({ "pong": true })))
            .tls(tls)
            .bind("127.0.0.1:0")
            .expect("bind");
        let addr = bound.local_addr().expect("addr");
        let handle = bound.handle();
        let srv = std::thread::spawn(move || {
            let _ = bound.serve();
        });

        // Un certificat auto-signé n'est pas signé par Mozilla → refusé au handshake.
        let untrusted = Client::new(format!("https://{addr}/mcp"))
            .with_webpki_roots()
            .tls_server_name("localhost");
        let err = untrusted.discover().unwrap_err();
        assert!(matches!(err, ClientError::Io { .. }), "got {err:?}");

        // Combiné avec `.root_cert_der(...)` → accepté.
        let trusted = Client::new(format!("https://{addr}/mcp"))
            .with_webpki_roots()
            .root_cert_der(cert_der)
            .expect("root der")
            .tls_server_name("localhost");
        assert_eq!(
            trusted.call_tool("ping", json!({})).expect("ping"),
            json!({ "pong": true })
        );

        handle.shutdown();
        let _ = srv.join();
    }

    #[cfg(feature = "tls-native-roots")]
    #[test]
    fn with_native_roots_rejects_self_signed_and_combines_with_custom_root() {
        let tls = crate::tls::TlsConfig::self_signed_ephemeral("localhost").expect("tls");
        let cert_der = tls.certificate_der().to_vec();
        let bound = ServerBuilder::new("tls-native-srv", "1.0.0")
            .tool("ping", "Ping", |_args| Ok(json!({ "pong": true })))
            .tls(tls)
            .bind("127.0.0.1:0")
            .expect("bind");
        let addr = bound.local_addr().expect("addr");
        let handle = bound.handle();
        let srv = std::thread::spawn(move || {
            let _ = bound.serve();
        });

        let untrusted = Client::new(format!("https://{addr}/mcp"))
            .with_native_roots()
            .tls_server_name("localhost");
        let err = untrusted.discover().unwrap_err();
        assert!(matches!(err, ClientError::Io { .. }), "got {err:?}");

        let trusted = Client::new(format!("https://{addr}/mcp"))
            .with_native_roots()
            .root_cert_der(cert_der)
            .expect("root der")
            .tls_server_name("localhost");
        assert_eq!(
            trusted.call_tool("ping", json!({})).expect("ping"),
            json!({ "pong": true })
        );

        handle.shutdown();
        let _ = srv.join();
    }
}
