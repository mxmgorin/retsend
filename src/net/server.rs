//! The HTTP accept loop, endpoint routing, and the receive flow's heart: the
//! prepare-upload handler that parks — HTTP response unsent — until the user
//! answers the incoming-request modal (or the 60 s deadline declines for
//! them). `/upload` streams into the accepted [`InboundSession`]; `/cancel`
//! tears it down. `prepare-download` (reverse mode) stays 501 by design.

use super::httpd;
use super::protocol::{self, DeviceInfo, PrepareUploadRequest, PrepareUploadResponse};
use super::{NetShared, WakeReason};
use crate::transfer::inbound::InboundSession;
use std::io::{BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// `/register` bodies are tiny; cap far above any real one.
const MAX_JSON_BODY: u64 = 64 * 1024;
/// `/prepare-upload` carries metadata for every file — allow big batches.
const MAX_PREPARE_BODY: u64 = 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Connection threads allowed at once. The flow needs a handful — a parked
/// prepare-upload plus a file per parallel upload — while a scanner or a
/// hostile peer would otherwise take a thread per connection until the device
/// ran out of them.
pub const MAX_CONNECTIONS: usize = 32;
/// How long a prepare-upload waits for the user before declining. The
/// official app's own dialog waits about this long.
pub const DECISION_TIMEOUT: Duration = Duration::from_secs(60);

/// The user's answer to an incoming request.
pub enum Decision {
    /// Into the configured save directory, save routes applied.
    Accept {
        save_dir: PathBuf,
    },
    /// Into a directory the user picked for this request; the save routes are
    /// skipped, since they would move the files out of the folder just named.
    AcceptInto {
        dir: PathBuf,
    },
    Decline,
}

/// A parked `/prepare-upload` awaiting the user. Created by the handler
/// thread, surfaced to the UI via [`NetShared::pending`]. The consuming
/// methods make a double answer impossible; dropping it unanswered leaves the
/// handler to its timeout, which declines.
pub struct PendingRequest {
    pub sender: DeviceInfo,
    /// Name-sorted for display.
    pub files: Vec<protocol::FileMeta>,
    pub total_bytes: u64,
    /// Where these files would land, save routes resolved — one entry per
    /// distinct directory. Computed here rather than per frame in the modal:
    /// detecting the auto routes walks the save directory.
    pub dests: Vec<String>,
    /// The modal renders its countdown from this against [`DECISION_TIMEOUT`].
    pub received_at: Instant,
    decision_tx: mpsc::SyncSender<Decision>,
}

impl PendingRequest {
    /// Unparks the handler thread with a yes; it answers 200 with tokens and
    /// installs the session into [`NetShared::active`].
    pub fn accept(self, save_dir: PathBuf) {
        let _ = self.decision_tx.send(Decision::Accept { save_dir });
    }

    /// Same, but everything lands in `dir` verbatim — the user browsed to it.
    pub fn accept_into(self, dir: PathBuf) {
        let _ = self.decision_tx.send(Decision::AcceptInto { dir });
    }

    pub fn decline(self) {
        let _ = self.decision_tx.send(Decision::Decline);
    }
}

/// One live connection's place in the [`MAX_CONNECTIONS`] budget, returned on
/// drop — so a handler that panics gives its slot back too.
struct ConnectionSlot(Arc<std::sync::atomic::AtomicUsize>);

impl ConnectionSlot {
    /// A slot, or `None` when the budget is spent.
    fn take(live: &Arc<std::sync::atomic::AtomicUsize>) -> Option<Self> {
        let taken = live.fetch_add(1, Ordering::SeqCst);
        if taken >= MAX_CONNECTIONS {
            live.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Self(live.clone()))
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The transport under the HTTP parser: plain TCP or rustls (the protocol's
/// https mode). The handshake happens lazily on first read/write.
enum ServerStream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ServerConnection, TcpStream>>),
}

impl Read for ServerStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            ServerStream::Plain(s) => s.read(buf),
            ServerStream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for ServerStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            ServerStream::Plain(s) => s.write(buf),
            ServerStream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            ServerStream::Plain(s) => s.flush(),
            ServerStream::Tls(s) => s.flush(),
        }
    }
}

/// Bind the preferred port, falling back through the next 9 (the official app
/// may hold 53317 on a dev machine). Returns the accept-loop handle and the
/// port actually bound — the caller stores it into `me.port` before discovery
/// starts, so announces always carry a dialable port. `tls` switches every
/// connection to the protocol's https mode.
pub fn spawn(
    shared: Arc<NetShared>,
    preferred_port: u16,
    tls: Option<Arc<rustls::ServerConfig>>,
) -> std::io::Result<(JoinHandle<()>, u16)> {
    let mut last_err = None;
    let mut bound = None;
    for offset in 0..10u16 {
        let port = preferred_port.saturating_add(offset);
        match TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)) {
            Ok(listener) => {
                bound = Some(listener);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let listener = match bound {
        Some(l) => l,
        None => {
            let e = last_err.expect("no bind attempts made");
            return Err(super::context("tcp bind")(e));
        }
    };
    // Re-read from the OS: asking for port 0 (tests) binds an ephemeral one.
    let port = listener.local_addr()?.port();
    log::info!("http server listening on 0.0.0.0:{port}");

    let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handle = std::thread::Builder::new()
        .name("http-accept".into())
        .spawn(move || {
            loop {
                let (mut stream, peer_addr) = match listener.accept() {
                    Ok(c) => c,
                    Err(e) => {
                        log::warn!("accept failed: {e}");
                        continue;
                    }
                };
                // `NetService::stop` sets the flag, then self-connects to unblock
                // this accept — that throwaway connection lands here and exits.
                if shared.shutdown.load(Ordering::SeqCst) {
                    return;
                }
                let Some(slot) = ConnectionSlot::take(&live) else {
                    log::warn!(
                        "{MAX_CONNECTIONS} connections already live; turning {peer_addr} away"
                    );
                    // Plain HTTP gets the courtesy of a status; under TLS the
                    // handshake hasn't happened, so there is nothing it could read.
                    if tls.is_none() {
                        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                        let _ = httpd::respond_empty(&mut stream, 429);
                    }
                    continue;
                };
                let shared = shared.clone();
                let tls = tls.clone();
                let spawned = std::thread::Builder::new()
                    .name(format!("http-{peer_addr}"))
                    .spawn(move || {
                        let _slot = slot;
                        handle_connection(stream, &shared, tls)
                    });
                if let Err(e) = spawned {
                    log::warn!("could not spawn connection thread: {e}");
                }
            }
        })?;

    Ok((handle, port))
}

fn handle_connection(
    stream: TcpStream,
    shared: &Arc<NetShared>,
    tls: Option<Arc<rustls::ServerConfig>>,
) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let peer_ip = match stream.peer_addr() {
        Ok(a) => a.ip(),
        Err(_) => return, // connection already gone
    };

    let stream = match tls {
        Some(config) => match rustls::ServerConnection::new(config) {
            Ok(conn) => ServerStream::Tls(Box::new(rustls::StreamOwned::new(conn, stream))),
            Err(e) => {
                log::warn!("tls setup for {peer_ip} failed: {e}");
                return;
            }
        },
        None => ServerStream::Plain(stream),
    };

    let mut reader = BufReader::new(stream);
    let request = match httpd::parse_request(&mut reader) {
        Ok(r) => r,
        Err(e) => {
            log::debug!("bad request from {peer_ip}: {} ({})", e.message, e.status);
            let _ = httpd::respond_empty(reader.get_mut(), e.status);
            return;
        }
    };
    log::debug!("{} {} from {peer_ip}", request.method, request.path);

    let route = request
        .path
        .strip_prefix(protocol::API_PREFIX)
        .map(|r| r.to_string());
    let result = match (request.method.as_str(), route.as_deref()) {
        ("GET", Some("/info")) => {
            let me = { shared.me.lock().unwrap().clone() };
            let json = serde_json::to_string(&public_info(me)).expect("DeviceInfo serializes");
            httpd::respond_json(reader.get_mut(), 200, &json)
        }
        ("POST", Some("/register")) => handle_register(&mut reader, &request, shared, peer_ip),
        ("POST", Some("/prepare-upload")) => handle_prepare_upload(&mut reader, &request, shared),
        ("POST", Some("/upload")) => handle_upload(&mut reader, &request, shared),
        ("POST", Some("/cancel")) => handle_cancel(reader.get_mut(), &request, shared),
        // Reverse mode (browser download) is out of scope for v1.
        ("POST" | "GET", Some("/prepare-download" | "/download")) => {
            httpd::respond_empty(reader.get_mut(), 501)
        }
        (_, Some(_) | None) => httpd::respond_empty(reader.get_mut(), 404),
    };
    if let Err(e) = result {
        log::debug!("response to {peer_ip} failed: {e}");
    }
}

/// The peer POSTs its device info; we upsert it and answer with ours. This is
/// the TCP half of discovery — it works even when multicast RX is broken on
/// the peer's (or our) wifi chip.
fn handle_register<S: Read + Write>(
    reader: &mut BufReader<S>,
    request: &httpd::Request,
    shared: &Arc<NetShared>,
    peer_ip: std::net::IpAddr,
) -> std::io::Result<()> {
    let Some(info) = read_json_body::<_, DeviceInfo>(reader, request, MAX_JSON_BODY)? else {
        return httpd::respond_empty(reader.get_mut(), 400);
    };

    let me = { shared.me.lock().unwrap().clone() };
    if info.fingerprint != me.fingerprint && shared.peers.upsert(info.clone(), peer_ip) {
        log::info!("registered `{}` at {peer_ip}", info.alias);
        shared.wake.wake(WakeReason::Peers);
    }

    let json = serde_json::to_string(&public_info(me)).expect("DeviceInfo serializes");
    httpd::respond_json(reader.get_mut(), 200, &json)
}

/// The receive handshake. Parses the sender's file list, surfaces it to the
/// UI as a [`PendingRequest`], and blocks on the decision channel with the
/// HTTP response unsent — `recv_timeout` is the whole trick. `auto_accept`
/// ("quick save") short-circuits the park entirely.
fn handle_prepare_upload<S: Read + Write>(
    reader: &mut BufReader<S>,
    request: &httpd::Request,
    shared: &Arc<NetShared>,
) -> std::io::Result<()> {
    let Some(prepare) =
        read_json_body::<_, PrepareUploadRequest>(reader, request, MAX_PREPARE_BODY)?
    else {
        return httpd::respond_empty(reader.get_mut(), 400);
    };
    // The sender's own name reaches the modal and the transfer screen.
    let sender = prepare.info.clamped();
    let mut files: Vec<protocol::FileMeta> = prepare.files.into_values().collect();
    if files.is_empty() {
        return httpd::respond_empty(reader.get_mut(), 400);
    }
    files.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    let total_bytes = files
        .iter()
        .fold(0u64, |total, f| total.saturating_add(f.size));

    // One transfer at a time: while we're sending, don't also receive.
    if shared.outbound_active.load(Ordering::SeqCst) {
        return httpd::respond_empty(reader.get_mut(), 409);
    }

    // A finished or abandoned session must not block new transfers forever.
    {
        let mut active = shared.active.lock().unwrap();
        if let Some(session) = &*active
            && (session.is_finished() || session.is_stale())
        {
            *active = None;
        }
        if active.is_some() {
            return httpd::respond_empty(reader.get_mut(), 409);
        }
    }

    let settings = shared.transfer.lock().unwrap().clone();
    let router_for = |dir: PathBuf| crate::transfer::route::SaveRouter::new(dir, &settings);
    if settings.auto_accept {
        let router = router_for(settings.save_dir.clone());
        return start_session(reader.get_mut(), shared, sender, files, &router);
    }

    let dests =
        router_for(settings.save_dir.clone()).dest_dirs(files.iter().map(|f| f.file_name.as_str()));

    let (tx, rx) = mpsc::sync_channel::<Decision>(1);
    {
        let mut pending = shared.pending.lock().unwrap();
        if pending.is_some() {
            return httpd::respond_empty(reader.get_mut(), 409);
        }
        *pending = Some(PendingRequest {
            sender: sender.clone(),
            files: files.clone(),
            total_bytes,
            dests,
            received_at: Instant::now(),
            decision_tx: tx,
        });
    }
    shared.wake.wake(WakeReason::Incoming); // pops the modal on the UI thread

    // Parked here until the user presses A/B or the deadline passes. On
    // timeout the pending entry is still ours to clear; if the UI raced us
    // and just took it, its accept lands on a dropped receiver (harmless)
    // and it will notice no session ever appeared.
    let decision = rx.recv_timeout(DECISION_TIMEOUT);
    shared.pending.lock().unwrap().take();
    match decision {
        Ok(Decision::Accept { save_dir }) => {
            let router = router_for(save_dir);
            start_session(reader.get_mut(), shared, sender, files, &router)
        }
        // A folder chosen for this request is the whole answer to "where":
        // no routes, no auto routes, everything lands there.
        Ok(Decision::AcceptInto { dir }) => {
            let router = crate::transfer::route::SaveRouter::into_dir(
                dir,
                settings.overwrite,
                settings.keep_folders,
            );
            start_session(reader.get_mut(), shared, sender, files, &router)
        }
        Ok(Decision::Decline) | Err(_) => httpd::respond_empty(reader.get_mut(), 403),
    }
}

/// Create the session, install it as active, answer 200 with the tokens.
fn start_session<S: Write>(
    stream: &mut S,
    shared: &Arc<NetShared>,
    sender: DeviceInfo,
    files: Vec<protocol::FileMeta>,
    router: &crate::transfer::route::SaveRouter,
) -> std::io::Result<()> {
    let save_dir = router.default_dir();
    let session = match InboundSession::new(sender.alias.clone(), files, router) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            log::error!("could not start session in `{}`: {e}", save_dir.display());
            return httpd::respond_empty(stream, 500);
        }
    };
    {
        let mut active = shared.active.lock().unwrap();
        if active.is_some() {
            return httpd::respond_empty(stream, 409); // lost a race
        }
        *active = Some(session.clone());
    }
    log::info!(
        "accepted {} files ({} bytes) from `{}` into `{}`",
        session.files.len(),
        session.total_bytes,
        sender.alias,
        save_dir.display()
    );
    shared.wake.wake(WakeReason::Progress); // transfer screen adopts the session

    let response = PrepareUploadResponse {
        session_id: session.session_id.clone(),
        files: session.tokens(),
    };
    let json = serde_json::to_string(&response).expect("response serializes");
    httpd::respond_json(stream, 200, &json)
}

/// Stream one file into the active session.
fn handle_upload<S: Read + Write>(
    reader: &mut BufReader<S>,
    request: &httpd::Request,
    shared: &Arc<NetShared>,
) -> std::io::Result<()> {
    let (Some(session_id), Some(file_id), Some(token)) = (
        request.query_param("sessionId"),
        request.query_param("fileId"),
        request.query_param("token"),
    ) else {
        return httpd::respond_empty(reader.get_mut(), 400);
    };

    // Clone the Arc out — the lock must not be held while streaming, other
    // files of the same session upload in parallel.
    let session = {
        let active = shared.active.lock().unwrap();
        match &*active {
            Some(s) if s.session_id == session_id => s.clone(),
            _ => return httpd::respond_empty(reader.get_mut(), 403),
        }
    };

    let (file_id, token) = (file_id.to_string(), token.to_string());
    if request.expects_continue {
        httpd::write_continue(reader.get_mut())?;
    }
    let status = {
        let mut body = httpd::body_reader(reader, request);
        session.receive_file(&file_id, &token, &mut body, shared.wake.as_ref())
    };

    if session.is_finished() {
        clear_active(shared, &session.session_id);
        shared.wake.wake(WakeReason::Done);
    }
    httpd::respond_empty(reader.get_mut(), status)
}

/// Sender-side cancel: fail what hasn't arrived, abort what is streaming.
fn handle_cancel<S: Write>(
    stream: &mut S,
    request: &httpd::Request,
    shared: &Arc<NetShared>,
) -> std::io::Result<()> {
    let Some(session_id) = request.query_param("sessionId") else {
        return httpd::respond_empty(stream, 400);
    };
    let session = {
        let active = shared.active.lock().unwrap();
        match &*active {
            Some(s) if s.session_id == session_id => s.clone(),
            // Unknown/finished session: cancel is idempotent.
            _ => return httpd::respond_empty(stream, 200),
        }
    };
    log::info!("`{}` cancelled the transfer", session.peer_alias);
    session.cancel("cancelled by sender");
    clear_active(shared, session_id);
    shared.wake.wake(WakeReason::Done);
    httpd::respond_empty(stream, 200)
}

/// Drop the active session if it is still the one we think it is (another
/// handler may have already replaced or cleared it).
fn clear_active(shared: &Arc<NetShared>, session_id: &str) {
    let mut active = shared.active.lock().unwrap();
    if active.as_ref().is_some_and(|s| s.session_id == session_id) {
        *active = None;
    }
}

/// Read and parse a JSON body up to `cap` bytes, honoring 100-continue.
/// `Ok(None)` = malformed (caller answers 400); over-cap answers 413 inline.
fn read_json_body<S: Read + Write, T: serde::de::DeserializeOwned>(
    reader: &mut BufReader<S>,
    request: &httpd::Request,
    cap: u64,
) -> std::io::Result<Option<T>> {
    if request.content_length > cap {
        httpd::respond_empty(reader.get_mut(), 413)?;
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "body over cap",
        ));
    }
    if request.expects_continue {
        httpd::write_continue(reader.get_mut())?;
    }
    // A chunked body declares no length, so the cap is enforced on the read.
    let mut body = String::new();
    httpd::body_reader(reader, request)
        .take(cap + 1)
        .read_to_string(&mut body)?;
    if body.len() as u64 > cap {
        httpd::respond_empty(reader.get_mut(), 413)?;
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "body over cap",
        ));
    }
    Ok(serde_json::from_str::<T>(&body).ok())
}

/// Our info as an HTTP response body: the `announce` flag is a multicast-only
/// field and must not leak into REST responses.
fn public_info(mut me: DeviceInfo) -> DeviceInfo {
    me.announce = None;
    me
}
