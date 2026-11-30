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

const ADDRESS: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8765));
const SERVICE: &str = "cmrak-preview-v3";
const RELOAD: &str = r#"<script data-cmrak-preview>
(() => {
    const query = new URLSearchParams({path: location.pathname, revision: __REVISION__});
    const events = new EventSource("/_preview/events?" + query);
    events.onmessage = event => {
        events.close();
        const fragment = JSON.parse(event.data);
        if (fragment !== null) location.hash = fragment;
        location.reload();
    };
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
    pages: Mutex<HashMap<PathBuf, (u128, Option<String>)>>,
    changed: Condvar,
}

impl Updates {
    fn new() -> Self {
        Self {
            initial: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            pages: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    fn revision(&self, page: &Path) -> u128 {
        self.pages
            .lock()
            .unwrap()
            .get(page)
            .map_or(self.initial, |v| v.0)
    }

    fn publish(&self, page: PathBuf, fragment: Option<String>) {
        let mut pages = self.pages.lock().unwrap();
        let entry = pages.entry(page).or_insert((self.initial, None));
        entry.0 += 1;
        entry.1 = fragment;
        self.changed.notify_all();
    }

    fn send_next(
        &self,
        stream: &mut TcpStream,
        page: &Path,
        revision: &str,
    ) -> std::io::Result<()> {
        let seen = revision.parse::<u128>().ok();
        loop {
            let (pages, _) = self
                .changed
                .wait_timeout_while(
                    self.pages.lock().unwrap(),
                    Duration::from_secs(15),
                    |pages| seen == Some(pages.get(page).map_or(self.initial, |v| v.0)),
                )
                .unwrap();
            let current = pages.get(page);
            if seen != Some(current.map_or(self.initial, |v| v.0)) {
                let fragment =
                    serde_json::to_string(&current.and_then(|v| v.1.as_deref())).unwrap();
                drop(pages);
                return write!(stream, "data: {fragment}\n\n");
            }
            drop(pages);
            stream.write_all(b": keepalive\n\n")?;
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
    for stream in listener.incoming() {
        let stream = stream.map_err(|e| e.to_string())?;
        let root = root.clone();
        let updates = Arc::clone(&updates);
        std::thread::spawn(move || {
            let _ = respond(stream, &root, site_mode, &updates);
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

fn etag_matches(request: &str, etag: &str) -> bool {
    request
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.eq_ignore_ascii_case("if-none-match"))
        .flat_map(|(_, value)| value.split(','))
        .any(|value| {
            let value = value.trim();
            value == "*" || value.strip_prefix("W/").unwrap_or(value) == format!("\"{etag}\"")
        })
}

fn query_params(target: &str) -> HashMap<String, String> {
    let query = target.split_once('?').map_or("", |(_, query)| query);
    url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect()
}

fn respond(
    mut stream: TcpStream,
    root: &Path,
    site: bool,
    updates: &Updates,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut data = [0; 16384];
    let mut length = 0;
    while length < data.len() && !data[..length].windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut data[length..])?;
        if n == 0 {
            break;
        }
        length += n;
    }
    let Some(end) = data[..length].windows(4).position(|w| w == b"\r\n\r\n") else {
        return stream.write_all(b"HTTP/1.1 431 Request Header Fields Too Large\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
    };
    let request = String::from_utf8_lossy(&data[..end]);
    let mut first = request.lines().next().unwrap_or("").split_whitespace();
    let method = first.next().unwrap_or("");
    let target = first.next().unwrap_or("");
    let clean = target.split('?').next().unwrap_or("");
    if matches!(clean, "/_preview/shutdown" | "/_preview/notify") {
        let shutdown = clean == "/_preview/shutdown";
        let control = if shutdown { "stop" } else { "notify" };
        let headers = request
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'));
        let permitted = method == "POST"
            && !headers
                .clone()
                .any(|(name, _)| name.eq_ignore_ascii_case("origin"))
            && headers.clone().any(|(name, value)| {
                name.eq_ignore_ascii_case("x-preview-control") && value.trim() == control
            });
        if permitted && shutdown {
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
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
                return stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
            }
        }
        stream.write_all(
            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )?;
        return Ok(());
    }
    if method != "GET" && method != "HEAD" {
        stream.write_all(
            b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )?;
        return Ok(());
    }
    if clean == "/_preview/health" {
        let body =
            serde_json::json!({"service": SERVICE, "root": root, "site_reload": site}).to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{}",
            body.len(),
            if method == "HEAD" { "" } else { &body }
        )?;
        return Ok(());
    }
    if clean == "/_preview/events" && method == "GET" {
        let params = query_params(target);
        let Some(file) = params.get("path").and_then(|path| safe_file(root, path)) else {
            stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )?;
            return Ok(());
        };
        let revision = params.get("revision").map(String::as_str).unwrap_or("");
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n: connected\n\n")?;
        return updates.send_next(&mut stream, if site { root } else { &file }, revision);
    }
    let Some(file) = safe_file(root, target) else {
        stream.write_all(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )?;
        return Ok(());
    };
    if !clean.ends_with('/')
        && !clean.ends_with("/index.html")
        && file.file_name().is_some_and(|name| name == "index.html")
    {
        let query = target
            .split_once('?')
            .map_or(String::new(), |(_, query)| format!("?{query}"));
        write!(
            stream,
            "HTTP/1.1 301 Moved Permanently\r\nLocation: {clean}/{query}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )?;
        return Ok(());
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
    let etag = hash(&body);
    let cache = if html {
        "no-cache"
    } else {
        cache_policy(root, &file)
    };
    if !html && etag_matches(&request, &etag) {
        return write!(
            stream,
            "HTTP/1.1 304 Not Modified\r\nETag: \"{etag}\"\r\nCache-Control: {cache}\r\nConnection: close\r\n\r\n"
        );
    }
    let mut content_length = body.len();
    if let Some(script) = script {
        content_length += script.len();
        if method == "GET" {
            let index = body
                .windows(7)
                .rposition(|b| b.eq_ignore_ascii_case(b"</body>"))
                .unwrap_or(body.len());
            body.splice(index..index, script.bytes());
        }
    }
    let mime = mime_guess::from_path(&file).first_or_octet_stream();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nETag: \"{etag}\"\r\nCache-Control: {cache}\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        content_length
    )?;
    if method == "GET" {
        stream.write_all(&body)?;
    }
    Ok(())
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
        assert!(etag_matches(
            "GET / HTTP/1.1\r\nIf-None-Match: W/\"abc\", \"def\"\r\n",
            "abc"
        ));
        assert!(!etag_matches(
            "GET / HTTP/1.1\r\nIf-None-Match: \"other\"\r\n",
            "abc"
        ));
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
        updates.publish(page.to_owned(), Some("#章节".into()));
        let first = updates.revision(page);
        assert_ne!(initial, first);
        assert_eq!(
            updates.pages.lock().unwrap()[page].1.as_deref(),
            Some("#章节")
        );
        updates.publish(page.to_owned(), None);
        assert_ne!(updates.revision(page), first);
        assert!(updates.pages.lock().unwrap()[page].1.is_none());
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
