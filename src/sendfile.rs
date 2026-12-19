//! `X-Sendfile` for PHP worker responses (doc/PHP_WORKER.md, "X-Sendfile").
//!
//! A location with `php.sendfile_root` lets the application answer with an
//! `X-Sendfile` header naming a file beneath that root instead of sending the
//! file's bytes through the worker protocol. Hamster opens the file with the
//! same opened-handle containment as a static location, applies the host's
//! access rules and the PHP-source denial, and serves it with validators,
//! conditional requests and ranges. The header never reaches the client.
//!
//! The value is never trusted as a path on its own: an absolute value is
//! accepted only when it lies beneath the root, which is stripped first, and
//! every value is then reduced to plain name components, so `..`, a drive or
//! a stream name cannot name anything else.

use std::{
    io,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use hyper::{
    HeaderMap, Method, Request, StatusCode,
    header::{
        ACCEPT_RANGES, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
        HeaderName, HeaderValue, IF_MATCH, IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE,
        IF_UNMODIFIED_SINCE, LAST_MODIFIED, RANGE, SERVER, TRANSFER_ENCODING,
    },
};

use crate::{
    access::{AccessPolicy, is_php_source},
    handler::{HandlerResponse, simple_response},
    php_worker::PhpWorkerPool,
    request_body::RequestBody,
    static_files::{self, FileContent, Lookup, ResolvedFile, StaticIo},
    transport::ConnectionInfo,
};

/// The response header an application sets to hand a file to Hamster.
pub(crate) const X_SENDFILE: HeaderName = HeaderName::from_static("x-sendfile");
/// The request header Symfony's `BinaryFileResponse` (and so Laravel's
/// `response()->download()` / `->file()`) reads to decide whether to send the
/// file itself or only name it. Set by Hamster, never taken from the client.
const X_SENDFILE_TYPE: HeaderName = HeaderName::from_static("x-sendfile-type");

/// Application headers the file response decides instead: they describe the
/// bytes, which now come from the file, not from the application.
const REPRESENTATION_HEADERS: [HeaderName; 8] = [
    ACCEPT_RANGES,
    CONTENT_ENCODING,
    CONTENT_LENGTH,
    CONTENT_RANGE,
    ETAG,
    LAST_MODIFIED,
    SERVER,
    TRANSFER_ENCODING,
];

/// The request headers that decide a conditional or ranged file response.
const CONDITION_HEADERS: [HeaderName; 6] = [
    IF_MATCH,
    IF_NONE_MATCH,
    IF_MODIFIED_SINCE,
    IF_UNMODIFIED_SINCE,
    RANGE,
    IF_RANGE,
];

pub struct Sendfile {
    /// Canonical, as a static location's root.
    root: PathBuf,
    /// Other spellings of the root an application may use in an absolute
    /// value, such as the configured path or, on Windows, the canonical path
    /// without its `\\?\` prefix. Stripped, never trusted: the remainder is
    /// still resolved beneath `root`.
    aliases: Vec<PathBuf>,
    access: Arc<AccessPolicy>,
    inline: bool,
}

/// Why an `X-Sendfile` value was not served.
#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    /// Not a path beneath the root at all: the application named something
    /// it may not, or produced an unusable value.
    Invalid,
    /// A path beneath the root that names no regular file, or one the access
    /// rules deny, answered as a static location would.
    NotFound,
}

impl Sendfile {
    pub(crate) fn new(root: PathBuf, configured: PathBuf, access: Arc<AccessPolicy>) -> Self {
        let mut aliases = Vec::new();
        if configured != root {
            aliases.push(configured);
        }
        #[cfg(windows)]
        if let Some(plain) = root
            .to_str()
            .and_then(|root| root.strip_prefix(r"\\?\"))
            .filter(|plain| !plain.starts_with("UNC\\"))
        {
            aliases.push(PathBuf::from(plain));
        }
        let inline = StaticIo::Auto.runs_inline(&root);
        Self {
            root,
            aliases,
            access,
            inline,
        }
    }

    pub(crate) async fn serve(
        &self,
        pool: &PhpWorkerPool,
        mut request: Request<RequestBody>,
        connection: ConnectionInfo,
        body_read_timeout: Duration,
    ) -> HandlerResponse {
        let method = request.method().clone();
        let conditions = condition_headers(request.headers());
        request
            .headers_mut()
            .insert(X_SENDFILE_TYPE, HeaderValue::from_static("X-Sendfile"));
        let response = pool
            .serve_http(request, connection, body_read_timeout)
            .await;
        self.apply(&method, &conditions, response).await
    }

    /// Replaces a response carrying `X-Sendfile` with the file it names.
    async fn apply(
        &self,
        method: &Method,
        conditions: &HeaderMap,
        mut response: HandlerResponse,
    ) -> HandlerResponse {
        let Some(value) = response.headers_mut().remove(X_SENDFILE) else {
            return response;
        };
        // Only a plain 200 hands over its body; any other status keeps the
        // application's own body, without the header.
        if response.status() != StatusCode::OK {
            return response;
        }
        let file = match self.resolve(value.as_bytes()).await {
            Ok(file) => file,
            Err(Refusal::NotFound) => return simple_response(StatusCode::NOT_FOUND, "Not Found"),
            Err(Refusal::Invalid) => {
                log_warn!(
                    "X-Sendfile value {:?} does not name a file beneath {}",
                    String::from_utf8_lossy(value.as_bytes()),
                    self.root.display()
                );
                return simple_response(StatusCode::INTERNAL_SERVER_ERROR, "Invalid X-Sendfile");
            }
        };
        let mut served = static_files::opened_response(method, conditions, file, false);
        merge_application_headers(&mut served, response.headers());
        let mut extensions = std::mem::take(response.extensions_mut());
        extensions.extend(std::mem::take(served.extensions_mut()));
        *served.extensions_mut() = extensions;
        served
    }

    async fn resolve(&self, value: &[u8]) -> Result<ResolvedFile, Refusal> {
        let relative = self.relative(value)?;
        let root = self.root.clone();
        let lookup = if self.inline {
            static_files::lookup_within(&root, &relative)
        } else {
            tokio::task::spawn_blocking(move || static_files::lookup_within(&root, &relative))
                .await
                .unwrap_or_else(|error| Err(io::Error::other(error)))
        };
        let (path, file, length, modified) = match lookup {
            Ok(Lookup::File {
                path,
                file,
                length,
                modified,
            }) => (path, file, length, modified),
            Ok(Lookup::Missing | Lookup::Directory) => return Err(Refusal::NotFound),
            Ok(Lookup::Outside) => return Err(Refusal::Invalid),
            Err(error) => {
                log_error!(
                    "X-Sendfile lookup beneath {} failed: {error}",
                    self.root.display()
                );
                return Err(Refusal::NotFound);
            }
        };
        if self.access.denies_final_path(&self.root, &path) || is_php_source(&path) {
            return Err(Refusal::NotFound);
        }
        Ok(ResolvedFile {
            path,
            content: FileContent::Open(file),
            length,
            modified,
            encoding: None,
            inline: self.inline,
            version: None,
        })
    }

    /// The value as plain name components beneath the root.
    fn relative(&self, value: &[u8]) -> Result<PathBuf, Refusal> {
        let value = std::str::from_utf8(value).map_err(|_| Refusal::Invalid)?;
        let path = Path::new(value);
        let rest = std::iter::once(&self.root)
            .chain(&self.aliases)
            .find_map(|root| path.strip_prefix(root).ok())
            .unwrap_or(path);
        let mut relative = PathBuf::new();
        for component in rest.components() {
            match component {
                // A leading `/` means the root itself, as in a URL path.
                Component::RootDir | Component::CurDir => {}
                Component::Normal(name) => {
                    let name = name.to_str().ok_or(Refusal::Invalid)?;
                    if name.contains(['\\', '\0']) || (cfg!(windows) && name.contains(':')) {
                        return Err(Refusal::Invalid);
                    }
                    relative.push(name);
                }
                Component::ParentDir | Component::Prefix(_) => return Err(Refusal::Invalid),
            }
        }
        if relative.as_os_str().is_empty() {
            return Err(Refusal::Invalid);
        }
        Ok(relative)
    }
}

fn condition_headers(headers: &HeaderMap) -> HeaderMap {
    let mut conditions = HeaderMap::new();
    for name in &CONDITION_HEADERS {
        for value in headers.get_all(name) {
            conditions.append(name.clone(), value.clone());
        }
    }
    conditions
}

/// Carries the application's headers (`Content-Disposition`, `Cache-Control`,
/// cookies) onto the file response. Its `Content-Type` replaces the one
/// guessed from the extension only on a response that carries the file.
fn merge_application_headers(served: &mut HandlerResponse, application: &HeaderMap) {
    let carries_file = matches!(
        served.status(),
        StatusCode::OK | StatusCode::PARTIAL_CONTENT
    );
    let target = served.headers_mut();
    for name in application.keys() {
        if REPRESENTATION_HEADERS.contains(name) {
            continue;
        }
        if name == CONTENT_TYPE {
            if carries_file && let Some(value) = application.get(name) {
                target.insert(CONTENT_TYPE, value.clone());
            }
            continue;
        }
        if target.contains_key(name) {
            continue;
        }
        for value in application.get_all(name) {
            target.append(name.clone(), value.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::response_body::ResponseBody;
    use bytes::Bytes;
    use http_body_util::BodyExt;
    use hyper::Response;

    struct Root(PathBuf);

    impl Root {
        fn new(name: &str) -> Self {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "hamster-sendfile-{name}-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(path.join("files/.private")).unwrap();
            std::fs::write(path.join("files/report.txt"), b"plain report").unwrap();
            std::fs::write(path.join("files/.private/key"), b"secret").unwrap();
            std::fs::write(path.join("files/source.php"), b"<?php").unwrap();
            std::fs::write(path.join("outside.txt"), b"outside").unwrap();
            Self(path)
        }

        fn sendfile(&self) -> Sendfile {
            let root = std::fs::canonicalize(self.0.join("files")).unwrap();
            Sendfile::new(
                root,
                self.0.join("files"),
                Arc::new(AccessPolicy::default()),
            )
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn application(value: &str) -> HandlerResponse {
        let mut response = Response::new(ResponseBody::buffered(Bytes::from_static(b"ignored")));
        let headers = response.headers_mut();
        headers.insert(X_SENDFILE, HeaderValue::from_str(value).unwrap());
        headers.insert(
            "content-disposition",
            HeaderValue::from_static("attachment; filename=\"report.txt\""),
        );
        headers.append("set-cookie", HeaderValue::from_static("a=1"));
        headers.append("set-cookie", HeaderValue::from_static("b=2"));
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
        headers.insert(ETAG, HeaderValue::from_static("\"application\""));
        response
    }

    async fn body(response: HandlerResponse) -> Bytes {
        response.into_body().collect().await.unwrap().to_bytes()
    }

    #[test]
    fn reduces_values_to_names_beneath_the_root() {
        let root = Root::new("relative");
        let sendfile = root.sendfile();
        let absolute = sendfile.root.join("a/b.pdf");
        let configured = root.0.join("files/a/b.pdf");
        for (value, expected) in [
            ("report.txt", Some("report.txt")),
            ("/report.txt", Some("report.txt")),
            ("./a/./b.pdf", Some("a/b.pdf")),
            (absolute.to_str().unwrap(), Some("a/b.pdf")),
            (configured.to_str().unwrap(), Some("a/b.pdf")),
            // Not beneath the root: read as a name beneath it instead.
            ("/etc/passwd", Some("etc/passwd")),
            ("../outside.txt", None),
            ("a/../../outside.txt", None),
            ("a\\..\\b", None),
            ("", None),
            ("/", None),
        ] {
            assert_eq!(
                sendfile.relative(value.as_bytes()).ok(),
                expected.map(PathBuf::from),
                "{value:?}"
            );
        }
        assert_eq!(sendfile.relative(b"\xff.pdf"), Err(Refusal::Invalid));
    }

    #[tokio::test]
    async fn serves_the_named_file_with_the_application_headers() {
        let root = Root::new("serve");
        let response = root
            .sendfile()
            .apply(&Method::GET, &HeaderMap::new(), application("/report.txt"))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        assert!(headers.get(X_SENDFILE).is_none());
        assert_eq!(headers[CONTENT_TYPE], "text/plain; charset=utf-8");
        assert_eq!(headers[CONTENT_LENGTH], "12");
        assert_eq!(headers[ACCEPT_RANGES], "bytes");
        assert_ne!(headers[ETAG], "\"application\"");
        assert_eq!(
            headers["content-disposition"],
            "attachment; filename=\"report.txt\""
        );
        assert_eq!(headers.get_all("set-cookie").iter().count(), 2);
        assert_eq!(body(response).await, Bytes::from_static(b"plain report"));

        // A type the application chose replaces the one guessed from the name.
        let mut chosen = application("report.txt");
        chosen.headers_mut().insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/x-report"),
        );
        let response = root
            .sendfile()
            .apply(&Method::GET, &HeaderMap::new(), chosen)
            .await;
        assert_eq!(response.headers()[CONTENT_TYPE], "application/x-report");
    }

    #[tokio::test]
    async fn honours_ranges_and_validators() {
        let root = Root::new("range");
        let sendfile = root.sendfile();
        let mut conditions = HeaderMap::new();
        conditions.insert(RANGE, HeaderValue::from_static("bytes=1-3"));
        let response = sendfile
            .apply(&Method::GET, &conditions, application("report.txt"))
            .await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[CONTENT_RANGE], "bytes 1-3/12");
        let etag = response.headers()[ETAG].clone();
        assert_eq!(body(response).await, Bytes::from_static(b"lai"));

        let mut conditions = HeaderMap::new();
        conditions.insert(IF_NONE_MATCH, etag);
        let response = sendfile
            .apply(&Method::GET, &conditions, application("report.txt"))
            .await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert!(body(response).await.is_empty());
    }

    #[tokio::test]
    async fn refuses_what_a_static_location_would_not_serve() {
        let root = Root::new("refuse");
        let sendfile = root.sendfile();
        for (value, status) in [
            ("missing.txt", StatusCode::NOT_FOUND),
            (".private/key", StatusCode::NOT_FOUND),
            ("source.php", StatusCode::NOT_FOUND),
            ("/", StatusCode::INTERNAL_SERVER_ERROR),
            ("../outside.txt", StatusCode::INTERNAL_SERVER_ERROR),
        ] {
            let response = sendfile
                .apply(&Method::GET, &HeaderMap::new(), application(value))
                .await;
            assert_eq!(response.status(), status, "{value:?}");
            assert!(response.headers().get(X_SENDFILE).is_none());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_a_link_out_of_the_root() {
        let root = Root::new("link");
        std::os::unix::fs::symlink(root.0.join("outside.txt"), root.0.join("files/link.txt"))
            .unwrap();
        let response = root
            .sendfile()
            .apply(&Method::GET, &HeaderMap::new(), application("link.txt"))
            .await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[cfg(windows)]
    fn set_junction(link: &Path, target: &Path) -> std::io::Result<()> {
        use std::os::windows::ffi::OsStrExt;

        const GENERIC_WRITE: u32 = 0x4000_0000;
        const FILE_SHARE_ALL: u32 = 0x0000_0007;
        const OPEN_EXISTING: u32 = 3;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
        const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
        const INVALID_HANDLE_VALUE: *mut std::ffi::c_void = -1_isize as *mut std::ffi::c_void;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateFileW(
                name: *const u16,
                desired_access: u32,
                share_mode: u32,
                security: *const std::ffi::c_void,
                creation: u32,
                flags: u32,
                template: *mut std::ffi::c_void,
            ) -> *mut std::ffi::c_void;
            fn DeviceIoControl(
                device: *mut std::ffi::c_void,
                io_control_code: u32,
                in_buffer: *const u8,
                in_size: u32,
                out_buffer: *mut u8,
                out_size: u32,
                bytes_returned: *mut u32,
                overlapped: *mut std::ffi::c_void,
            ) -> i32;
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        }

        let link_wide: Vec<u16> = link
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let print_str = target.to_string_lossy();
        let print_str = print_str.strip_prefix(r"\\?\").unwrap_or(&print_str);
        let substitute_str = format!(r"\??\{print_str}");

        let substitute: Vec<u16> = substitute_str.encode_utf16().collect();
        let print: Vec<u16> = print_str.encode_utf16().collect();
        let substitute_bytes = (substitute.len() * 2) as u16;
        let print_bytes = (print.len() * 2) as u16;
        let print_offset = substitute_bytes + 2;
        let data_length = 8 + substitute_bytes + 2 + print_bytes + 2;

        let mut buffer = Vec::with_capacity(8 + usize::from(data_length));
        buffer.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
        buffer.extend_from_slice(&data_length.to_le_bytes());
        buffer.extend_from_slice(&0_u16.to_le_bytes());
        buffer.extend_from_slice(&0_u16.to_le_bytes());
        buffer.extend_from_slice(&substitute_bytes.to_le_bytes());
        buffer.extend_from_slice(&print_offset.to_le_bytes());
        buffer.extend_from_slice(&print_bytes.to_le_bytes());
        for unit in substitute.into_iter().chain(std::iter::once(0)) {
            buffer.extend_from_slice(&unit.to_le_bytes());
        }
        for unit in print.into_iter().chain(std::iter::once(0)) {
            buffer.extend_from_slice(&unit.to_le_bytes());
        }

        let handle = unsafe {
            CreateFileW(
                link_wide.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_ALL,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        let mut returned = 0_u32;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_SET_REPARSE_POINT,
                buffer.as_ptr(),
                buffer.len() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        let error = if ok == 0 {
            Some(std::io::Error::last_os_error())
        } else {
            None
        };
        unsafe {
            CloseHandle(handle);
        }
        match error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    #[cfg(windows)]
    fn remove_junctions(directory: &Path) {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink()
                || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            {
                let _ = std::fs::remove_dir(&path);
            } else if metadata.is_dir() {
                remove_junctions(&path);
            }
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn refuses_a_link_out_of_the_root() {
        let root = Root::new("link");
        let outside_dir = root.0.join("outside-dir");
        let escape = root.0.join("files").join("escape");
        std::fs::create_dir(&outside_dir).unwrap();
        std::fs::create_dir(&escape).unwrap();
        std::fs::write(outside_dir.join("outside.txt"), b"outside").unwrap();
        set_junction(&escape, &outside_dir).unwrap();
        let response = root
            .sendfile()
            .apply(
                &Method::GET,
                &HeaderMap::new(),
                application("escape/outside.txt"),
            )
            .await;
        remove_junctions(&root.0);
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// `lookup_within` decides on the opened descriptor like the static
    /// path, which `tests/containment_race.rs` races; this races it here.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_name_swapped_under_it_never_serves_outside_the_root() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let root = Root::new("race");
        let sendfile = Arc::new(root.sendfile());
        let files = sendfile.root.clone();
        let outside = root.0.join("outside.txt");
        let stop = Arc::new(AtomicBool::new(false));
        let swapper = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut round = 0_u64;
                while !stop.load(Ordering::Relaxed) {
                    let fresh = files.join(format!(".swap-{round}"));
                    let made = if round.is_multiple_of(2) {
                        std::os::unix::fs::symlink(&outside, &fresh)
                    } else {
                        std::fs::write(&fresh, b"plain report")
                    };
                    if made.is_ok() {
                        let _ = std::fs::rename(&fresh, files.join("swapped.txt"));
                    }
                    round += 1;
                }
            })
        };
        let (mut served, mut refused) = (0, 0);
        let deadline = std::time::Instant::now() + Duration::from_millis(1500);
        while std::time::Instant::now() < deadline {
            let response = sendfile
                .apply(&Method::GET, &HeaderMap::new(), application("swapped.txt"))
                .await;
            let status = response.status();
            let bytes = body(response).await;
            assert!(!bytes.starts_with(b"outside"), "served {bytes:?}");
            match status {
                StatusCode::OK => served += 1,
                StatusCode::NOT_FOUND | StatusCode::INTERNAL_SERVER_ERROR => refused += 1,
                other => panic!("unexpected {other}"),
            }
        }
        stop.store(true, Ordering::Relaxed);
        swapper.join().unwrap();
        assert!(
            served > 0 && refused > 0,
            "{served} served, {refused} refused"
        );
    }

    /// Windows counterpart: retargets a directory junction under `sendfile_root`
    /// atomically in place between an inside directory and an outside directory
    /// while concurrent requests resolve through `lookup_within`.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_name_swapped_under_it_never_serves_outside_the_root() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let root = Root::new("race");
        let inside_dir = root.0.join("files").join("inside");
        let outside_dir = root.0.join("outside-dir");
        let live = root.0.join("files").join("flip");
        for dir in [&inside_dir, &outside_dir, &live] {
            std::fs::create_dir(dir).unwrap();
        }
        std::fs::write(inside_dir.join("report.txt"), b"plain report").unwrap();
        std::fs::write(outside_dir.join("report.txt"), b"outside").unwrap();
        set_junction(&live, &inside_dir).unwrap();

        let sendfile = Arc::new(root.sendfile());
        let stop = Arc::new(AtomicBool::new(false));
        let swapper = {
            let stop = Arc::clone(&stop);
            let live = live.clone();
            let inside_dir = inside_dir.clone();
            let outside_dir = outside_dir.clone();
            std::thread::spawn(move || {
                let mut round = 0_u64;
                while !stop.load(Ordering::Relaxed) {
                    let target = if round.is_multiple_of(2) {
                        &outside_dir
                    } else {
                        &inside_dir
                    };
                    let _ = set_junction(&live, target);
                    round += 1;
                }
            })
        };
        let deadline = std::time::Instant::now() + Duration::from_millis(1500);
        let mut clients = Vec::new();
        for _ in 0..4 {
            let sendfile = Arc::clone(&sendfile);
            clients.push(tokio::spawn(async move {
                let (mut served, mut refused) = (0_u64, 0_u64);
                while std::time::Instant::now() < deadline {
                    let response = sendfile
                        .apply(
                            &Method::GET,
                            &HeaderMap::new(),
                            application("flip/report.txt"),
                        )
                        .await;
                    let status = response.status();
                    let bytes = body(response).await;
                    assert!(!bytes.starts_with(b"outside"), "served {bytes:?}");
                    match status {
                        StatusCode::OK => {
                            assert_eq!(bytes, Bytes::from_static(b"plain report"));
                            served += 1;
                        }
                        StatusCode::NOT_FOUND | StatusCode::INTERNAL_SERVER_ERROR => refused += 1,
                        other => panic!("unexpected {other}"),
                    }
                }
                (served, refused)
            }));
        }
        let (mut served, mut refused) = (0_u64, 0_u64);
        for client in clients {
            let (s, r) = client.await.unwrap();
            served += s;
            refused += r;
        }
        stop.store(true, Ordering::Relaxed);
        swapper.join().unwrap();
        remove_junctions(&root.0);
        assert!(
            served > 0 && refused > 0,
            "{served} served, {refused} refused"
        );
    }

    #[tokio::test]
    async fn leaves_other_responses_alone_but_strips_the_header() {
        let root = Root::new("passthrough");
        let sendfile = root.sendfile();
        let plain = Response::new(ResponseBody::buffered(Bytes::from_static(b"page")));
        let response = sendfile.apply(&Method::GET, &HeaderMap::new(), plain).await;
        assert_eq!(body(response).await, Bytes::from_static(b"page"));

        let mut redirect = application("report.txt");
        *redirect.status_mut() = StatusCode::FOUND;
        let response = sendfile
            .apply(&Method::GET, &HeaderMap::new(), redirect)
            .await;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert!(response.headers().get(X_SENDFILE).is_none());
        assert_eq!(body(response).await, Bytes::from_static(b"ignored"));
    }

    #[tokio::test]
    async fn head_gets_the_headers_without_the_file() {
        let root = Root::new("head");
        let response = root
            .sendfile()
            .apply(&Method::HEAD, &HeaderMap::new(), application("report.txt"))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CONTENT_LENGTH], "12");
        assert!(body(response).await.is_empty());
    }
}
