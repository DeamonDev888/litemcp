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
//! [`Client::legacy`] parle aux serveurs des révisions précédentes (handshake
//! `initialize`, `Mcp-Session-Id`) ; [`Client::keep_alive`] réutilise la
//! connexion ; [`Client::total_timeout`] borne la durée d'un appel entier.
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
use std::io::{BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::protocol::{
    LEGACY_PROTOCOL_VERSION, META_CLIENT_CAPABILITIES, META_PROGRESS_TOKEN, META_PROTOCOL_VERSION,
    NOTIFICATION_PROGRESS, PROTOCOL_VERSION, encode_base64,
};

mod wire;
use wire::{Channel, Connection, ParsedUrl, ReadError, Response, SseParser, Timed, parse_http_url};

/// Erreurs renvoyées par [`Client`].
#[derive(Debug)]
pub enum ClientError {
    /// URL invalide ou schéma non supporté (`http://`, ou `https://` avec la feature `tls`).
    InvalidUrl(String),
    /// En-tête refusé avant tout envoi : nom ou valeur interdits (retour à la
    /// ligne, caractère de contrôle), ou en-tête réservé au transport.
    InvalidHeader(String),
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
            Self::InvalidHeader(msg) => write!(f, "litemcp client: invalid header: {msg}"),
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

/// Session ouverte par `initialize` ([`Client::legacy`]).
#[derive(Clone)]
struct Session {
    id: Option<String>,
    version: String,
    /// Résultat d'`initialize`, rendu par [`Client::discover`].
    server: Value,
}

/// En-têtes posés par le transport : les laisser redéfinir désynchroniserait
/// la requête.
const RESERVED_HEADERS: [&str; 5] = [
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "content-type",
];

/// Borne par défaut d'une réponse lue par [`Client`].
const DEFAULT_MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// Client HTTP/1.1 (et HTTPS/TLS 1.3 avec la feature `tls`) synchrone parlant
/// MCP `2026-07-28` en profil strict (ou une révision à `initialize`, voir
/// [`Client::legacy`]).
pub struct Client {
    url: String,
    bearer: Option<String>,
    headers: Vec<(String, String)>,
    connect_timeout: Duration,
    read_timeout: Duration,
    total_timeout: Option<Duration>,
    legacy: bool,
    session: Mutex<Option<Session>>,
    keep_alive: bool,
    idle: Mutex<Option<Connection>>,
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
            headers: Vec::new(),
            connect_timeout: Duration::from_secs(5),
            read_timeout: Duration::from_secs(60),
            total_timeout: None,
            legacy: false,
            session: Mutex::new(None),
            keep_alive: false,
            idle: Mutex::new(None),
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

    /// Ajoute un en-tête à chaque requête (même nom : le dernier l'emporte ;
    /// `Authorization` remplace [`Client::bearer`]). Un nom ou une valeur
    /// invalide, ou un en-tête réservé au transport (`Host`, `Content-Length`…),
    /// fait échouer l'appel avec [`ClientError::InvalidHeader`], sans rien envoyer.
    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let name = name.into();
        self.headers.retain(|(n, _)| !n.eq_ignore_ascii_case(&name));
        self.headers.push((name, value.into()));
        self
    }

    /// Parle aux serveurs des révisions antérieures : `initialize` au premier
    /// appel, puis `Mcp-Session-Id` et la version négociée sur chaque requête.
    /// Une session oubliée par le serveur (`404`) est rouverte une fois.
    #[must_use]
    pub fn legacy(mut self, legacy: bool) -> Self {
        self.legacy = legacy;
        self
    }

    /// Garde la connexion ouverte entre deux appels (défaut : non). Une requête
    /// n'est jamais rejouée : si le serveur ferme la connexion à l'instant même
    /// de l'envoi, l'appel échoue avec [`ClientError::Io`].
    #[must_use]
    pub fn keep_alive(mut self, keep_alive: bool) -> Self {
        self.keep_alive = keep_alive;
        self
    }

    /// Borne la durée **totale** d'un appel, connexion comprise (défaut :
    /// aucune) — [`Client::read_timeout`] ne borne que l'inactivité.
    #[must_use]
    pub fn total_timeout(mut self, timeout: Duration) -> Self {
        self.total_timeout = Some(timeout);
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

    /// Appelle `server/discover` ; avec [`Client::legacy`], rend le résultat
    /// d'`initialize`.
    pub fn discover(&self) -> Result<Value, ClientError> {
        if self.legacy {
            let deadline = self.deadline();
            return Ok(self.session(&parse_http_url(&self.url)?, deadline)?.server);
        }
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
        unwrap_tool_result(name, &result)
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
        let result = self.request(
            "tools/call",
            Some(name),
            json!({
                "name": name,
                "arguments": arguments,
            }),
            Some(&mut on_progress),
        )?;
        unwrap_tool_result(name, &result)
    }

    /// Envoie un appel JSON-RPC MCP arbitraire et renvoie le champ `result`.
    pub fn call_raw(
        &self,
        method: &str,
        mcp_name: Option<&str>,
        params: Value,
    ) -> Result<Value, ClientError> {
        self.request(method, mcp_name, params, None)
    }

    fn deadline(&self) -> Option<Instant> {
        self.total_timeout
            .and_then(|total| Instant::now().checked_add(total))
    }

    fn io(&self, source: std::io::Error) -> ClientError {
        ClientError::Io {
            url: self.url.clone(),
            source,
        }
    }

    fn read_error(&self, error: ReadError) -> ClientError {
        match error {
            ReadError::Io(source) => self.io(source),
            ReadError::Invalid(message) => ClientError::InvalidResponse(message),
        }
    }

    fn request(
        &self,
        method: &str,
        mcp_name: Option<&str>,
        params: Value,
        on_progress: Option<&mut dyn FnMut(Value)>,
    ) -> Result<Value, ClientError> {
        let parsed = parse_http_url(&self.url)?;
        let deadline = self.deadline();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut params = match params {
            Value::Object(params) => params,
            _ => serde_json::Map::new(),
        };
        let mut meta = serde_json::Map::new();
        if !self.legacy {
            meta.insert(META_PROTOCOL_VERSION.to_owned(), json!(PROTOCOL_VERSION));
            meta.insert(META_CLIENT_CAPABILITIES.to_owned(), json!({}));
        }
        if on_progress.is_some() {
            let token = format!("litemcp-prog-{id}");
            meta.insert(META_PROGRESS_TOKEN.to_owned(), json!(token));
        }
        if !meta.is_empty() {
            params
                .entry("_meta".to_owned())
                .or_insert(Value::Object(meta));
        }
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let mut ignore = |_| {};
        let on_progress = on_progress.unwrap_or(&mut ignore);
        if !self.legacy {
            return self
                .post(&parsed, deadline, mcp_name, &message, None, on_progress)
                .map(|(result, _)| result);
        }
        let session = self.session(&parsed, deadline)?;
        match self.post(
            &parsed,
            deadline,
            None,
            &message,
            Some(&session),
            on_progress,
        ) {
            // Session inconnue du serveur : la requête n'a pas été traitée.
            Err(ClientError::HttpStatus { status: 404, .. }) if session.id.is_some() => {
                let mut current = lock(&self.session);
                if current.as_ref().is_some_and(|s| s.id == session.id) {
                    *current = None;
                }
                drop(current);
                let session = self.session(&parsed, deadline)?;
                self.post(
                    &parsed,
                    deadline,
                    None,
                    &message,
                    Some(&session),
                    on_progress,
                )
            }
            other => other,
        }
        .map(|(result, _)| result)
    }

    /// Session `initialize` en cours, ouverte au besoin. Le verrou est tenu
    /// pendant l'ouverture : deux appels simultanés n'en créent qu'une.
    fn session(
        &self,
        parsed: &ParsedUrl,
        deadline: Option<Instant>,
    ) -> Result<Session, ClientError> {
        let mut current = lock(&self.session);
        if let Some(session) = current.as_ref() {
            return Ok(session.clone());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let initialize = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "protocolVersion": LEGACY_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "litemcp", "version": env!("CARGO_PKG_VERSION") },
            },
        });
        let (server, session_id) =
            self.post(parsed, deadline, None, &initialize, None, &mut |_| {})?;
        let session = Session {
            id: session_id,
            version: server
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(LEGACY_PROTOCOL_VERSION)
                .to_owned(),
            server,
        };
        let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        self.post(
            parsed,
            deadline,
            None,
            &initialized,
            Some(&session),
            &mut |_| {},
        )?;
        *current = Some(session.clone());
        Ok(session)
    }

    /// Un échange HTTP. Rend `result` et l'éventuel `Mcp-Session-Id` ; une
    /// notification (message sans `id`) rend `null`.
    fn post(
        &self,
        parsed: &ParsedUrl,
        deadline: Option<Instant>,
        mcp_name: Option<&str>,
        message: &Value,
        session: Option<&Session>,
        on_progress: &mut dyn FnMut(Value),
    ) -> Result<(Value, Option<String>), ClientError> {
        let body =
            serde_json::to_vec(message).map_err(|e| ClientError::InvalidResponse(e.to_string()))?;
        let head = self.request_head(parsed, mcp_name, message, session, body.len())?;

        let kept = lock(&self.idle).take();
        let mut connection = match kept.and_then(|mut c| wire::is_idle(&mut c).then_some(c)) {
            Some(mut connection) => {
                connection.get_mut().socket().deadline = deadline;
                connection
            }
            None => self.connect(parsed, deadline)?,
        };
        let channel = connection.get_mut();
        channel
            .write_all(head.as_bytes())
            .and_then(|()| channel.write_all(&body))
            .and_then(|()| channel.flush())
            .map_err(|source| self.io(source))?;

        let mut response = Response::read_head(&mut connection, self.max_response_bytes)
            .map_err(|e| self.read_error(e))?;
        let session_id = response.session_id.take();
        if !(200..300).contains(&response.status) {
            let body = response.body().map_err(|e| self.read_error(e))?;
            return Err(ClientError::HttpStatus {
                status: response.status,
                body: String::from_utf8_lossy(&body).chars().take(300).collect(),
            });
        }
        let Some(id) = message.get("id") else {
            // Notification acceptée. Un `202` sans longueur n'aurait pour fin que la
            // fermeture : inutile d'attendre un corps dont rien n'est lu.
            return Ok((Value::Null, session_id));
        };

        let envelope = if response.content_type.contains("text/event-stream") {
            self.read_events(&mut response, id, on_progress)?
        } else {
            let body = response.body().map_err(|e| self.read_error(e))?;
            serde_json::from_slice(&body)
                .map_err(|e| ClientError::InvalidResponse(e.to_string()))?
        };
        if self.keep_alive && response.reusable() {
            *lock(&self.idle) = Some(connection);
        }

        if let Some(err) = envelope.get("error") {
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| err.to_string(), str::to_owned);
            return Err(ClientError::JsonRpc { code, message });
        }
        let result = envelope.get("result").cloned().unwrap_or(Value::Null);
        Ok((result, session_id))
    }

    /// Suit un flux SSE jusqu'à la réponse à `id` : un serveur qui garde le
    /// flux ouvert ensuite ne retient pas l'appelant.
    fn read_events(
        &self,
        response: &mut Response<'_, Connection>,
        id: &Value,
        on_progress: &mut dyn FnMut(Value),
    ) -> Result<Value, ClientError> {
        let mut parser = SseParser::default();
        loop {
            let block = response.block().map_err(|e| self.read_error(e))?;
            let ended = block.is_none();
            let events = match block {
                Some(bytes) => parser.push(&bytes),
                None => parser.finish().into_iter().collect(),
            };
            for event in events {
                let Ok(event) = serde_json::from_str::<Value>(&event) else {
                    continue;
                };
                match event.get("method").and_then(Value::as_str) {
                    Some(NOTIFICATION_PROGRESS) => {
                        if let Some(params) = event.get("params") {
                            on_progress(params.clone());
                        }
                    }
                    Some(_) => {} // autre message du serveur, pas notre réponse
                    None if event.get("id") == Some(id)
                        || (event.get("error").is_some()
                            && event.get("id").is_none_or(Value::is_null)) =>
                    {
                        return Ok(event);
                    }
                    None => {}
                }
            }
            if ended {
                return Err(ClientError::InvalidResponse(
                    "SSE stream ended without JSON-RPC response".into(),
                ));
            }
        }
    }

    fn request_head(
        &self,
        parsed: &ParsedUrl,
        mcp_name: Option<&str>,
        message: &Value,
        session: Option<&Session>,
        body_len: usize,
    ) -> Result<String, ClientError> {
        let method = message["method"].as_str().unwrap_or_default();
        let streams = self.legacy || message.pointer("/params/_meta/progressToken").is_some();
        let mut headers: Vec<(&str, String)> = vec![
            ("Host", parsed.host_header.clone()),
            ("Content-Type", "application/json".into()),
            (
                "Accept",
                if streams {
                    "text/event-stream, application/json".into()
                } else {
                    "application/json".into()
                },
            ),
        ];
        if self.legacy {
            if let Some(session) = session {
                headers.push(("MCP-Protocol-Version", session.version.clone()));
                if let Some(id) = &session.id {
                    headers.push(("Mcp-Session-Id", id.clone()));
                }
            }
        } else {
            headers.push(("MCP-Protocol-Version", PROTOCOL_VERSION.into()));
            headers.push(("Mcp-Method", method.to_owned()));
            if let Some(name) = mcp_name {
                headers.push(("Mcp-Name", encode_header_value(name)));
            }
        }
        if let Some(token) = &self.bearer {
            headers.push(("Authorization", format!("Bearer {token}")));
        }
        for (name, value) in &self.headers {
            if RESERVED_HEADERS
                .iter()
                .any(|r| name.eq_ignore_ascii_case(r))
            {
                return Err(ClientError::InvalidHeader(format!("'{name}' is reserved")));
            }
            headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
            headers.push((name, value.clone()));
        }

        let mut head = format!("POST {} HTTP/1.1\r\n", parsed.path);
        for (name, value) in &headers {
            // La valeur n'est jamais citée dans l'erreur : ce peut être un secret.
            let token = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
            if name.is_empty() || !name.chars().all(token) {
                return Err(ClientError::InvalidHeader(format!("bad name {name:?}")));
            }
            if value.chars().any(|c| c.is_control() && c != '\t') {
                return Err(ClientError::InvalidHeader(format!(
                    "'{name}' contains a control character"
                )));
            }
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        let connection = if self.keep_alive {
            "keep-alive"
        } else {
            "close"
        };
        head.push_str(&format!(
            "Content-Length: {body_len}\r\nConnection: {connection}\r\n\r\n"
        ));
        Ok(head)
    }

    fn connect(
        &self,
        parsed: &ParsedUrl,
        deadline: Option<Instant>,
    ) -> Result<Connection, ClientError> {
        let addrs: Vec<_> = (parsed.host.as_str(), parsed.port)
            .to_socket_addrs()
            .map_err(|source| self.io(source))?
            .collect();
        if addrs.is_empty() {
            return Err(ClientError::InvalidUrl(format!(
                "unable to resolve host '{}'",
                parsed.host
            )));
        }
        let mut last_err = std::io::Error::new(std::io::ErrorKind::NotConnected, "connect failed");
        for addr in addrs {
            let wait = match deadline.map(|d| d.saturating_duration_since(Instant::now())) {
                Some(left) if left.is_zero() => {
                    last_err =
                        std::io::Error::new(std::io::ErrorKind::TimedOut, "total timeout exceeded");
                    break;
                }
                Some(left) => left.min(self.connect_timeout),
                None => self.connect_timeout,
            };
            match TcpStream::connect_timeout(&addr, wait) {
                Ok(tcp) => {
                    // Requête écrite en deux fois : sans cela, Nagle retient la seconde.
                    let _ = tcp.set_nodelay(true);
                    let socket = Timed {
                        tcp,
                        read_timeout: self.read_timeout,
                        deadline,
                    };
                    return Ok(BufReader::new(self.secure(parsed, socket)?));
                }
                Err(e) => last_err = e,
            }
        }
        Err(self.io(last_err))
    }

    fn secure(&self, parsed: &ParsedUrl, socket: Timed) -> Result<Channel, ClientError> {
        if !parsed.is_https {
            return Ok(Channel::Plain(socket));
        }
        #[cfg(feature = "tls")]
        return self
            .wrap_tls(parsed, socket)
            .map(|tls| Channel::Tls(Box::new(tls)));
        #[cfg(not(feature = "tls"))]
        Err(ClientError::InvalidUrl(
            "https:// requires the 'tls' feature".into(),
        ))
    }

    #[cfg(feature = "tls")]
    fn wrap_tls(
        &self,
        parsed: &ParsedUrl,
        stream: Timed,
    ) -> Result<rustls::StreamOwned<rustls::ClientConnection, Timed>, ClientError> {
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

fn unwrap_tool_result(name: &str, result: &Value) -> Result<Value, ClientError> {
    let payload = extract_tool_payload(result);
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return Err(ClientError::ToolError {
            tool: name.to_owned(),
            payload,
        });
    }
    Ok(payload)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Valeur de `Mcp-Name` : telle quelle si elle est en ASCII visible, sinon sous
/// la sentinelle `=?base64?…?=` (SEP-2243) — un nom accentué passe, un retour à
/// la ligne ne peut pas ajouter d'en-tête.
fn encode_header_value(value: &str) -> String {
    let plain = value.bytes().all(|b| (0x20..0x7f).contains(&b))
        && value.trim() == value
        && !value.starts_with("=?");
    if plain {
        value.to_owned()
    } else {
        format!("=?base64?{}?=", encode_base64(value.as_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ToolError;
    use crate::server::ServerBuilder;

    /// Serveur factice : une fermeture par connexion acceptée, dans l'ordre.
    fn scripted(
        steps: Vec<Box<dyn FnOnce(TcpStream) + Send>>,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for step in steps {
                step(listener.accept().unwrap().0);
            }
        });
        (url, server)
    }

    fn read_request(stream: &mut TcpStream) -> String {
        use std::io::{BufRead, Read};
        let mut reader = BufReader::new(stream);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut head).unwrap(), 0, "{head}");
        }
        let length = head
            .lines()
            .find_map(|l| l.strip_prefix("Content-Length: "))
            .unwrap();
        let mut body = vec![0; length.parse().unwrap()];
        reader.read_exact(&mut body).unwrap();
        head + &String::from_utf8(body).unwrap()
    }

    #[test]
    fn un_retour_a_la_ligne_n_ajoute_jamais_d_en_tete() {
        let inject = "x\r\nX-Pirate: 1";
        let url = "http://127.0.0.1:1/mcp";
        let refused = [
            Client::new(url).bearer(inject),
            Client::new(url).header("X-A", inject),
            Client::new(url).header("X-A\r\nX-B", "1"),
            Client::new(url).header("Content-Length", "0"),
        ];
        for client in refused {
            let err = client.discover().unwrap_err();
            assert!(matches!(err, ClientError::InvalidHeader(_)), "{err}");
            assert!(!err.to_string().contains("Pirate"), "{err}");
        }
        let err = Client::new(format!("{url}\r\nX-Pirate: 1")).discover();
        assert!(matches!(err, Err(ClientError::InvalidUrl(_))));
        let err = Client::new(url).call_raw(inject, None, json!({}));
        assert!(matches!(err, Err(ClientError::InvalidHeader(_))));
        assert_eq!(encode_header_value("outil"), "outil");
        assert_eq!(encode_header_value("é"), "=?base64?w6k=?=");
        assert!(!encode_header_value(inject).contains('\r'));
    }

    #[test]
    fn un_outil_au_nom_accentue_s_appelle() {
        let bound = ServerBuilder::new("test-accent-srv", "1.0.0")
            .tool("écho", "Nom non ASCII", |_args| Ok(json!({ "ok": true })))
            .bind("127.0.0.1:0")
            .unwrap();
        let client = Client::new(format!("http://{}/mcp", bound.local_addr().unwrap()));
        let handle = bound.handle();
        let srv = std::thread::spawn(move || drop(bound.serve()));
        let result = client.call_tool("écho", json!({}));
        handle.shutdown();
        let _ = srv.join();
        assert_eq!(result.unwrap(), json!({ "ok": true }));
    }

    #[test]
    fn le_progres_arrive_avant_la_fin_et_la_reponse_n_attend_pas_la_fermeture() {
        let (seen, wait_seen) = std::sync::mpsc::channel::<()>();
        let (done, wait_done) = std::sync::mpsc::channel::<()>();
        let (url, server) = scripted(vec![Box::new(move |mut stream: TcpStream| {
            read_request(&mut stream);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n\
                      data: {\"method\":\"notifications/progress\",\ndata: \"params\":{\"progress\":1}}\n\n",
                )
                .unwrap();
            // Le client doit avoir vu le progrès AVANT que la suite soit écrite.
            wait_seen.recv_timeout(Duration::from_secs(10)).unwrap();
            stream
                .write_all(
                    b"data: {\"id\":77,\"result\":{}}\n\ndata: {\"id\":1,\"result\":{\"structuredContent\":5}}\n\n",
                )
                .unwrap();
            // Flux laissé ouvert : le client répond quand même.
            wait_done.recv_timeout(Duration::from_secs(10)).unwrap();
        })]);
        let client = Client::new(url).total_timeout(Duration::from_secs(10));
        let result = client.call_tool_with_progress("t", json!({}), |params| {
            assert_eq!(params, json!({ "progress": 1 }));
            seen.send(()).unwrap();
        });
        assert_eq!(result.unwrap(), json!(5));
        done.send(()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn le_delai_total_coupe_un_serveur_au_compte_gouttes() {
        let (url, server) = scripted(vec![Box::new(|mut stream: TcpStream| {
            read_request(&mut stream);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n");
            while stream.write_all(b" ").is_ok() {
                std::thread::sleep(Duration::from_millis(30));
            }
        })]);
        let started = Instant::now();
        let err = Client::new(url)
            .total_timeout(Duration::from_millis(400))
            .discover()
            .unwrap_err();
        assert!(matches!(err, ClientError::Io { .. }), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
        server.join().unwrap();
    }

    #[test]
    fn la_connexion_gardee_sert_aux_appels_suivants_et_se_rouvre_si_fermee() {
        let answer = |stream: &mut TcpStream, id: u64| {
            assert!(read_request(stream).contains("Connection: keep-alive"));
            let body = format!("{{\"id\":{id},\"result\":{id}}}");
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        };
        let (closed, wait_closed) = std::sync::mpsc::channel::<()>();
        let (url, server) = scripted(vec![
            Box::new(move |mut stream: TcpStream| {
                answer(&mut stream, 1);
                answer(&mut stream, 2);
                drop(stream);
                closed.send(()).unwrap();
            }),
            Box::new(move |mut stream: TcpStream| answer(&mut stream, 3)),
        ]);
        let client = Client::new(url).keep_alive(true);
        assert_eq!(client.discover().unwrap(), json!(1));
        assert_eq!(client.discover().unwrap(), json!(2));
        wait_closed.recv_timeout(Duration::from_secs(10)).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(client.discover().unwrap(), json!(3));
        server.join().unwrap();
    }

    #[test]
    fn le_profil_legacy_ouvre_une_session_et_la_rouvre_si_elle_est_oubliee() {
        fn step(
            expected: &'static str,
            session: Option<&'static str>,
            reply: String,
        ) -> Box<dyn FnOnce(TcpStream) + Send> {
            Box::new(move |mut stream: TcpStream| {
                let request = read_request(&mut stream);
                assert!(request.contains(expected), "{expected} : {request}");
                assert!(!request.contains("Mcp-Method"), "{request}");
                let sent = request
                    .lines()
                    .find_map(|line| line.strip_prefix("Mcp-Session-Id: "));
                assert_eq!(sent, session, "{request}");
                stream.write_all(reply.as_bytes()).unwrap();
            })
        }
        let open = |id: u64, session: &str| {
            let body = format!("{{\"id\":{id},\"result\":{{\"protocolVersion\":\"2025-06-18\"}}}}");
            format!(
                "HTTP/1.1 200 OK\r\nMcp-Session-Id: {session}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        };
        let accepted = || "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n".to_owned();
        let list = "\"tools/list\"";
        let (url, server) = scripted(vec![
            step("\"initialize\"", None, open(2, "un")),
            step("notifications/initialized", Some("un"), accepted()),
            step(
                list,
                Some("un"),
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into(),
            ),
            step("\"initialize\"", None, open(3, "deux")),
            step("notifications/initialized", Some("deux"), accepted()),
            step(
                "MCP-Protocol-Version: 2025-06-18",
                Some("deux"),
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: {\"id\":1,\"result\":7}\n\n".into(),
            ),
        ]);
        let client = Client::new(url).legacy(true);
        assert_eq!(client.list_tools().unwrap(), json!(7));
        server.join().unwrap();
    }

    #[test]
    fn le_profil_legacy_parle_a_un_serveur_litemcp_legacy() {
        let bound = ServerBuilder::new("test-legacy-srv", "1.0.0")
            .legacy(true)
            .tool("echo", "Echo", |args| Ok(args.clone()))
            .bind("127.0.0.1:0")
            .unwrap();
        let client =
            Client::new(format!("http://{}/mcp", bound.local_addr().unwrap())).legacy(true);
        let handle = bound.handle();
        let srv = std::thread::spawn(move || drop(bound.serve()));
        let server = client.discover();
        let echoed = client.call_tool("echo", json!({ "a": 1 }));
        handle.shutdown();
        let _ = srv.join();
        assert_eq!(server.unwrap()["serverInfo"]["name"], "test-legacy-srv");
        assert_eq!(echoed.unwrap(), json!({ "a": 1 }));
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
