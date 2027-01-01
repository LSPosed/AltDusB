//! Password-protected HTTP front end for the module WebUI.
//!
//! The server runs inside the root supervisor, serves static files from the
//! module's `webroot/` directory, and forwards control requests to the existing
//! root-only `control.sock`. It only listens on interfaces selected for TCP.
use super::{daemon, network};
use crate::config::Config;
use crate::crypto;
use anyhow::{Result, ensure};
use std::{
    collections::HashMap,
    fs,
    io::{self, Read, Write},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use zeroize::Zeroize;

const MAX_CONNECTIONS: usize = 32;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;
const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);
const COOKIE_NAME: &str = "altdusb_session";
const LOGIN_MAX_FAILURES: u32 = 5;
const LOGIN_BLOCK: Duration = Duration::from_secs(30);
const MAX_SESSIONS: usize = 64;
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'none'";

#[derive(Clone, PartialEq, Eq)]
struct Key {
    port: u16,
    addresses: Vec<network::Endpoint>,
    password: String,
}

pub struct Manager {
    server: Option<Server>,
    key: Option<Key>,
    endpoints: Vec<String>,
    error: Option<String>,
    addresses: Vec<network::Endpoint>,
    checked: Instant,
    retry_at: Instant,
}

impl Default for Manager {
    fn default() -> Self {
        Self {
            server: None,
            key: None,
            endpoints: vec![],
            error: None,
            addresses: vec![],
            checked: Instant::now() - Duration::from_secs(10),
            retry_at: Instant::now(),
        }
    }
}

impl Manager {
    pub fn update(
        &mut self,
        active: bool,
        config: &Config,
        password: Option<&str>,
        state_dir: &Path,
        test: bool,
    ) {
        if !active {
            self.stop();
            self.key = None;
            self.endpoints.clear();
            self.error = None;
            return;
        }
        let Some(password) = password else {
            self.stop();
            self.key = None;
            self.endpoints.clear();
            self.error = Some("Set a WebUI password before enabling HTTP access".into());
            return;
        };
        if self.checked.elapsed() >= Duration::from_secs(2) {
            self.checked = Instant::now();
            match network::discover(&config.interfaces, test) {
                Ok(addresses) => self.addresses = addresses,
                Err(_) => {
                    self.stop();
                    self.key = None;
                    self.endpoints.clear();
                    self.error = Some("Cannot read network interfaces".into());
                    return;
                }
            }
        }
        if self.addresses.is_empty() {
            self.stop();
            self.key = None;
            self.endpoints.clear();
            self.error = Some(
                if config.interfaces.is_empty() {
                    "Waiting for Wi-Fi"
                } else {
                    "Waiting for selected network interfaces"
                }
                .into(),
            );
            return;
        }
        let key = Key {
            port: config.webui_port(),
            addresses: self.addresses.clone(),
            password: password.to_owned(),
        };
        if self.server.is_some() && self.key.as_ref() == Some(&key) {
            return;
        }
        self.stop();
        self.key = None;
        self.endpoints.clear();
        let now = Instant::now();
        if now < self.retry_at {
            return;
        }
        match network::webui_listeners(&self.addresses, key.port) {
            Ok((endpoints, listeners)) => {
                let urls: Vec<String> = endpoints
                    .iter()
                    .map(|endpoint| format!("http://{}:{}", endpoint.address, endpoint.port))
                    .collect();
                match Server::start(
                    listeners,
                    state_dir.to_owned(),
                    webroot_path(),
                    password.to_owned(),
                ) {
                    Ok(server) => {
                        self.server = Some(server);
                        self.key = Some(key);
                        self.endpoints = urls;
                        self.error = None;
                    }
                    Err(_) => {
                        self.error = Some("Cannot start WebUI server".into());
                        self.retry_at = now + Duration::from_secs(2);
                    }
                }
            }
            Err(_) => {
                self.error = Some(
                    "Cannot bind WebUI port; check port availability and interface permissions"
                        .into(),
                );
                self.retry_at = now + Duration::from_secs(2);
            }
        }
    }

    fn stop(&mut self) {
        self.server = None;
    }

    pub fn endpoints(&self) -> Vec<String> {
        self.endpoints.clone()
    }

    pub fn error(&self) -> Option<String> {
        self.error.clone()
    }
}

struct Failure {
    count: u32,
    blocked_until: Option<Instant>,
}

struct HttpState {
    state_dir: PathBuf,
    webroot: PathBuf,
    password_hash: String,
    sessions: Mutex<HashMap<String, Instant>>,
    failures: Mutex<HashMap<IpAddr, Failure>>,
}

impl HttpState {
    fn session_token(&self, headers: &HashMap<String, String>) -> Option<String> {
        if let Some(auth) = headers.get("authorization")
            && let Some(token) = auth.strip_prefix("Bearer ")
        {
            let token = token.trim();
            if !token.is_empty() {
                return Some(token.to_owned());
            }
        }
        headers.get("cookie").and_then(|cookie| {
            cookie.split(';').find_map(|part| {
                let (name, value) = part.trim().split_once('=')?;
                (name == COOKIE_NAME && !value.is_empty()).then(|| value.to_owned())
            })
        })
    }

    fn authenticated(&self, headers: &HashMap<String, String>) -> bool {
        let Some(token) = self.session_token(headers) else {
            return false;
        };
        let mut sessions = self.sessions.lock().unwrap();
        let now = Instant::now();
        sessions.retain(|_, expires| *expires > now);
        if let Some(expires) = sessions.get_mut(&token) {
            *expires = now + SESSION_TTL;
            true
        } else {
            false
        }
    }

    fn create_session(&self) -> Option<String> {
        let token = crypto::hex(&crypto::random::<32>().ok()?);
        let mut sessions = self.sessions.lock().unwrap();
        let now = Instant::now();
        sessions.retain(|_, expires| *expires > now);
        if sessions.len() >= MAX_SESSIONS
            && let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, expires)| **expires)
                .map(|(token, _)| token.clone())
        {
            sessions.remove(&oldest);
        }
        sessions.insert(token.clone(), now + SESSION_TTL);
        Some(token)
    }

    fn logout(&self, headers: &HashMap<String, String>) {
        if let Some(token) = self.session_token(headers) {
            self.sessions.lock().unwrap().remove(&token);
        }
    }

    fn login_blocked(&self, ip: IpAddr) -> bool {
        let failures = self.failures.lock().unwrap();
        failures
            .get(&ip)
            .and_then(|failure| failure.blocked_until)
            .is_some_and(|until| Instant::now() < until)
    }

    fn record_failure(&self, ip: IpAddr) {
        let now = Instant::now();
        let mut failures = self.failures.lock().unwrap();
        if failures.len() > 1024 {
            failures.retain(|_, failure| failure.blocked_until.is_some_and(|until| now < until));
        }
        let failure = failures.entry(ip).or_insert(Failure {
            count: 0,
            blocked_until: None,
        });
        if failure.blocked_until.is_some_and(|until| now >= until) {
            failure.blocked_until = None;
            failure.count = 0;
        }
        failure.count += 1;
        if failure.count >= LOGIN_MAX_FAILURES {
            failure.blocked_until = Some(now + LOGIN_BLOCK);
            failure.count = 0;
        }
    }

    fn record_success(&self, ip: IpAddr) {
        self.failures.lock().unwrap().remove(&ip);
    }
}

pub struct Server {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Server {
    fn start(
        listeners: Vec<TcpListener>,
        state_dir: PathBuf,
        webroot: PathBuf,
        password_hash: String,
    ) -> Result<Self> {
        ensure!(!listeners.is_empty(), "no WebUI listeners");
        crypto::validate_webui_password_hash(&password_hash)?;
        let state = Arc::new(HttpState {
            state_dir,
            webroot,
            password_hash,
            sessions: Mutex::new(HashMap::new()),
            failures: Mutex::new(HashMap::new()),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let active = Arc::new(AtomicUsize::new(0));
        let handle = thread::Builder::new()
            .name("webui-http".into())
            .spawn(move || accept_loop(listeners, state, active, stop_thread))?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(
    listeners: Vec<TcpListener>,
    state: Arc<HttpState>,
    active: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Acquire) {
        let mut fds: Vec<libc::pollfd> = listeners
            .iter()
            .map(|listener| libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        let count = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, 200) };
        if count <= 0 {
            continue;
        }
        for (index, pfd) in fds.iter().enumerate() {
            if pfd.revents & libc::POLLIN == 0 {
                continue;
            }
            if let Ok((stream, peer)) = listeners[index].accept() {
                if active.load(Ordering::Acquire) >= MAX_CONNECTIONS {
                    drop(stream);
                    continue;
                }
                active.fetch_add(1, Ordering::AcqRel);
                let state = state.clone();
                let active = active.clone();
                let _ = thread::Builder::new()
                    .name("webui-conn".into())
                    .spawn(move || {
                        let _ = handle_connection(stream, peer, &state);
                        active.fetch_sub(1, Ordering::AcqRel);
                    });
            }
        }
    }
}

struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct HttpError {
    status: &'static str,
    message: &'static str,
}

impl HttpError {
    fn new(status: &'static str, message: &'static str) -> Self {
        Self { status, message }
    }
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn read_request(stream: &mut TcpStream) -> std::result::Result<Request, HttpError> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(end) = find_header_end(&buffer) {
            break end;
        }
        if buffer.len() >= MAX_HEADER_BYTES {
            return Err(HttpError::new(
                "431 Request Header Fields Too Large",
                "request headers too large",
            ));
        }
        match stream.read(&mut chunk) {
            Ok(0) => return Err(HttpError::new("400 Bad Request", "incomplete request")),
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(HttpError::new("400 Bad Request", "cannot read request")),
        }
    };
    let head = std::str::from_utf8(&buffer[..header_end])
        .map_err(|_| HttpError::new("400 Bad Request", "invalid request encoding"))?;
    let mut lines = head.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| HttpError::new("400 Bad Request", "missing request line"))?;
    let mut parts = request_line.split(' ');
    let method = parts
        .next()
        .ok_or_else(|| HttpError::new("400 Bad Request", "missing method"))?
        .to_ascii_uppercase();
    let target = parts
        .next()
        .ok_or_else(|| HttpError::new("400 Bad Request", "missing target"))?;
    let version = parts
        .next()
        .ok_or_else(|| HttpError::new("400 Bad Request", "missing version"))?;
    if parts.next().is_some() || !version.starts_with("HTTP/1.") {
        return Err(HttpError::new("400 Bad Request", "invalid request line"));
    }
    if !target.starts_with('/') || target.contains('#') {
        return Err(HttpError::new("400 Bad Request", "invalid request target"));
    }
    let path = target.split('?').next().unwrap_or("/").to_owned();
    if !path.bytes().all(|b| b.is_ascii_graphic() && b != b'%') {
        return Err(HttpError::new("400 Bad Request", "invalid request path"));
    }
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| HttpError::new("400 Bad Request", "invalid header"))?;
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() || name.len() > 64 || value.len() > 8192 {
            return Err(HttpError::new("400 Bad Request", "invalid header"));
        }
        if headers.contains_key(&name) && matches!(name.as_str(), "content-length" | "host") {
            return Err(HttpError::new("400 Bad Request", "duplicate header"));
        }
        headers.insert(name, value.trim().to_owned());
    }
    if headers.contains_key("transfer-encoding") {
        return Err(HttpError::new(
            "400 Bad Request",
            "transfer encoding is not supported",
        ));
    }
    let content_length = match headers.get("content-length") {
        Some(value) => value
            .parse::<usize>()
            .map_err(|_| HttpError::new("400 Bad Request", "invalid content length"))?,
        None => 0,
    };
    if content_length > MAX_BODY_BYTES {
        return Err(HttpError::new(
            "413 Payload Too Large",
            "request body too large",
        ));
    }
    let body_start = header_end + 4;
    let mut body = buffer.get(body_start..).unwrap_or_default().to_vec();
    if body.len() > content_length {
        body.truncate(content_length);
    }
    while body.len() < content_length {
        let remaining = content_length - body.len();
        let want = remaining.min(chunk.len());
        let n = loop {
            match stream.read(&mut chunk[..want]) {
                Ok(0) => return Err(HttpError::new("400 Bad Request", "incomplete request body")),
                Ok(n) => break n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    return Err(HttpError::new(
                        "400 Bad Request",
                        "cannot read request body",
                    ));
                }
            }
        };
        body.extend_from_slice(&chunk[..n]);
    }
    Ok(Request {
        method,
        path,
        headers,
        body,
    })
}

fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    head_only: bool,
) -> io::Result<()> {
    let mut out = Vec::with_capacity(256 + body.len());
    out.extend_from_slice(format!("HTTP/1.1 {status}\r\n").as_bytes());
    out.extend_from_slice(format!("Content-Type: {content_type}\r\n").as_bytes());
    out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    out.extend_from_slice(b"Connection: close\r\nX-Content-Type-Options: nosniff\r\n");
    for (name, value) in headers {
        out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    if !head_only {
        out.extend_from_slice(body);
    }
    stream.write_all(&out)
}

fn send_json(
    stream: &mut TcpStream,
    status: &str,
    body: &serde_json::Value,
    extra: &[(&str, &str)],
    head_only: bool,
) -> io::Result<()> {
    let body = body.to_string();
    let mut headers = vec![("Cache-Control", "no-store")];
    headers.extend_from_slice(extra);
    write_response(
        stream,
        status,
        "application/json; charset=utf-8",
        &headers,
        body.as_bytes(),
        head_only,
    )
}

fn json_error(
    stream: &mut TcpStream,
    status: &str,
    message: &str,
    head_only: bool,
) -> io::Result<()> {
    send_json(
        stream,
        status,
        &serde_json::json!({"ok": false, "error": message}),
        &[],
        head_only,
    )
}

fn redirect(stream: &mut TcpStream, location: &str, head_only: bool) -> io::Result<()> {
    write_response(
        stream,
        "303 See Other",
        "text/plain; charset=utf-8",
        &[("Location", location), ("Cache-Control", "no-store")],
        b"",
        head_only,
    )
}

fn handle_connection(mut stream: TcpStream, peer: SocketAddr, state: &HttpState) -> Result<()> {
    let _ = stream.set_nodelay(true);
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let request = match read_request(&mut stream) {
        Ok(request) => request,
        Err(error) => {
            let _ = json_error(&mut stream, error.status, error.message, false);
            return Ok(());
        }
    };
    serve(request, peer, &mut stream, state)
}

fn serve(
    request: Request,
    peer: SocketAddr,
    stream: &mut TcpStream,
    state: &HttpState,
) -> Result<()> {
    let head_only = request.method == "HEAD";
    let method = request.method.as_str();
    match (method, request.path.as_str()) {
        ("GET" | "HEAD", "/") | ("GET" | "HEAD", "/index.html") => {
            if state.authenticated(&request.headers) {
                serve_static(stream, &state.webroot, "index.html", head_only)?;
            } else {
                redirect(stream, "/login", head_only)?;
            }
        }
        ("GET" | "HEAD", "/login") | ("GET" | "HEAD", "/login.html") => {
            if state.authenticated(&request.headers) {
                redirect(stream, "/", head_only)?;
            } else {
                serve_static(stream, &state.webroot, "login.html", head_only)?;
            }
        }
        ("GET" | "HEAD", "/login.js") | ("GET" | "HEAD", "/login.css") => {
            let relative = request.path.trim_start_matches('/');
            serve_static(stream, &state.webroot, relative, head_only)?;
        }
        ("GET" | "HEAD", "/api/session") => {
            if state.authenticated(&request.headers) {
                send_json(
                    stream,
                    "200 OK",
                    &serde_json::json!({"ok": true}),
                    &[],
                    head_only,
                )?;
            } else {
                json_error(
                    stream,
                    "401 Unauthorized",
                    "authentication required",
                    head_only,
                )?;
            }
        }
        ("POST", "/api/login") => {
            login(&request, peer, stream, state)?;
        }
        ("POST", "/api/logout") => {
            state.logout(&request.headers);
            send_json(
                stream,
                "200 OK",
                &serde_json::json!({"ok": true}),
                &[(
                    "Set-Cookie",
                    "altdusb_session=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict",
                )],
                false,
            )?;
        }
        ("POST", "/api/control") => {
            if !state.authenticated(&request.headers) {
                json_error(stream, "401 Unauthorized", "authentication required", false)?;
                return Ok(());
            }
            if let Some(origin) = request.headers.get("origin") {
                let expected = request
                    .headers
                    .get("host")
                    .map(|host| format!("http://{host}"));
                if expected.as_deref() != Some(origin.as_str()) {
                    json_error(
                        stream,
                        "403 Forbidden",
                        "cross-origin request rejected",
                        false,
                    )?;
                    return Ok(());
                }
            }
            let control: crate::config::Control = match serde_json::from_slice(&request.body) {
                Ok(control) => control,
                Err(_) => {
                    json_error(stream, "400 Bad Request", "invalid control request", false)?;
                    return Ok(());
                }
            };
            let reply = match daemon::control(&state.state_dir, &control) {
                Ok(reply) => reply,
                Err(error) => serde_json::json!({"ok": false, "error": error.to_string()}),
            };
            send_json(stream, "200 OK", &reply, &[], false)?;
        }
        (_, path) if path.starts_with("/api/") => {
            json_error(stream, "404 Not Found", "not found", head_only)?;
        }
        ("GET" | "HEAD", _) => {
            if !state.authenticated(&request.headers) {
                json_error(
                    stream,
                    "401 Unauthorized",
                    "authentication required",
                    head_only,
                )?;
            } else {
                let relative = request.path.trim_start_matches('/');
                let relative = if relative.is_empty() {
                    "index.html"
                } else {
                    relative
                };
                serve_static(stream, &state.webroot, relative, head_only)?;
            }
        }
        _ => {
            json_error(
                stream,
                "405 Method Not Allowed",
                "method not allowed",
                head_only,
            )?;
        }
    }
    Ok(())
}

fn login(
    request: &Request,
    peer: SocketAddr,
    stream: &mut TcpStream,
    state: &HttpState,
) -> Result<()> {
    let ip = peer.ip();
    if state.login_blocked(ip) {
        json_error(stream, "429 Too Many Requests", "too many attempts", false)?;
        return Ok(());
    }
    let login: serde_json::Value = match serde_json::from_slice(&request.body) {
        Ok(value) => value,
        Err(_) => {
            json_error(stream, "400 Bad Request", "invalid login request", false)?;
            return Ok(());
        }
    };
    let Some(password) = login.get("password").and_then(serde_json::Value::as_str) else {
        json_error(stream, "400 Bad Request", "invalid login request", false)?;
        return Ok(());
    };
    let mut password = password.to_owned();
    let ok = crypto::verify_webui_password(&password, &state.password_hash).unwrap_or(false);
    password.zeroize();
    if !ok {
        state.record_failure(ip);
        json_error(stream, "401 Unauthorized", "invalid password", false)?;
        return Ok(());
    }
    state.record_success(ip);
    let Some(token) = state.create_session() else {
        json_error(
            stream,
            "500 Internal Server Error",
            "cannot create session",
            false,
        )?;
        return Ok(());
    };
    let cookie = format!(
        "{COOKIE_NAME}={token}; Path=/; Max-Age={}; HttpOnly; SameSite=Strict",
        SESSION_TTL.as_secs()
    );
    send_json(
        stream,
        "200 OK",
        &serde_json::json!({"ok": true}),
        &[("Set-Cookie", cookie.as_str())],
        false,
    )?;
    Ok(())
}

fn serve_static(
    stream: &mut TcpStream,
    webroot: &Path,
    relative: &str,
    head_only: bool,
) -> Result<()> {
    match resolve_static(webroot, relative) {
        Ok(Some((bytes, mime))) => {
            if mime.starts_with("text/html") {
                write_response(
                    stream,
                    "200 OK",
                    mime,
                    &[
                        ("Cache-Control", "no-store"),
                        ("Content-Security-Policy", CSP),
                    ],
                    &bytes,
                    head_only,
                )?;
            } else {
                write_response(
                    stream,
                    "200 OK",
                    mime,
                    &[("Cache-Control", "no-cache")],
                    &bytes,
                    head_only,
                )?;
            }
        }
        Ok(None) => {
            write_response(
                stream,
                "404 Not Found",
                "text/plain; charset=utf-8",
                &[("Cache-Control", "no-store")],
                b"Not found\n",
                head_only,
            )?;
        }
        Err(_) => {
            write_response(
                stream,
                "400 Bad Request",
                "text/plain; charset=utf-8",
                &[("Cache-Control", "no-store")],
                b"Bad request\n",
                head_only,
            )?;
        }
    }
    Ok(())
}

fn resolve_static(webroot: &Path, relative: &str) -> Result<Option<(Vec<u8>, &'static str)>> {
    ensure!(
        !relative.is_empty()
            && !relative.starts_with('/')
            && !relative.contains(['\0', '\\', '%'])
            && relative
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && byte != b'?' && byte != b'#'),
        "invalid path"
    );
    ensure!(
        !relative
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == ".."),
        "invalid path"
    );
    let Ok(root) = fs::canonicalize(webroot) else {
        return Ok(None);
    };
    let canonical = match fs::canonicalize(root.join(relative)) {
        Ok(path) => path,
        Err(_) => return Ok(None),
    };
    ensure!(canonical.starts_with(&root), "invalid path");
    let metadata = fs::metadata(&canonical)?;
    ensure!(
        metadata.is_file() && metadata.len() <= 8 * 1024 * 1024,
        "invalid static file"
    );
    let bytes = fs::read(&canonical)?;
    Ok(Some((bytes, mime_type(&canonical))))
}

fn mime_type(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

fn webroot_path() -> PathBuf {
    if let Some(path) = std::env::var_os("ALTDB_WEBROOT").filter(|path| !path.is_empty()) {
        return PathBuf::from(path);
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.parent()
                .and_then(|bin| bin.parent().map(|module| module.join("webroot")))
        })
        .unwrap_or_else(|| PathBuf::from("/data/adb/modules/altdusb/webroot"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn static_paths_stay_inside_webroot() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("index.html"), b"<h1>ok</h1>").unwrap();
        let (bytes, mime) = resolve_static(directory.path(), "index.html")
            .unwrap()
            .unwrap();
        assert_eq!(bytes, b"<h1>ok</h1>");
        assert!(mime.starts_with("text/html"));
        for bad in [
            "../secret",
            "/etc/passwd",
            "a//b",
            "a/%2e%2e/b",
            ".",
            "a/..",
        ] {
            assert!(resolve_static(directory.path(), bad).is_err(), "{bad}");
        }
        assert!(
            resolve_static(directory.path(), "missing.js")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn sessions_require_a_valid_token() {
        let state = HttpState {
            state_dir: PathBuf::from("/tmp"),
            webroot: PathBuf::from("/tmp"),
            password_hash: crypto::webui_password_hash("correct horse").unwrap(),
            sessions: Mutex::new(HashMap::new()),
            failures: Mutex::new(HashMap::new()),
        };
        let token = state.create_session().unwrap();
        let mut headers = HashMap::new();
        headers.insert(
            "cookie".to_string(),
            format!("other=1; {COOKIE_NAME}={token}"),
        );
        assert!(state.authenticated(&headers));
        let mut bearer = HashMap::new();
        bearer.insert("authorization".to_string(), format!("Bearer {token}"));
        assert!(state.authenticated(&bearer));
        state.logout(&headers);
        assert!(!state.authenticated(&headers));
    }

    #[test]
    fn http_server_logs_in_and_forwards_control() {
        let directory = tempfile::tempdir().unwrap();
        let control_path = directory.path().join("control.sock");
        let control = std::os::unix::net::UnixListener::bind(&control_path).unwrap();
        let mock = thread::spawn(move || {
            let (mut connection, _) = control.accept().unwrap();
            let mut length = [0u8; 4];
            connection.read_exact(&mut length).unwrap();
            let mut body = vec![0; u32::from_le_bytes(length) as usize];
            connection.read_exact(&mut body).unwrap();
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(request["op"], "status");
            let reply = br#"{"ok":true,"data":{"state":"running"}}"#;
            connection
                .write_all(&(reply.len() as u32).to_le_bytes())
                .unwrap();
            connection.write_all(reply).unwrap();
        });
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let mut server = Server::start(
            vec![listener],
            directory.path().to_owned(),
            directory.path().join("webroot"),
            crypto::webui_password_hash("correct horse").unwrap(),
        )
        .unwrap();

        let login = br#"{"password":"correct horse"}"#;
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "POST /api/login HTTP/1.1\r\nHost: test\r\nContent-Length: {}\r\n\r\n",
            login.len()
        )
        .unwrap();
        stream.write_all(login).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        let token = response
            .split("Set-Cookie: altdusb_session=")
            .nth(1)
            .and_then(|rest| rest.split(';').next())
            .unwrap()
            .to_owned();

        let mut stream = TcpStream::connect(address).unwrap();
        let body = br#"{"op":"status"}"#;
        write!(
            stream,
            "POST /api/control HTTP/1.1\r\nHost: test\r\nCookie: altdusb_session={token}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .unwrap();
        stream.write_all(body).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.contains("\"state\":\"running\""), "{response}");
        mock.join().unwrap();
        server.stop();
    }

    fn raw_request(address: SocketAddr, text: &str) -> String {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(text.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }

    #[test]
    fn control_page_and_assets_require_login() {
        let directory = tempfile::tempdir().unwrap();
        let webroot = directory.path().join("webroot");
        fs::create_dir_all(webroot.join("assets")).unwrap();
        fs::write(webroot.join("index.html"), b"<title>control</title>").unwrap();
        fs::write(webroot.join("login.html"), b"<title>login page</title>").unwrap();
        fs::write(webroot.join("login.js"), b"console.log('login')").unwrap();
        fs::write(webroot.join("login.css"), b"body{}").unwrap();
        fs::write(webroot.join("assets/index-secret.js"), b"control-secret").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let mut server = Server::start(
            vec![listener],
            directory.path().to_owned(),
            webroot,
            crypto::webui_password_hash("correct horse").unwrap(),
        )
        .unwrap();

        let response = raw_request(address, "GET / HTTP/1.1\r\nHost: test\r\n\r\n");
        assert!(response.starts_with("HTTP/1.1 303 See Other"), "{response}");
        assert!(response.contains("Location: /login"), "{response}");
        assert!(!response.contains("control"));
        let response = raw_request(address, "GET /index.html HTTP/1.1\r\nHost: test\r\n\r\n");
        assert!(response.starts_with("HTTP/1.1 303 See Other"), "{response}");
        let response = raw_request(
            address,
            "GET /assets/index-secret.js HTTP/1.1\r\nHost: test\r\n\r\n",
        );
        assert!(
            response.starts_with("HTTP/1.1 401 Unauthorized"),
            "{response}"
        );
        assert!(!response.contains("control-secret"));
        let response = raw_request(address, "GET /login HTTP/1.1\r\nHost: test\r\n\r\n");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(response.contains("login page"));
        let response = raw_request(address, "GET /login.js HTTP/1.1\r\nHost: test\r\n\r\n");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(response.contains("console.log"));

        let body = r#"{"password":"correct horse"}"#;
        let request = format!(
            "POST /api/login HTTP/1.1\r\nHost: test\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let response = raw_request(address, &request);
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        let token = response
            .split("Set-Cookie: altdusb_session=")
            .nth(1)
            .and_then(|rest| rest.split(';').next())
            .unwrap()
            .to_owned();

        let request =
            format!("GET / HTTP/1.1\r\nHost: test\r\nCookie: altdusb_session={token}\r\n\r\n");
        let response = raw_request(address, &request);
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(response.contains("control"));
        let request = format!(
            "GET /assets/index-secret.js HTTP/1.1\r\nHost: test\r\nCookie: altdusb_session={token}\r\n\r\n"
        );
        let response = raw_request(address, &request);
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(response.contains("control-secret"));
        let request =
            format!("GET /login HTTP/1.1\r\nHost: test\r\nCookie: altdusb_session={token}\r\n\r\n");
        let response = raw_request(address, &request);
        assert!(response.starts_with("HTTP/1.1 303 See Other"), "{response}");
        server.stop();
    }
}
