//! Authentification par jeton porteur **Bearer** (RFC 6750), zéro dépendance.
//!
//! Complète [`crate::auth::sign`] (signature Ed25519 RFC 9421, recommandée pour
//! le durcissement maximal) pour les clients MCP qui ne savent émettre qu'un
//! en-tête `Authorization: Bearer <token>` (agents résidents, proxies, scripts
//! CLI, clients HTTP standards).
//!
//! # Garanties de sécurité
//!
//! * **Échec fermé** — un [`BearerVerifier`] vide refuse toutes les requêtes ;
//!   les en-têtes `Authorization` dupliqués sont refusés
//!   (`authorization_duplicate`) pour prévenir toute ambiguïté entre proxy et
//!   serveur.
//! * **Temps constant** — chaque jeton est comparé en temps constant sur
//!   l'ensemble des entrées enregistrées (sans sortie anticipée), ce qui évite
//!   les oracles temporels sur la position ou la longueur du jeton.
//! * **Entropie minimale** — [`MIN_TOKEN_LEN`] (24 octets) interdit les jetons
//!   trivials ou devinables dès la construction ; les octets blancs et de
//!   contrôle sont rejetés.
//! * **Zéro fuite de secret** — [`BearerToken`] et [`BearerVerifier`] masquent
//!   les jetons dans [`std::fmt::Debug`], n'exposent aucun accesseur vers le
//!   secret, ne mentionnent jamais le jeton dans [`AuthError`], et effacent le
//!   tampon mémoire à la destruction ([`Drop`]).
//! * **Défi HTTP honnête** — [`BearerVerifier`] annonce
//!   `WWW-Authenticate: Bearer realm="…"` sur `401 Unauthorized` et dans le
//!   document RFC 9728 (`bearer_methods_supported: ["header"]`).
//!
//! # Exemple
//!
//! ```
//! use litemcp::auth::bearer::{BearerToken, BearerVerifier};
//! use litemcp::auth::{ProofMethod, VerifiedRequest, Verifier};
//!
//! let jeton = BearerToken::new("agent-alpha", "tok_0123456789abcdef0123456789abcdef")
//!     .expect("jeton valide")
//!     .with_label("Agent Alpha")
//!     .with_rights(["market.read", "trade"]);
//!
//! let verificateur = BearerVerifier::new().with_token(jeton);
//!
//! let headers = [("Authorization", "Bearer tok_0123456789abcdef0123456789abcdef")];
//! let req = VerifiedRequest::new("POST", "/mcp", "127.0.0.1:23080", &headers, b"{}");
//! let ctx = verificateur.verify(&req).expect("jeton accepté");
//! assert_eq!(ctx.client(), "agent-alpha");
//! assert_eq!(ctx.label(), Some("Agent Alpha"));
//! assert!(ctx.has_right("trade"));
//! assert!(matches!(ctx.proof(), ProofMethod::Token { .. }));
//! ```

use crate::auth::{AuthContext, AuthError, ProofMethod, VerifiedRequest, Verifier};
use std::sync::atomic::{Ordering, compiler_fence};

/// Défi `WWW-Authenticate` par défaut d'un [`BearerVerifier`] (RFC 6750 §3).
pub const WWW_AUTHENTICATE_BEARER: &str = "Bearer realm=\"litemcp\"";

/// Longueur minimale d'un jeton porteur, en octets (192 bits si aléa ASCII).
///
/// Un jeton plus court est refusé dès la construction : un secret devinable
/// donne une fausse impression de sécurité.
pub const MIN_TOKEN_LEN: usize = 24;

/// Longueur maximale acceptée d'un jeton porteur sur le fil, en octets.
///
/// Empêche un attaquant d'envoyer un en-tête `Authorization` géant pour
/// amplifier le coût de la comparaison en temps constant.
pub const MAX_TOKEN_LEN: usize = 4096;

/// Émetteur (`iss`) par défaut inscrit dans [`ProofMethod::Token`].
pub const DEFAULT_ISSUER: &str = "litemcp";

/// Jeton porteur enregistré dans un [`BearerVerifier`].
///
/// Le secret est stocké en octets privés, jamais exposé en lecture ni dans
/// [`std::fmt::Debug`], et remis à zéro à la destruction ([`Drop`]).
pub struct BearerToken {
    client: String,
    label: Option<String>,
    issuer: String,
    rights: Vec<String>,
    secret: Vec<u8>,
}

impl BearerToken {
    /// Construit un jeton porteur associé à `client`.
    ///
    /// # Erreurs
    ///
    /// * `client_id_invalid` : `client` vide ou contenant un caractère de
    ///   contrôle ;
    /// * `token_too_short` : `token` comporte moins de [`MIN_TOKEN_LEN`] octets ;
    /// * `token_too_long` : `token` dépasse [`MAX_TOKEN_LEN`] octets ;
    /// * `token_malformed` : `token` contient un espace, un retour ligne ou un
    ///   caractère hors ASCII imprimable (`0x21..=0x7E`).
    pub fn new(client: impl Into<String>, token: impl Into<String>) -> Result<Self, AuthError> {
        let client = client.into();
        if client.is_empty()
            || client.len() > 128
            || client.chars().any(|c| c.is_control())
        {
            return Err(AuthError::new("client_id_invalid"));
        }
        let token = token.into();
        validate_token_bytes(token.as_bytes())?;
        Ok(Self {
            client,
            label: None,
            issuer: DEFAULT_ISSUER.to_string(),
            rights: Vec::new(),
            secret: token.into_bytes(),
        })
    }

    /// Libellé lisible (nom d'écran, nom d'agent) — informatif uniquement.
    #[must_use]
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Émetteur (`issuer`) reporté dans [`ProofMethod::Token`].
    #[must_use]
    pub fn with_issuer(mut self, issuer: impl Into<String>) -> Self {
        let issuer = issuer.into();
        if !issuer.is_empty() && !issuer.chars().any(|c| c.is_control()) {
            self.issuer = issuer;
        }
        self
    }

    /// Accorde un droit à ce jeton (idempotent).
    #[must_use]
    pub fn with_right(mut self, right: impl Into<String>) -> Self {
        self.insert_right(right.into());
        self
    }

    /// Accorde plusieurs droits à ce jeton (idempotent).
    #[must_use]
    pub fn with_rights<I, S>(mut self, rights: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for right in rights {
            self.insert_right(right.into());
        }
        self
    }

    fn insert_right(&mut self, right: String) {
        if let Err(at) = self.rights.binary_search(&right) {
            self.rights.insert(at, right);
        }
    }

    /// Identifiant du client associé à ce jeton.
    #[must_use]
    pub fn client(&self) -> &str {
        &self.client
    }

    /// Libellé lisible, s'il a été renseigné.
    #[must_use]
    pub fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    /// Émetteur reporté dans [`ProofMethod::Token`].
    #[must_use]
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// Droits associés à ce jeton (triés, dédoublonnés).
    #[must_use]
    pub fn rights(&self) -> &[String] {
        &self.rights
    }

    fn to_context(&self) -> AuthContext {
        let mut ctx = AuthContext::new(
            self.client.clone(),
            ProofMethod::Token {
                issuer: self.issuer.clone(),
            },
        )
        .with_rights(self.rights.iter().cloned());
        if let Some(ref label) = self.label {
            ctx = ctx.with_label(label.clone());
        }
        ctx
    }
}

impl Clone for BearerToken {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            label: self.label.clone(),
            issuer: self.issuer.clone(),
            rights: self.rights.clone(),
            secret: self.secret.clone(),
        }
    }
}

impl Drop for BearerToken {
    fn drop(&mut self) {
        self.secret.fill(0);
        compiler_fence(Ordering::SeqCst);
    }
}

impl std::fmt::Debug for BearerToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BearerToken")
            .field("client", &self.client)
            .field("label", &self.label)
            .field("issuer", &self.issuer)
            .field("rights", &self.rights)
            .field("secret", &"[REDACTED]")
            .finish()
    }
}

/// Vérificateur statique de jetons porteurs **Bearer** (RFC 6750).
///
/// Compare le jeton présenté en **temps constant** contre l'ensemble des
/// [`BearerToken`] enregistrés, sans sortie anticipée. Un vérificateur vide
/// refuse toutes les requêtes (échec fermé).
#[derive(Clone)]
pub struct BearerVerifier {
    tokens: Vec<BearerToken>,
    realm: String,
    challenge: String,
}

impl Default for BearerVerifier {
    fn default() -> Self {
        Self::new()
    }
}

impl BearerVerifier {
    /// Crée un vérificateur vide (échec fermé tant qu'aucun jeton n'est ajouté).
    #[must_use]
    pub fn new() -> Self {
        Self {
            tokens: Vec::new(),
            realm: "litemcp".to_string(),
            challenge: WWW_AUTHENTICATE_BEARER.to_string(),
        }
    }

    /// Raccourci pour un serveur à jeton unique.
    ///
    /// # Erreurs
    ///
    /// Voir [`BearerToken::new`].
    pub fn single(
        client: impl Into<String>,
        token: impl Into<String>,
    ) -> Result<Self, AuthError> {
        Ok(Self::new().with_token(BearerToken::new(client, token)?))
    }

    /// Charge un jeton unique depuis la variable d'environnement `env_var`.
    ///
    /// # Erreurs
    ///
    /// * `token_env_missing` si la variable est absente ou vide ;
    /// * sinon les erreurs de [`BearerToken::new`].
    pub fn from_env(client: impl Into<String>, env_var: &str) -> Result<Self, AuthError> {
        let value = std::env::var(env_var)
            .ok()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| AuthError::new("token_env_missing"))?;
        Self::single(client, value)
    }

    /// Enregistre un jeton supplémentaire.
    #[must_use]
    pub fn with_token(mut self, token: BearerToken) -> Self {
        self.tokens.push(token);
        self
    }

    /// Enregistre plusieurs jetons.
    #[must_use]
    pub fn with_tokens<I>(mut self, tokens: I) -> Self
    where
        I: IntoIterator<Item = BearerToken>,
    {
        self.tokens.extend(tokens);
        self
    }

    /// Personnalise le `realm` publié dans `WWW-Authenticate: Bearer realm="…"`.
    ///
    /// # Erreurs
    ///
    /// `realm_invalid` si `realm` est vide, dépasse 64 octets, ou contient des
    /// guillemets, antislashs ou caractères de contrôle.
    pub fn with_realm(mut self, realm: impl Into<String>) -> Result<Self, AuthError> {
        let realm = realm.into();
        if realm.is_empty()
            || realm.len() > 64
            || realm
                .bytes()
                .any(|b| !b.is_ascii_graphic() && b != b' ' || b == b'"' || b == b'\\')
        {
            return Err(AuthError::new("realm_invalid"));
        }
        self.challenge = format!("Bearer realm=\"{realm}\"");
        self.realm = realm;
        Ok(self)
    }

    /// Nombre de jetons enregistrés.
    #[must_use]
    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    /// Aucun jeton enregistré ? (le vérificateur refuse alors toute requête)
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    /// `realm` publié dans l'en-tête `WWW-Authenticate`.
    #[must_use]
    pub fn realm(&self) -> &str {
        &self.realm
    }
}

impl std::fmt::Debug for BearerVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BearerVerifier")
            .field("realm", &self.realm)
            .field("token_count", &self.tokens.len())
            .finish()
    }
}

impl Verifier for BearerVerifier {
    fn verify(&self, request: &VerifiedRequest<'_>) -> Result<AuthContext, AuthError> {
        let presented = extract_bearer(request)?;
        let presented_bytes = presented.as_bytes();
        if presented_bytes.len() < MIN_TOKEN_LEN || presented_bytes.len() > MAX_TOKEN_LEN {
            return Err(AuthError::new("bearer_token_invalid"));
        }
        // Parcours COMPLET de tous les jetons sans sortie anticipée : le temps
        // de réponse ne révèle ni le rang du jeton ni son existence.
        let mut matched_index: Option<usize> = None;
        for (idx, entry) in self.tokens.iter().enumerate() {
            if constant_time_eq(&entry.secret, presented_bytes) && matched_index.is_none() {
                matched_index = Some(idx);
            }
        }
        match matched_index {
            Some(idx) => Ok(self.tokens[idx].to_context()),
            None => Err(AuthError::new("bearer_token_invalid")),
        }
    }

    fn www_authenticate(&self) -> &str {
        &self.challenge
    }
}

/// Extrait le jeton brut d'un en-tête `Authorization: Bearer <token>` (RFC 6750).
///
/// Utile aux vérificateurs personnalisés (base de données, JWT, introspection
/// OAuth) qui veulent réutiliser le même durcissement :
///
/// * refus si l'en-tête `Authorization` est absent (`authorization_missing`) ;
/// * refus s'il apparaît plusieurs fois (`authorization_duplicate`) ;
/// * schéma `Bearer` insensible à la casse, suivi d'au moins un espace ASCII ;
/// * rejet des jetons vides, contenant des espaces internes ou des caractères
///   hors ASCII imprimable (`0x21..=0x7E`).
pub fn extract_bearer<'a>(request: &VerifiedRequest<'a>) -> Result<&'a str, AuthError> {
    let mut iter = request.header_values("authorization");
    let Some(raw) = iter.next() else {
        return Err(AuthError::new("authorization_missing"));
    };
    if iter.next().is_some() {
        return Err(AuthError::new("authorization_duplicate"));
    }
    let trimmed = raw.trim();
    let Some((scheme, rest)) = trimmed.split_once([' ', '\t']) else {
        return Err(AuthError::new("authorization_not_bearer"));
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(AuthError::new("authorization_not_bearer"));
    }
    let token = rest.trim_start_matches([' ', '\t']);
    if token.is_empty() || !token.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
        return Err(AuthError::new("bearer_token_malformed"));
    }
    Ok(token)
}

fn validate_token_bytes(bytes: &[u8]) -> Result<(), AuthError> {
    if bytes.len() < MIN_TOKEN_LEN {
        return Err(AuthError::new("token_too_short"));
    }
    if bytes.len() > MAX_TOKEN_LEN {
        return Err(AuthError::new("token_too_long"));
    }
    if !bytes.iter().all(|&b| (0x21..=0x7E).contains(&b)) {
        return Err(AuthError::new("token_malformed"));
    }
    Ok(())
}

/// Comparaison d'égalité en temps constant sur deux tranches d'octets.
///
/// Parcourt systématiquement tous les octets de `expected` même si les
/// longueurs diffèrent, afin de ne révéler ni la position d'un écart ni la
/// longueur exacte du secret par mesure temporelle.
fn constant_time_eq(expected: &[u8], presented: &[u8]) -> bool {
    let mut diff = expected.len() ^ presented.len();
    for (i, &exp) in expected.iter().enumerate() {
        let got = presented.get(i).copied().unwrap_or(0);
        diff |= usize::from(exp ^ got);
    }
    // Empêche le compilateur de court-circuiter la boucle sur `diff != 0`.
    compiler_fence(Ordering::SeqCst);
    diff == 0
}
