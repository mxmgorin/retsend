//! Outbound HTTP — we are the sender: prepare-upload against the peer,
//! streamed uploads, cancel. Blocking `ureq` calls made from the outbound
//! worker thread (`crate::transfer::outbound`), never from the UI thread.

use super::protocol::{
    API_PREFIX, DeviceInfo, FileMeta, PrepareUploadRequest, PrepareUploadResponse,
};
use std::collections::BTreeMap;
use std::io::Read;
use std::sync::RwLock;
use std::time::Duration;

/// The peer's human is looking at an accept dialog — wait well past our own
/// receiver's 60 s decision deadline before giving up.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(90);
/// Cancel is fire-and-forget; don't let it hang the worker.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);

/// Our TLS identity, presented whenever a peer asks the client to
/// authenticate. Process-wide, like the rustls provider: there is one identity
/// per run and every outbound request wants it. Empty only when the identity
/// could not be loaded at all.
static CLIENT_CERT: RwLock<Option<ureq::tls::ClientCert>> = RwLock::new(None);

/// Install the certificate [`agent`] presents. Call once the identity is
/// known, before any outbound request.
pub fn set_client_cert(cert: ureq::tls::ClientCert) {
    *CLIENT_CERT.write().unwrap() = Some(cert);
}

/// An agent for talking to LocalSend peers. Certificate verification is off:
/// peers use self-signed certificates and the protocol's trust model is the
/// announced fingerprint (the certificate's SHA-256), not a CA chain. We do
/// send ours — a receiver with its web UI off requires a client certificate
/// and drops the handshake without one.
pub fn agent(timeout: Option<Duration>) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .disable_verification(true)
        .client_cert(CLIENT_CERT.read().unwrap().clone())
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_global(timeout)
        .build()
        .into()
}

/// Why a prepare-upload didn't yield tokens. `Finished` is the spec's 204 —
/// the receiver already has everything, a success no-op.
#[derive(Debug)]
pub enum PrepareError {
    Declined,
    PinRequired,
    Busy,
    Finished,
    Other(String),
}

/// POST our file list to the peer; blocks until their user decides.
pub fn prepare_upload(
    base: &str,
    me: &DeviceInfo,
    files: &[FileMeta],
) -> Result<PrepareUploadResponse, PrepareError> {
    let request = PrepareUploadRequest {
        info: rest_info(me),
        files: files
            .iter()
            .map(|f| (f.id.clone(), f.clone()))
            .collect::<BTreeMap<_, _>>(),
    };
    let body = serde_json::to_string(&request).expect("request serializes");

    let result = agent(Some(PREPARE_TIMEOUT))
        .post(format!("{base}{API_PREFIX}/prepare-upload"))
        .content_type("application/json")
        .send(body.as_str());

    let mut response = match result {
        Ok(r) => r,
        Err(ureq::Error::StatusCode(401)) => return Err(PrepareError::PinRequired),
        Err(ureq::Error::StatusCode(403)) => return Err(PrepareError::Declined),
        Err(ureq::Error::StatusCode(409)) => return Err(PrepareError::Busy),
        Err(ureq::Error::StatusCode(code)) => {
            return Err(PrepareError::Other(format!("peer answered {code}")));
        }
        Err(e) => return Err(PrepareError::Other(e.to_string())),
    };
    if response.status().as_u16() == 204 {
        return Err(PrepareError::Finished);
    }
    let mut text = String::new();
    response
        .body_mut()
        .as_reader()
        .take(1024 * 1024)
        .read_to_string(&mut text)
        .map_err(|e| PrepareError::Other(format!("read response: {e}")))?;
    serde_json::from_str(&text).map_err(|e| PrepareError::Other(format!("parse response: {e}")))
}

/// Why an upload didn't land. A status is the peer's own answer and final; a
/// transport error is the network, and worth one more try.
#[derive(Debug)]
pub enum UploadError {
    Status(u16),
    Transport(String),
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status(code) => write!(f, "peer answered {code}"),
            Self::Transport(message) => write!(f, "{message}"),
        }
    }
}

/// Stream one file's bytes. The explicit Content-Length switches ureq to a
/// sized (non-chunked) body, which every LocalSend receiver expects. `body`
/// is typically a progress-counting reader that errors out on cancel.
pub fn upload_file(
    agent: &ureq::Agent,
    base: &str,
    session_id: &str,
    file_id: &str,
    token: &str,
    body: &mut dyn Read,
    size: u64,
) -> Result<(), UploadError> {
    let url = format!(
        "{base}{API_PREFIX}/upload?sessionId={}&fileId={}&token={}",
        escaped(session_id),
        escaped(file_id),
        escaped(token)
    );
    agent
        .post(url)
        .header("Content-Length", size.to_string())
        .content_type("application/octet-stream")
        .send(ureq::SendBody::from_reader(body))
        .map(|_| ())
        .map_err(|e| match e {
            ureq::Error::StatusCode(code) => UploadError::Status(code),
            e => UploadError::Transport(e.to_string()),
        })
}

/// One query-string value, escaped. The session id is the peer's to choose, so
/// an `&` or a `#` in it would otherwise reshape our own request.
fn escaped(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Best-effort session cancel; failures only get logged — the peer's idle
/// timeout cleans up regardless.
pub fn cancel(base: &str, session_id: &str) {
    let url = format!(
        "{base}{API_PREFIX}/cancel?sessionId={}",
        escaped(session_id)
    );
    if let Err(e) = agent(Some(CANCEL_TIMEOUT)).post(url).send(()) {
        log::debug!("cancel {session_id}: {e}");
    }
}

/// Our identity for REST bodies: `announce` is multicast-only.
fn rest_info(me: &DeviceInfo) -> DeviceInfo {
    let mut info = me.clone();
    info.announce = None;
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session id comes from the peer. Anything that would end the value —
    /// or the request line — has to travel as an escape.
    #[test]
    fn a_query_value_carries_no_syntax_of_its_own() {
        assert_eq!(escaped("a1b2c3d4"), "a1b2c3d4");
        assert_eq!(escaped("keep-._~"), "keep-._~");
        assert_eq!(escaped("x&fileId=y"), "x%26fileId%3Dy");
        assert_eq!(escaped("frag#ment"), "frag%23ment");
        assert_eq!(escaped("a b"), "a%20b");
        assert_eq!(escaped("plus+"), "plus%2B");
        assert_eq!(escaped("line\r\n"), "line%0D%0A");
        // Non-ASCII travels as its UTF-8 bytes.
        assert_eq!(escaped("ы"), "%D1%8B");
    }
}
