//! Transport du client : URL, connexion, lecture HTTP/1.1 incrémentale et SSE.
//!
//! La réponse est lue **au fil de l'eau** et s'arrête à la fin annoncée
//! (`Content-Length`, dernier morceau `chunked`) : aucune attente de la
//! fermeture, et les événements SSE sont rendus dès leur arrivée.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use super::ClientError;

/// Socket dont chaque lecture respecte le délai d'inactivité **et** l'échéance
/// totale de l'appel. Placé sous TLS : une lecture chiffrée peut en faire
/// plusieurs sur le socket, chacune est bornée.
pub(super) struct Timed {
    pub(super) tcp: TcpStream,
    pub(super) read_timeout: Duration,
    pub(super) deadline: Option<Instant>,
}

impl Timed {
    fn left(&self, idle: Duration) -> io::Result<Duration> {
        let Some(deadline) = self.deadline else {
            return Ok(idle);
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "total timeout exceeded",
            ));
        }
        Ok(left.min(idle))
    }
}

/// Délai d'écriture d'une requête.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

impl Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.tcp
            .set_read_timeout(Some(self.left(self.read_timeout)?))?;
        self.tcp.read(buf)
    }
}

impl Write for Timed {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tcp
            .set_write_timeout(Some(self.left(WRITE_TIMEOUT)?))?;
        self.tcp.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

/// Canal ouvert vers le serveur, clair ou TLS.
pub(super) enum Channel {
    Plain(Timed),
    #[cfg(feature = "tls")]
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, Timed>>),
}

impl Channel {
    pub(super) fn socket(&mut self) -> &mut Timed {
        match self {
            Self::Plain(timed) => timed,
            #[cfg(feature = "tls")]
            Self::Tls(tls) => &mut tls.sock,
        }
    }
}

impl Read for Channel {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(timed) => timed.read(buf),
            #[cfg(feature = "tls")]
            Self::Tls(tls) => tls.read(buf),
        }
    }
}

impl Write for Channel {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(timed) => timed.write(buf),
            #[cfg(feature = "tls")]
            Self::Tls(tls) => tls.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(timed) => timed.flush(),
            #[cfg(feature = "tls")]
            Self::Tls(tls) => tls.flush(),
        }
    }
}

/// Connexion réutilisable.
pub(super) type Connection = BufReader<Channel>;

/// La connexion gardée est-elle encore ouverte, sans octet en attente ? Une
/// requête n'est jamais **rejouée** (un outil peut avoir des effets) : c'est
/// avant l'envoi qu'il faut écarter une connexion fermée par le serveur.
pub(super) fn is_idle(connection: &mut Connection) -> bool {
    if !connection.buffer().is_empty() {
        return false;
    }
    let tcp = &connection.get_mut().socket().tcp;
    if tcp.set_nonblocking(true).is_err() {
        return false;
    }
    let quiet = matches!(
        tcp.peek(&mut [0u8; 1]),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock
    );
    tcp.set_nonblocking(false).is_ok() && quiet
}

/// Erreur de lecture : du réseau, ou d'un serveur qui ne parle pas HTTP.
pub(super) enum ReadError {
    Io(io::Error),
    Invalid(String),
}

impl From<io::Error> for ReadError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

fn invalid<T>(message: impl Into<String>) -> Result<T, ReadError> {
    Err(ReadError::Invalid(message.into()))
}

enum Framing {
    /// Octets restants.
    Length(u64),
    /// Octets restants du morceau courant.
    Chunked(u64),
    /// Jusqu'à la fermeture.
    UntilClose,
    Done,
}

/// Réponse en cours de lecture. `budget` borne tout ce qui est lu, en-têtes
/// et découpage compris.
pub(super) struct Response<'a, R: BufRead> {
    reader: &'a mut R,
    framing: Framing,
    max: usize,
    budget: usize,
    keep_alive: bool,
    pub(super) status: u16,
    pub(super) content_type: String,
    pub(super) session_id: Option<String>,
}

impl<'a, R: BufRead> Response<'a, R> {
    /// Lit la ligne de statut et les en-têtes ; les réponses `1xx` sont passées.
    pub(super) fn read_head(reader: &'a mut R, max: usize) -> Result<Self, ReadError> {
        let mut response = Self {
            reader,
            framing: Framing::UntilClose,
            max,
            budget: max,
            keep_alive: true,
            status: 0,
            content_type: String::new(),
            session_id: None,
        };
        loop {
            response.read_one_head()?;
            if !(100..200).contains(&response.status) {
                return Ok(response);
            }
        }
    }

    fn read_one_head(&mut self) -> Result<(), ReadError> {
        let status_line = self.line()?;
        let mut parts = status_line.split_whitespace();
        let version = parts.next().unwrap_or_default();
        self.status = match parts.next().and_then(|code| code.parse().ok()) {
            Some(code) if version.starts_with("HTTP/") => code,
            _ => return invalid(format!("malformed status line: {status_line}")),
        };
        self.keep_alive = version == "HTTP/1.1";
        let mut length = None;
        let mut chunked = false;
        loop {
            let line = self.line()?;
            if line.is_empty() {
                break;
            }
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim();
            match name.trim().to_ascii_lowercase().as_str() {
                "transfer-encoding" => chunked = value.to_ascii_lowercase().contains("chunked"),
                "content-length" => match value.parse::<u64>() {
                    Ok(announced) => length = Some(announced),
                    Err(_) => return invalid("malformed Content-Length"),
                },
                "content-type" => self.content_type = value.to_ascii_lowercase(),
                "mcp-session-id" => self.session_id = Some(value.to_owned()),
                "connection" if value.to_ascii_lowercase().contains("close") => {
                    self.keep_alive = false;
                }
                _ => {}
            }
        }
        self.framing = if self.status == 204 {
            Framing::Done
        } else if chunked {
            Framing::Chunked(0)
        } else if let Some(length) = length {
            Framing::Length(length)
        } else {
            Framing::UntilClose
        };
        Ok(())
    }

    fn spend(&mut self, bytes: usize) -> Result<(), ReadError> {
        match self.budget.checked_sub(bytes) {
            Some(left) => {
                self.budget = left;
                Ok(())
            }
            None => invalid(format!("response larger than {} bytes", self.max)),
        }
    }

    fn line(&mut self) -> Result<String, ReadError> {
        let mut line = Vec::new();
        let limit = (self.budget as u64).saturating_add(1);
        let read = self
            .reader
            .by_ref()
            .take(limit)
            .read_until(b'\n', &mut line)?;
        self.spend(read)?;
        if line.pop() != Some(b'\n') {
            return invalid("truncated HTTP response");
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        String::from_utf8(line).map_err(|error| ReadError::Invalid(error.to_string()))
    }

    /// Prochain bloc du corps, dès qu'il est disponible ; `None` à la fin.
    pub(super) fn block(&mut self) -> Result<Option<Vec<u8>>, ReadError> {
        if matches!(self.framing, Framing::Chunked(0)) {
            let line = self.line()?;
            let size = line.split(';').next().unwrap_or_default().trim();
            let Ok(size) = u64::from_str_radix(size, 16) else {
                return invalid(format!("bad chunk size '{size}'"));
            };
            if size == 0 {
                while !self.line()?.is_empty() {} // en-têtes de fin
                self.framing = Framing::Done;
            } else {
                self.framing = Framing::Chunked(size);
            }
        }
        let left = match self.framing {
            Framing::Done | Framing::Length(0) => {
                self.framing = Framing::Done;
                return Ok(None);
            }
            Framing::Length(left) | Framing::Chunked(left) => Some(left),
            Framing::UntilClose => None,
        };
        // `read` rend ce qui est là : le premier octet arrivé n'attend pas la suite.
        let mut buf = vec![0u8; left.map_or(16 * 1024, |n| n.min(16 * 1024) as usize)];
        let read = loop {
            match self.reader.read(&mut buf) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                // Fin sans `close_notify` : tolérée quand seule la fermeture borne le corps.
                Err(error) if left.is_none() && error.kind() == io::ErrorKind::UnexpectedEof => {
                    break 0;
                }
                other => break other?,
            }
        };
        if read == 0 {
            if left.is_some() {
                return invalid("truncated HTTP body");
            }
            self.keep_alive = false;
            self.framing = Framing::Done;
            return Ok(None);
        }
        self.spend(read)?;
        buf.truncate(read);
        match &mut self.framing {
            Framing::Length(left) => *left -= read as u64,
            Framing::Chunked(left) => {
                *left -= read as u64;
                if *left == 0 && !self.line()?.is_empty() {
                    return invalid("malformed chunk");
                }
            }
            Framing::UntilClose | Framing::Done => {}
        }
        Ok(Some(buf))
    }

    /// Lit tout le corps.
    pub(super) fn body(&mut self) -> Result<Vec<u8>, ReadError> {
        let mut body = Vec::new();
        while let Some(block) = self.block()? {
            body.extend_from_slice(&block);
        }
        Ok(body)
    }

    /// Le corps est entièrement lu et le serveur garde la connexion ouverte.
    pub(super) fn reusable(&self) -> bool {
        self.keep_alive && matches!(self.framing, Framing::Done)
    }
}

/// Découpage d'un flux `text/event-stream` : rend la valeur `data` de chaque
/// événement, ses lignes jointes par `\n`.
#[derive(Default)]
pub(super) struct SseParser {
    line: Vec<u8>,
    data: Option<String>,
}

impl SseParser {
    pub(super) fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut events = Vec::new();
        for &byte in bytes {
            if byte == b'\n' {
                let line = std::mem::take(&mut self.line);
                self.end_line(&line, &mut events);
            } else {
                self.line.push(byte);
            }
        }
        events
    }

    /// Dernier événement d'un flux coupé sans ligne vide finale.
    pub(super) fn finish(&mut self) -> Option<String> {
        let line = std::mem::take(&mut self.line);
        let mut events = Vec::new();
        self.end_line(&line, &mut events);
        events.pop().or_else(|| self.data.take())
    }

    fn end_line(&mut self, line: &[u8], events: &mut Vec<String>) {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            events.extend(self.data.take());
            return;
        }
        let value = match line.strip_prefix(b"data") {
            Some([]) => &[][..],
            Some([b':', b' ', value @ ..] | [b':', value @ ..]) => value,
            _ => return,
        };
        let value = String::from_utf8_lossy(value);
        match &mut self.data {
            Some(data) => {
                data.push('\n');
                data.push_str(&value);
            }
            None => self.data = Some(value.into_owned()),
        }
    }
}

pub(super) struct ParsedUrl {
    pub(super) is_https: bool,
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) host_header: String,
    pub(super) path: String,
}

pub(super) fn parse_http_url(url: &str) -> Result<ParsedUrl, ClientError> {
    // L'URL finit dans la ligne de requête et l'en-tête `Host` : un retour à la
    // ligne y ajouterait des en-têtes, une espace y couperait la requête.
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ClientError::InvalidUrl(
            "URL contains whitespace or control characters".into(),
        ));
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn read(raw: &[u8], max: usize) -> Result<(u16, Vec<u8>, bool), String> {
        let mut reader = raw;
        let text = |error| match error {
            ReadError::Io(error) => error.to_string(),
            ReadError::Invalid(message) => message,
        };
        let mut response = Response::read_head(&mut reader, max).map_err(text)?;
        let body = response.body().map_err(text)?;
        Ok((response.status, body, response.reusable()))
    }

    #[test]
    fn le_corps_s_arrete_a_la_fin_annoncee() {
        let fixe = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}RESTE";
        assert_eq!(read(fixe, 1000), Ok((200, b"{}".to_vec(), true)));
        let morceaux =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3;x=1\r\nabc\r\n2\r\nde\r\n0\r\nT: 1\r\n\r\n";
        assert_eq!(read(morceaux, 1000), Ok((200, b"abcde".to_vec(), true)));
        let fermeture = b"HTTP/1.1 200 OK\r\n\r\nabc";
        assert_eq!(read(fermeture, 1000), Ok((200, b"abc".to_vec(), false)));
        let provisoire =
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";
        assert_eq!(read(provisoire, 1000), Ok((204, Vec::new(), false)));
    }

    #[test]
    fn une_reponse_tronquee_ou_trop_grande_est_refusee() {
        for raw in [
            &b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nabc"[..],
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nab",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Le",
            b"SSH-2.0-OpenSSH_9\r\n\r\n",
            b"",
        ] {
            assert!(read(raw, 1000).is_err(), "{raw:?}");
        }
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc";
        assert!(read(raw, raw.len()).is_ok());
        assert!(read(raw, raw.len() - 1).unwrap_err().contains("larger"));
        assert!(read(raw, 5).unwrap_err().contains("larger"));
    }

    #[test]
    fn sse_joint_les_lignes_data_et_ignore_le_reste() {
        let mut parser = SseParser::default();
        assert!(
            parser
                .push(b": ping\r\nevent: message\r\ndata: {\"a\":\r\nda")
                .is_empty()
        );
        assert_eq!(parser.push(b"ta:1}\r\n\r\ndata\n\n"), ["{\"a\":\n1}", ""]);
        assert!(parser.push(b"data: fin").is_empty());
        assert_eq!(parser.finish().as_deref(), Some("fin"));
        assert_eq!(parser.finish(), None);
    }
}
