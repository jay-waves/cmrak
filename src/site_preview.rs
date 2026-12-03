//! Shared loopback server for generated sites.
use crate::{cli, document};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tiny_http::{Header, Method, Request, Response, Server};

const ADDRESS: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8765));
const SERVICE: &str = "cmrak-preview-v3";
const WORKER: &str = include_str!("../web/runtime/preview-worker.js");
const RELOAD: &str = r#"<script data-cmrak-preview>
(() => {
    const query = new URLSearchParams({path: location.pathname, revision: __REVISION__});
    let worker, fallback, checking, pending, reloading, polling;

    async function check() {
        if (reloading) return;
        if (checking) {
            pending = true;
            return;
        }
        checking = true;
        try {
            const response = await fetch("/_preview/revision?" + query, {
                cache: "no-store",
                signal: AbortSignal.timeout(3000)
            });
            if (response.status === 200) {
                const fragment = await response.json();
                reloading = true;
                if (fragment !== null) location.hash = fragment;
                location.reload();
            }
        } catch {
            // The worker will signal again when the server reconnects.
        } finally {
            checking = false;
        }
        if (pending) {
            pending = false;
            check();
        }
    }

    function disconnect() {
        polling = false;
        clearTimeout(fallback);
        if (worker) {
            worker.port.postMessage("disconnect");
            worker.port.close();
            worker = null;
        }
    }

    function poll() {
        disconnect();
        polling = true;
        async function tick() {
            await check();
            if (polling && !reloading) fallback = setTimeout(tick, 1000);
        }
        tick();
    }

    function connect() {
        try {
            const connection = new SharedWorker("/_preview/worker.js");
            worker = connection;
            connection.port.onmessage = check;
            connection.onerror = () => {
                if (worker === connection) poll();
            };
        } catch {
            poll();
        }
    }

    addEventListener("pagehide", disconnect);
    addEventListener("pageshow", event => {
        if (event.persisted) connect();
    });
    connect();
})();
</script>"#;

fn shared_root() -> PathBuf {
    std::env::temp_dir().join("cmrak-preview")
}

fn hash(value: &[u8]) -> String {
    format!("{:x}", Sha256::digest(value))
}

fn preview_relative_url(root: &Path, page: &Path) -> Result<String, String> {
    let root = dunce::canonicalize(root).map_err(|e| e.to_string())?;
    let page = dunce::canonicalize(page).map_err(|e| e.to_string())?;
    page.strip_prefix(&root)
        .map_err(|_| "preview page is outside preview root")?;
    let base = url::Url::from_directory_path(&root).map_err(|_| "invalid preview root")?;
    let file = url::Url::from_file_path(&page).map_err(|_| "invalid preview page")?;
    base.make_relative(&file)
        .ok_or_else(|| "invalid preview URL".to_owned())
}

// Each page has a revision. Directory previews share the root as their key.
struct Updates {
    initial: u128,
    state: Mutex<UpdateState>,
    changed: Condvar,
}

#[derive(Default)]
struct UpdateState {
    generation: u64,
    pages: HashMap<PathBuf, (u128, Option<String>)>,
}

impl Updates {
    fn new() -> Self {
        Self {
            initial: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            state: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    fn revision(&self, page: &Path) -> u128 {
        self.state
            .lock()
            .unwrap()
            .pages
            .get(page)
            .map_or(self.initial, |v| v.0)
    }

    fn publish(&self, page: PathBuf, fragment: Option<String>) {
        let mut state = self.state.lock().unwrap();
        let entry = state.pages.entry(page).or_insert((self.initial, None));
        entry.0 += 1;
        entry.1 = fragment;
        state.generation += 1;
        self.changed.notify_all();
    }

    fn update_since(&self, page: &Path, revision: Option<u128>) -> Option<Option<String>> {
        let state = self.state.lock().unwrap();
        let current = state.pages.get(page);
        (revision != Some(current.map_or(self.initial, |entry| entry.0)))
            .then(|| current.and_then(|entry| entry.1.clone()))
    }

    fn stream_changes(&self, mut stream: impl Write) -> std::io::Result<()> {
        let mut seen = self.state.lock().unwrap().generation;
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n: connected\n\n")?;
        stream.flush()?;
        loop {
            let (state, _) = self
                .changed
                .wait_timeout_while(
                    self.state.lock().unwrap(),
                    Duration::from_secs(15),
                    |state| state.generation == seen,
                )
                .unwrap();
            let generation = state.generation;
            drop(state);
            if seen == generation {
                stream.write_all(b": keepalive\n\n")?;
            } else {
                seen = generation;
                stream.write_all(b"data: changed\n\n")?;
            }
            stream.flush()?;
        }
    }
}

fn notify(
    address: SocketAddr,
    root: &Path,
    page: Option<&str>,
    fragment: Option<&str>,
) -> Result<(), String> {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("root", &hash(root.as_os_str().as_encoded_bytes()));
    if let Some(page) = page {
        query.append_pair("path", &format!("/{page}"));
    }
    if let Some(fragment) = fragment {
        query.append_pair("fragment", fragment);
    }
    let target = format!("/_preview/notify?{}", query.finish());
    let response = request(address, "POST", &target, "notify")?;
    if response.starts_with("HTTP/1.1 204 ") {
        Ok(())
    } else {
        Err("preview server refused the reload notification".into())
    }
}

fn project_name(root: &Path) -> String {
    let path = root.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    let path = path.to_lowercase();
    hash(path.as_bytes())[..16].to_owned()
}

fn request(address: SocketAddr, method: &str, path: &str, control: &str) -> Result<String, String> {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(300))
        .map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .map_err(|e| e.to_string())?;
    write!(stream, "{method} {path} HTTP/1.1\r\nHost: {address}\r\nX-Preview-Control: {control}\r\nConnection: close\r\n\r\n").map_err(|e| e.to_string())?;
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .map_err(|e| e.to_string())?;
    Ok(response)
}

fn service_version(address: SocketAddr, root: &Path, site: bool) -> Option<String> {
    let response = request(address, "GET", "/_preview/health", "health").ok()?;
    let (header, body) = response.split_once("\r\n\r\n")?;
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    if header.starts_with("HTTP/1.1 200 ")
        && value["site_reload"].as_bool().unwrap_or(false) == site
        && dunce::canonicalize(value["root"].as_str()?).ok()? == dunce::canonicalize(root).ok()?
    {
        return value["service"].as_str().map(str::to_owned);
    }
    None
}

fn ensure_server(root: &Path) -> Result<(), String> {
    fs::create_dir_all(root).map_err(|e| e.to_string())?;
    match service_version(ADDRESS, root, false).as_deref() {
        Some(SERVICE) => return Ok(()),
        Some("cmrak-preview-v2") => {
            return Err(
                "run cmrak stop once to restart the previous preview server, then rerun serve"
                    .into(),
            );
        }
        _ => {}
    }
    if TcpStream::connect_timeout(&ADDRESS, Duration::from_millis(200)).is_err() {
        #[cfg(not(windows))]
        {
            use std::process::{Command, Stdio};
            let mut child = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
            child
                .arg("__site_preview_server")
                .arg(root)
                .arg("8765")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            child
                .spawn()
                .map_err(|e| format!("cannot start preview server: {e}"))?;
        }
        #[cfg(windows)]
        spawn_windows_server(root)?;
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if service_version(ADDRESS, root, false).as_deref() == Some(SERVICE) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(format!(
        "preview service unavailable or {ADDRESS} belongs to another service"
    ))
}

#[cfg(windows)]
fn spawn_windows_server(root: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{
            CREATE_NEW_PROCESS_GROUP, CreateProcessW, DETACHED_PROCESS, PROCESS_INFORMATION,
            STARTUPINFOW,
        },
    };

    // Quote an argument according to the Windows command-line parsing rules.
    fn quote(value: &std::ffi::OsStr, output: &mut Vec<u16>) {
        output.push(b'"' as u16);
        let mut slashes = 0;
        for c in value.encode_wide() {
            if c == b'\\' as u16 {
                slashes += 1;
            } else {
                let count = if c == b'"' as u16 {
                    slashes * 2 + 1
                } else {
                    slashes
                };
                output.extend(std::iter::repeat_n(b'\\' as u16, count));
                output.push(c);
                slashes = 0;
            }
        }
        output.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2));
        output.push(b'"' as u16);
    }

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut command = Vec::new();
    for arg in [
        exe.as_os_str(),
        std::ffi::OsStr::new("__site_preview_server"),
        root.as_os_str(),
        std::ffi::OsStr::new("8765"),
    ] {
        if !command.is_empty() {
            command.push(b' ' as u16);
        }
        quote(arg, &mut command);
    }
    command.push(0);
    let application: Vec<u16> = exe
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut process: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // Disabling handle inheritance is essential: callers may have inheritable
    // pipe handles other than the three standard handles.
    let result = unsafe {
        CreateProcessW(
            application.as_ptr(),
            command.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
            std::ptr::null(),
            std::ptr::null(),
            &startup,
            &mut process,
        )
    };
    if result == 0 {
        return Err(format!(
            "cannot start preview server: {}",
            std::io::Error::last_os_error()
        ));
    }
    unsafe {
        CloseHandle(process.hThread);
        CloseHandle(process.hProcess);
    }
    Ok(())
}

/// Compile to the shared preview site and print a reusable URL.
pub fn compile(values: Vec<String>) -> Result<(), String> {
    let mut arguments = vec!["compile".to_owned()];
    let mut fragment = None;
    let mut values = values.into_iter();
    while let Some(value) = values.next() {
        if value == "--fragment" {
            fragment = Some(values.next().ok_or("--fragment requires a value")?);
        } else if let Some(value) = value.strip_prefix("--fragment=") {
            fragment = Some(value.to_owned());
        } else {
            arguments.push(value);
        }
    }
    let Some(original) = cli::parse(arguments.clone())? else {
        return Ok(());
    };
    if original.site_root.is_some()
        || original.output != original.input.with_extension("html")
        || original.standalone && arguments.iter().any(|arg| arg == "--standalone")
    {
        return Err(
            "serve INPUT manages its site output; omit output, --site-root and --standalone".into(),
        );
    }
    let root = dunce::canonicalize(original.root.as_deref().unwrap_or(Path::new(".")))
        .map_err(|e| e.to_string())?;
    let input = dunce::canonicalize(&original.input).map_err(|e| e.to_string())?;
    if crate::source_code::is_typst(&original.input) || crate::source_code::is_typst(&input) {
        return Ok(());
    }
    let relative = input
        .strip_prefix(&root)
        .map_err(|_| "input must be inside --root")?;
    let site = shared_root().join(project_name(&root)).join("md");
    arguments.push("--site-root".into());
    arguments.push(site.to_string_lossy().into_owned());
    let args = cli::parse(arguments)?.ok_or("no input")?;
    let locks = shared_root().join(".locks");
    fs::create_dir_all(&locks).map_err(|e| e.to_string())?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(locks.join(format!("{}.lock", hash(input.to_string_lossy().as_bytes()))))
        .map_err(|e| e.to_string())?;
    lock.lock()
        .map_err(|e| format!("cannot lock compilation: {e}"))?;
    document::compile(&args).map_err(|errors| {
        errors
            .into_iter()
            .map(|d| {
                format!(
                    "{}:{}:{}: error: {}",
                    args.input.display(),
                    d.line,
                    d.column,
                    d.message
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    ensure_server(&shared_root())?;
    let page = crate::site::page_path(&site.join(relative));
    let page = dunce::canonicalize(page).map_err(|e| e.to_string())?;
    let root = dunce::canonicalize(shared_root()).map_err(|e| e.to_string())?;
    let relative = preview_relative_url(&root, &page)?;
    notify(ADDRESS, &root, Some(&relative), fragment.as_deref())?;
    println!("http://{ADDRESS}/{relative}");
    Ok(())
}

pub fn stop() -> Result<(), String> {
    if !matches!(
        service_version(ADDRESS, &shared_root(), false).as_deref(),
        Some(SERVICE | "cmrak-preview-v2")
    ) {
        return Err(format!("preview service is not running on {ADDRESS}"));
    }
    let response = request(ADDRESS, "POST", "/_preview/shutdown", "stop")?;
    if response.starts_with("HTTP/1.1 200 ") {
        Ok(())
    } else {
        Err("preview service refused shutdown".into())
    }
}

pub fn serve(root: &Path, port: u16) -> Result<(), String> {
    fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let root = dunce::canonicalize(root).map_err(|e| e.to_string())?;
    let address = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
    let site_mode = dunce::canonicalize(shared_root()).ok().as_ref() != Some(&root);
    let listener = match TcpListener::bind(address) {
        Ok(listener) => listener,
        Err(error) => {
            if error.kind() == std::io::ErrorKind::AddrInUse
                && site_mode
                && service_version(address, &root, true).as_deref() == Some(SERVICE)
            {
                notify(address, &root, None, None)?;
                println!("http://{address}/");
                return Ok(());
            }
            return Err(error.to_string());
        }
    };
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    let updates = Arc::new(Updates::new());
    eprintln!(
        "Preview: http://{}/\nDirectory: {}",
        address,
        root.display()
    );
    let server = Server::from_listener(listener, None).map_err(|e| e.to_string())?;
    for request in server.incoming_requests() {
        let root = root.clone();
        let updates = Arc::clone(&updates);
        std::thread::spawn(move || {
            let _ = respond(request, &root, site_mode, &updates);
        });
    }
    Ok(())
}

fn safe_file(root: &Path, target: &str) -> Option<PathBuf> {
    let url = url::Url::parse("http://localhost/")
        .ok()?
        .join(target)
        .ok()?;
    let base = url::Url::from_directory_path(root).ok()?;
    let path = url.path().strip_prefix('/')?;
    let mut file = base.join(path).ok()?.to_file_path().ok()?;
    if file.is_dir() {
        file.push("index.html");
    }
    let file = dunce::canonicalize(file).ok()?;
    (file.starts_with(root) && file.is_file()).then_some(file)
}

// Both tools can serve the same site, so recognize both content-addressed layouts.
fn cache_policy(root: &Path, file: &Path) -> &'static str {
    let Ok(relative) = file.strip_prefix(root) else {
        return "no-cache";
    };
    let parts: Vec<_> = relative
        .components()
        .filter_map(|part| part.as_os_str().to_str())
        .collect();
    let hex = |text: &str, length: usize| {
        text.len() == length && text.bytes().all(|b| b.is_ascii_hexdigit())
    };
    let immutable = parts.windows(4).any(|p| {
        if p[0] != "_shared" || !matches!(p[1], "cmrak" | "typst") {
            return false;
        }
        if hex(p[2], 16) {
            return true;
        }
        (p[1] == "typst" && p[2] == "images")
            && p[3]
                .split_once('.')
                .is_some_and(|(digest, _)| hex(digest, 64))
    });
    if immutable {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    }
}

fn etag_matches(value: &str, etag: &str) -> bool {
    value
        .split(',')
        .map(str::trim)
        .any(|value| value == "*" || value.strip_prefix("W/").unwrap_or(value) == etag)
}

fn header(name: &'static str, value: &str) -> Header {
    Header::from_bytes(name, value).expect("ASCII response header")
}

fn query_params(target: &str) -> HashMap<String, String> {
    let query = target.split_once('?').map_or("", |(_, query)| query);
    url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect()
}

fn respond(request: Request, root: &Path, site: bool, updates: &Updates) -> std::io::Result<()> {
    let target = request.url();
    let clean = target.split('?').next().unwrap_or("");
    if matches!(clean, "/_preview/shutdown" | "/_preview/notify") {
        let shutdown = clean == "/_preview/shutdown";
        let control = if shutdown { "stop" } else { "notify" };
        let headers = request.headers();
        let permitted = request.method() == &Method::Post
            && !headers.iter().any(|h| h.field.equiv("Origin"))
            && headers
                .iter()
                .any(|h| h.field.equiv("X-Preview-Control") && h.value.as_str() == control);
        if permitted && shutdown {
            request.respond(Response::empty(200))?;
            std::process::exit(0);
        }
        if permitted {
            let mut params = query_params(target);
            let page = match (site, params.get("path")) {
                (true, None) => Some(root.to_owned()),
                (false, Some(path)) => safe_file(root, path),
                _ => None,
            };
            if let Some(page) = page
                && params.get("root") == Some(&hash(root.as_os_str().as_encoded_bytes()))
            {
                updates.publish(page, params.remove("fragment"));
                return request.respond(Response::empty(204));
            }
        }
        return request.respond(Response::empty(403));
    }
    if !matches!(request.method(), Method::Get | Method::Head) {
        return request.respond(Response::empty(405));
    }
    if clean == "/_preview/health" {
        let body =
            serde_json::json!({"service": SERVICE, "root": root, "site_reload": site}).to_string();
        return request.respond(
            Response::from_data(body)
                .with_header(header("Content-Type", "application/json"))
                .with_header(header("Cache-Control", "no-store")),
        );
    }
    if clean == "/_preview/worker.js" {
        return request.respond(
            Response::from_data(WORKER)
                .with_header(header("Content-Type", "text/javascript"))
                .with_header(header("Cache-Control", "no-cache"))
                .with_header(header("X-Content-Type-Options", "nosniff")),
        );
    }
    if clean == "/_preview/changes" && request.method() == &Method::Get {
        return updates.stream_changes(request.into_writer());
    }
    if clean == "/_preview/revision" && request.method() == &Method::Get {
        let params = query_params(target);
        let Some(file) = params.get("path").and_then(|path| safe_file(root, path)) else {
            return request.respond(Response::empty(404));
        };
        let revision = params.get("revision").and_then(|value| value.parse().ok());
        let cache = header("Cache-Control", "no-store");
        return match updates.update_since(if site { root } else { &file }, revision) {
            Some(fragment) => request.respond(
                Response::from_data(serde_json::to_vec(&fragment).unwrap())
                    .with_header(header("Content-Type", "application/json"))
                    .with_header(cache),
            ),
            None => request.respond(Response::empty(204).with_header(cache)),
        };
    }
    let Some(file) = safe_file(root, target) else {
        return request.respond(Response::empty(404));
    };
    if !clean.ends_with('/')
        && !clean.ends_with("/index.html")
        && file.file_name().is_some_and(|name| name == "index.html")
    {
        let query = target
            .split_once('?')
            .map_or(String::new(), |(_, query)| format!("?{query}"));
        let Ok(location) = Header::from_bytes("Location", format!("{clean}/{query}")) else {
            return request.respond(Response::empty(400));
        };
        return request.respond(Response::empty(301).with_header(location));
    }
    let html = file
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"));
    // Read the published revision before the HTML so a concurrent compile
    // cannot pair an older page with a newer revision.
    let script = html.then(|| {
        let revision = updates.revision(if site { root } else { &file });
        RELOAD.replace("__REVISION__", &format!("\"{revision}\""))
    });
    let mut body = fs::read(&file)?;
    let etag = format!("\"{}\"", hash(&body));
    let cache = if html {
        "no-cache"
    } else {
        cache_policy(root, &file)
    };
    let cache_header = header("Cache-Control", cache);
    let etag_header = header("ETag", &etag);
    if !html
        && request
            .headers()
            .iter()
            .any(|h| h.field.equiv("If-None-Match") && etag_matches(h.value.as_str(), &etag))
    {
        return request.respond(
            Response::empty(304)
                .with_header(etag_header)
                .with_header(cache_header),
        );
    }
    if let Some(script) = script {
        let index = body
            .windows(7)
            .rposition(|b| b.eq_ignore_ascii_case(b"</body>"))
            .unwrap_or(body.len());
        body.splice(index..index, script.bytes());
    }
    let mime = mime_guess::from_path(&file).first_or_octet_stream();
    request.respond(
        Response::from_data(body)
            .with_chunked_threshold(usize::MAX)
            .with_header(header("Content-Type", mime.as_ref()))
            .with_header(header("X-Content-Type-Options", "nosniff"))
            .with_header(etag_header)
            .with_header(cache_header),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cache_only_content_addressed_resources_and_match_etags() {
        let root = Path::new("/site");
        for file in [
            "/site/_shared/cmrak/0123456789abcdef/style.css",
            "/site/project/_shared/typst/0123456789abcdef/monaspace.woff",
            "/site/_shared/typst/images/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.svg",
        ] {
            assert!(cache_policy(root, Path::new(file)).contains("immutable"));
        }
        for file in ["/site/index.html", "/site/_shared/typst/latest/theme.css"] {
            assert_eq!(cache_policy(root, Path::new(file)), "no-cache");
        }
        assert!(etag_matches("W/\"abc\", \"def\"", "\"abc\""));
        assert!(!etag_matches("\"other\"", "\"abc\""));
    }

    #[test]
    fn file_routes_stay_under_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        fs::create_dir(root.join("nested")).unwrap();
        fs::write(root.join("nested/index.html"), "hello").unwrap();
        assert_eq!(
            safe_file(&root, "/nested/?v=1"),
            Some(root.join("nested/index.html"))
        );
        assert!(safe_file(&root, "/%2e%2e/etc/passwd").is_none());
    }
    #[test]
    fn notifications_keep_fragment_and_advance_for_unchanged_pages() {
        let updates = Updates::new();
        let page = Path::new("index.html");
        let initial = updates.revision(page);
        assert_eq!(updates.update_since(page, Some(initial)), None);
        updates.publish(page.to_owned(), Some("#章节".into()));
        let first = updates.revision(page);
        assert_ne!(initial, first);
        assert_eq!(
            updates.update_since(page, Some(initial)),
            Some(Some("#章节".into()))
        );
        updates.publish(page.to_owned(), None);
        assert_ne!(updates.revision(page), first);
        assert_eq!(updates.update_since(page, Some(first)), Some(None));
        assert_eq!(updates.revision(Path::new("other.html")), initial);
    }
    #[test]
    fn preview_url_is_encoded_and_rejects_outside_pages() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("preview");
        let page = root.join("空 格").join("index.html");
        fs::create_dir_all(page.parent().unwrap()).unwrap();
        fs::write(&page, "test").unwrap();
        assert_eq!(
            preview_relative_url(&root, &page).unwrap(),
            "%E7%A9%BA%20%E6%A0%BC/index.html"
        );
        let outside = dir.path().join("outside.html");
        fs::write(&outside, "test").unwrap();
        assert!(preview_relative_url(&root, &outside).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn preview_url_normalizes_root_alias() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("preview");
        fs::create_dir(&root).unwrap();
        let page = root.join("index.html");
        fs::write(&page, "test").unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        assert_eq!(preview_relative_url(&alias, &page).unwrap(), "index.html");
    }
    #[test]
    fn project_ids_are_stable_and_distinct() {
        assert_eq!(project_name(Path::new("/a")), project_name(Path::new("/a")));
        assert_ne!(project_name(Path::new("/a")), project_name(Path::new("/b")));
    }
}
