use std::{
    borrow::Cow,
    convert::Infallible,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use bytes::Bytes;
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode,
    header::{
        ACCEPT_RANGES, ALLOW, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
        HeaderValue, LAST_MODIFIED, SERVER, VARY,
    },
};

use crate::{
    access::{AccessPolicy, is_php_source},
    conditional::{self, Precondition, RangeDecision, Validators},
    config::SERVER_NAME,
    content_coding::{Candidates, Encoding, Precompressed},
    request_body::RequestBody,
    response_body::ResponseBody,
};

const INDEX_FILE: &str = "index.html";
/// A GET for a file of at most this many bytes reads it in the step that
/// opened and validated it, instead of streaming it through later reads. One
/// request then costs at most one blocking-pool round trip, and the memory it
/// holds is bounded by this size. A larger file streams, in reads on the
/// thread [`StaticIo`] chose.
const SMALL_FILE: u64 = 64 * 1_024;

/// Where a static request opens, validates and (for a small GET) reads its
/// file. The work is the same either way; only the thread differs.
///
/// Handing it to Tokio's blocking pool costs a thread wake-up and a second
/// one to resume the connection task. On Linux, with the file in the page
/// cache, that hand-off measured about three times the cost of the system
/// calls themselves (doc/BENCHMARKS.md, 2026-12-12). Doing the work on the
/// connection's own runtime thread removes it, at the price of stalling that
/// thread while a system call blocks. That is a good trade on a local disk,
/// where a cold read is bounded, and a bad one on a network or user-space
/// filesystem, where a call can hang for as long as the server does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StaticIo {
    /// Inline on Linux when the document root is on a local filesystem the
    /// server recognises; the blocking pool everywhere else.
    #[default]
    Auto,
    /// Always on the connection's runtime thread.
    Inline,
    /// Always on Tokio's blocking pool.
    BlockingPool,
}

impl StaticIo {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "inline" => Some(Self::Inline),
            "blocking_pool" => Some(Self::BlockingPool),
            _ => None,
        }
    }

    /// Decides once, when the handler is built for a configuration
    /// generation, whether requests under `document_root` run inline.
    pub(crate) fn runs_inline(self, document_root: &Path) -> bool {
        match self {
            Self::Inline => true,
            Self::BlockingPool => false,
            Self::Auto => on_local_filesystem(document_root),
        }
    }
}

/// Filesystems whose calls complete from the page cache or a local device.
/// Anything not listed (NFS, CIFS/SMB, FUSE, 9p, Ceph, ...) or not found keeps
/// the blocking pool.
#[cfg(target_os = "linux")]
const LOCAL_FILESYSTEMS: &[&str] = &[
    "ext2", "ext3", "ext4", "xfs", "btrfs", "tmpfs", "ramfs", "overlay", "zfs", "f2fs", "squashfs",
    "erofs", "bcachefs",
];

#[cfg(target_os = "linux")]
fn on_local_filesystem(document_root: &Path) -> bool {
    std::fs::read_to_string("/proc/self/mountinfo")
        .ok()
        .and_then(|table| filesystem_type(&table, document_root))
        .is_some_and(|kind| LOCAL_FILESYSTEMS.contains(&kind.as_str()))
}

#[cfg(not(target_os = "linux"))]
fn on_local_filesystem(_document_root: &Path) -> bool {
    false
}

/// The type of the filesystem mounted most specifically over `path`, read
/// from a `/proc/self/mountinfo` table. Later lines win ties, as a later mount
/// on the same point hides the earlier one.
#[cfg(target_os = "linux")]
fn filesystem_type(table: &str, path: &Path) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for line in table.lines() {
        let Some((mount, rest)) = line.split_once(" - ") else {
            continue;
        };
        let Some(point) = mount.split(' ').nth(4) else {
            continue;
        };
        let Some(kind) = rest.split(' ').next() else {
            continue;
        };
        let point = PathBuf::from(unescape_mount_field(point));
        if !path.starts_with(&point) {
            continue;
        }
        let depth = point.components().count();
        if best
            .as_ref()
            .is_none_or(|(best_depth, _)| depth >= *best_depth)
        {
            best = Some((depth, kind.to_owned()));
        }
    }
    best.map(|(_, kind)| kind)
}

/// mountinfo writes space, tab, newline and backslash as three-digit octal
/// escapes.
#[cfg(target_os = "linux")]
fn unescape_mount_field(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\'
            && index + 3 < bytes.len()
            && bytes[index + 1..=index + 3]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let value = bytes[index + 1..=index + 3]
                .iter()
                .fold(0_u32, |value, digit| value * 8 + u32::from(digit - b'0'));
            if let Ok(byte) = u8::try_from(value) {
                out.push(byte);
                index += 4;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PathError {
    InvalidEncoding,
    Traversal,
}

#[derive(Debug)]
enum FileError {
    BadRequest,
    Forbidden,
    NotFound,
    /// The opened handle's final location could not be determined, so its
    /// containment is unknown and it must not be served.
    FinalPath(io::Error),
    Io(io::Error),
}

pub(crate) struct ResolvedFile {
    /// Location of the served object: the final resolved location of the
    /// opened handle, which is also what containment checked.
    pub(crate) path: PathBuf,
    pub(crate) content: FileContent,
    pub(crate) length: u64,
    /// Modification time of the opened handle, for the validators.
    pub(crate) modified: Option<SystemTime>,
    /// Set when the content is a precompressed sidecar; `path` is then still
    /// the file the request named, which decides the media type.
    pub(crate) encoding: Option<Encoding>,
    /// Set when the location's [`StaticIo`] runs inline: an opened handle is
    /// then streamed by reads on the connection's thread as well.
    pub(crate) inline: bool,
    /// Which version of the file's content this is, when a cache keyed on it
    /// may hold a transformed copy (the compression cache). A whole-file `GET`
    /// response then carries it as an extension.
    pub(crate) version: Option<FileVersion>,
}

/// One version of one file's content, as the opened handle's metadata names
/// it, for caches of transformed copies (doc/COMPRESSION.md, "Cache").
///
/// It is the device and inode, which name the file, with its status change
/// time and length. Writing the file, truncating it or renaming another file
/// over its name changes the change time or the inode, and no program can set
/// the change time back, unlike the modification time that archives, `touch`
/// and reproducible builds set. Unix only: Windows exposes no change time
/// through the standard library, and its last-write time can be set back, so
/// there a file has no version and nothing is cached.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileVersion {
    device: u64,
    inode: u64,
    changed: i64,
    changed_nanos: i64,
    length: u64,
}

impl FileVersion {
    #[cfg(unix)]
    pub(crate) fn of(metadata: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            changed: metadata.ctime(),
            changed_nanos: metadata.ctime_nsec(),
            length: metadata.len(),
        })
    }

    #[cfg(not(unix))]
    pub(crate) fn of(_metadata: &std::fs::Metadata) -> Option<Self> {
        None
    }
    /// A version told apart by `inode` alone, for tests.
    #[cfg(test)]
    pub(crate) const fn for_test(inode: u64) -> Self {
        Self {
            device: 0,
            inode,
            changed: 0,
            changed_nanos: 0,
            length: 0,
        }
    }
}

/// A precompressed sidecar found next to the requested file, not yet served:
/// its own final location must pass the access checks first.
struct Sidecar {
    path: PathBuf,
    file: ResolvedFile,
}

pub(crate) enum FileContent {
    /// The whole file, read through the validated handle.
    Read(Bytes),
    /// The validated handle, positioned at its start, to stream.
    Open(std::fs::File),
}

#[allow(clippy::too_many_arguments)]
pub async fn serve(
    request: Request<RequestBody>,
    document_root: Arc<PathBuf>,
    access: &AccessPolicy,
    inline: bool,
    precompressed: Precompressed,
    versioned: bool,
    cache: Option<&SmallFileCache>,
) -> Result<Response<ResponseBody>, Infallible> {
    let is_head = request.method() == Method::HEAD;
    if request.method() != Method::GET && !is_head {
        let mut response = text_response(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");
        response
            .headers_mut()
            .insert(ALLOW, HeaderValue::from_static("GET, HEAD"));
        return Ok(response);
    }

    Ok(respond(
        request.method(),
        request.headers(),
        &document_root,
        request.uri().path(),
        access,
        inline,
        precompressed,
        versioned,
        cache,
    )
    .await)
}

/// GET and HEAD share one resolution, so they reach the same containment
/// decision for the same object. HEAD drops the validated handle after its
/// metadata has produced the headers; GET streams that same handle.
#[allow(clippy::too_many_arguments)]
async fn respond(
    method: &Method,
    headers: &HeaderMap,
    document_root: &Path,
    uri_path: &str,
    access: &AccessPolicy,
    inline: bool,
    precompressed: Precompressed,
    versioned: bool,
    cache: Option<&SmallFileCache>,
) -> Response<ResponseBody> {
    // Only a plain GET takes the read-it-whole fast path: a conditional or
    // ranged request may need none of the file, or only part of it.
    let read_small = method == Method::GET && !conditional::has_conditions(headers);
    let candidates = precompressed.candidates(headers);
    let vary = !precompressed.is_empty();
    let denied = |path: &Path| access.denies_final_path(document_root, path) || is_php_source(path);
    // Only where the file would be read whole, and no sidecar could stand in
    // for it. A location has a cache only where its check may run on this
    // thread ([`SmallFileCache::for_location`]).
    let cache = cache.filter(|_| read_small && candidates.is_empty());
    if let Some(cache) = cache
        && let Some(response) = cache.get(uri_path, versioned)
    {
        return response;
    }
    let resolved = resolve_file(
        document_root,
        uri_path,
        read_small,
        inline,
        candidates,
        cache.is_some(),
    )
    .await;
    if let Some(cache) = cache
        && let Ok((file, None, Some(stamp))) = &resolved
        && !denied(&file.path)
    {
        cache.insert(document_root, uri_path, file, *stamp, vary);
    }
    match resolved {
        Ok((file, _, _)) if denied(&file.path) => error_response(FileError::NotFound),
        Ok((_, Some(sidecar), _)) if !denied(&sidecar.path) => {
            opened_response(method, headers, sidecar.file, vary)
        }
        Ok((mut file, _, _)) => {
            if !versioned {
                file.version = None;
            }
            opened_response(method, headers, file, vary)
        }
        Err(error) => error_response(error),
    }
}

/// The response for a validated, opened file: its preconditions first
/// (304, 412), then its range (206, 416), else the whole file. HEAD gets the
/// headers GET would get for the whole file, without a body.
///
/// `vary` adds `Vary: Accept-Encoding`, for a location that serves
/// precompressed sidecars, whichever representation this one is.
pub(crate) fn opened_response(
    method: &Method,
    headers: &HeaderMap,
    file: ResolvedFile,
    vary: bool,
) -> Response<ResponseBody> {
    let mut response = representation_response(method, headers, file);
    if vary {
        response
            .headers_mut()
            .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    response
}

fn representation_response(
    method: &Method,
    headers: &HeaderMap,
    file: ResolvedFile,
) -> Response<ResponseBody> {
    let validators = Validators::new(
        file.length,
        file.modified,
        file.encoding.map(Encoding::token),
    );
    match conditional::evaluate(method, headers, &validators) {
        Precondition::Proceed => {}
        Precondition::NotModified => {
            let mut response = Response::new(ResponseBody::buffered(Bytes::new()));
            *response.status_mut() = StatusCode::NOT_MODIFIED;
            insert_common_headers(&mut response);
            insert_validators(&mut response, &validators);
            return response;
        }
        Precondition::Failed => {
            return text_response(StatusCode::PRECONDITION_FAILED, "Precondition Failed");
        }
    }

    let (first, last) = match conditional::range(method, headers, file.length, &validators) {
        RangeDecision::Full => {
            let body = if method == Method::HEAD {
                ResponseBody::buffered(Bytes::new())
            } else {
                match file.content {
                    FileContent::Read(bytes) => ResponseBody::buffered(bytes),
                    FileContent::Open(handle) => streamed(handle, file.length, file.inline),
                }
            };
            let mut response = file_response(&file.path, body, file.length);
            insert_validators(&mut response, &validators);
            insert_encoding(&mut response, file.encoding);
            if method == Method::GET
                && file.encoding.is_none()
                && let Some(version) = file.version
            {
                response.extensions_mut().insert(version);
            }
            return response;
        }
        RangeDecision::Unsatisfiable => {
            let mut response =
                text_response(StatusCode::RANGE_NOT_SATISFIABLE, "Range Not Satisfiable");
            response.headers_mut().insert(
                CONTENT_RANGE,
                header_value(format!("bytes */{}", file.length)),
            );
            return response;
        }
        RangeDecision::Partial { first, last } => (first, last),
    };

    let length = last - first + 1;
    let body = match file.content {
        FileContent::Read(bytes) => ResponseBody::buffered(bytes.slice(
            usize::try_from(first).expect("a buffered file fits in memory")
                ..usize::try_from(last + 1).expect("a buffered file fits in memory"),
        )),
        FileContent::Open(mut handle) => {
            use std::io::{Seek, SeekFrom};
            if let Err(error) = handle.seek(SeekFrom::Start(first)) {
                return error_response(FileError::Io(error));
            }
            streamed(handle, length, file.inline)
        }
    };
    let mut response = file_response(&file.path, body, length);
    *response.status_mut() = StatusCode::PARTIAL_CONTENT;
    response.headers_mut().insert(
        CONTENT_RANGE,
        header_value(format!("bytes {first}-{last}/{}", file.length)),
    );
    insert_validators(&mut response, &validators);
    insert_encoding(&mut response, file.encoding);
    response
}

/// The body that streams an opened handle, on the thread [`StaticIo`] chose.
fn streamed(handle: std::fs::File, length: u64, inline: bool) -> ResponseBody {
    if inline {
        ResponseBody::file_inline(handle, length)
    } else {
        ResponseBody::file(tokio::fs::File::from_std(handle), length)
    }
}

fn insert_encoding(response: &mut Response<ResponseBody>, encoding: Option<Encoding>) {
    if let Some(encoding) = encoding {
        response
            .headers_mut()
            .insert(CONTENT_ENCODING, HeaderValue::from_static(encoding.token()));
    }
}

fn insert_validators(response: &mut Response<ResponseBody>, validators: &Validators) {
    let headers = response.headers_mut();
    headers.insert(ETAG, header_value(validators.etag.clone()));
    if let Some(date) = validators.last_modified() {
        headers.insert(LAST_MODIFIED, header_value(date));
    }
}

fn header_value(text: String) -> HeaderValue {
    HeaderValue::try_from(text).expect("a generated header value is visible ASCII")
}

fn relative_request_path(uri_path: &str) -> Result<PathBuf, FileError> {
    normalize_path(uri_path).map_err(|error| match error {
        PathError::InvalidEncoding => FileError::BadRequest,
        PathError::Traversal => FileError::Forbidden,
    })
}

/// Opened-handle containment, resolved in one blocking task.
///
/// The candidate is opened once. Containment is decided from the final
/// resolved location of that handle, and the same handle supplies the metadata
/// and the response body. Nothing reopens a pathname after validation, so a
/// namespace change after the open cannot substitute a different object.
///
/// The document root comes from `fs::canonicalize`. On Windows that is itself
/// `GetFinalPathNameByHandleW(VOLUME_NAME_DOS)`, and on Linux it is the same
/// resolution the kernel reports for an open descriptor, so both sides of the
/// comparison share one representation. `open_contained` documents each
/// platform's way of finding the final location.
///
/// Opening, validating and (for a small GET) reading happen in that one task:
/// one blocking-pool round trip per request. The earlier non-Windows path made
/// four (metadata, canonicalize, open, metadata) and opened the file again by
/// pathname after the containment check.
async fn resolve_file(
    document_root: &Path,
    uri_path: &str,
    read_small: bool,
    inline: bool,
    candidates: Candidates,
    stamped: bool,
) -> Result<Opened, FileError> {
    let relative = relative_request_path(uri_path)?;
    if inline {
        let (mut file, mut sidecar, stamp) =
            open_and_read(document_root, relative, read_small, candidates, stamped)?;
        file.inline = true;
        if let Some(sidecar) = sidecar.as_mut() {
            sidecar.file.inline = true;
        }
        return Ok((file, sidecar, stamp));
    }
    let document_root = document_root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        open_and_read(&document_root, relative, read_small, candidates, stamped)
    })
    .await
    .map_err(|error| FileError::Io(io::Error::other(error)))?
}

/// The requested file as opened, a sidecar to serve in its place, and, when a
/// [`SmallFileCache`] asked for one, the [`Stamp`] of the requested file's
/// handle if it was read whole.
type Opened = (ResolvedFile, Option<Sidecar>, Option<Stamp>);

/// The blocking part of a static request, run on whichever thread
/// [`StaticIo`] chose.
///
/// The requested file is always opened and validated first: a sidecar is
/// served only in place of a file that exists, and its name is the requested
/// file's final location plus the encoding's suffix. A sidecar is looked up
/// without the directory-index rule and validated on its own handle.
fn open_and_read(
    document_root: &Path,
    relative: PathBuf,
    read_small: bool,
    candidates: Candidates,
    stamped: bool,
) -> Result<Opened, FileError> {
    let (path, file, metadata) = open_contained(document_root, relative)?;
    let sidecar = find_sidecar(document_root, &path, candidates, read_small)?;
    let version = FileVersion::of(&metadata);
    // The requested file is only read when it is the one likely served.
    let read = read_small && sidecar.is_none();
    let stamp = (stamped && read && metadata.len() <= SMALL_FILE)
        .then(|| handle_stamp(&file, &metadata))
        .flatten();
    let mut file = loaded(
        path,
        file,
        metadata.len(),
        metadata.modified().ok(),
        None,
        read,
    )?;
    file.version = version;
    Ok((file, sidecar, stamp))
}

fn find_sidecar(
    document_root: &Path,
    requested: &Path,
    candidates: Candidates,
    read_small: bool,
) -> Result<Option<Sidecar>, FileError> {
    if candidates.is_empty() {
        return Ok(None);
    }
    let Ok(relative) = requested.strip_prefix(document_root) else {
        return Ok(None);
    };
    for encoding in candidates {
        let mut name = relative.as_os_str().to_owned();
        name.push(encoding.extension());
        // A missing, outside or unreadable sidecar is not an error: the
        // requested file is served instead.
        let Ok(Lookup::File {
            path,
            file,
            length,
            modified,
        }) = lookup_within(document_root, Path::new(&name))
        else {
            continue;
        };
        let file = loaded(
            requested.to_path_buf(),
            file,
            length,
            modified,
            Some(encoding),
            read_small,
        )?;
        return Ok(Some(Sidecar { path, file }));
    }
    Ok(None)
}

fn loaded(
    path: PathBuf,
    file: std::fs::File,
    length: u64,
    modified: Option<SystemTime>,
    encoding: Option<Encoding>,
    read: bool,
) -> Result<ResolvedFile, FileError> {
    if read && length <= SMALL_FILE {
        let (bytes, length) = read_whole(file, length).map_err(map_io_error)?;
        return Ok(ResolvedFile {
            path,
            content: FileContent::Read(bytes),
            length,
            modified,
            encoding,
            inline: false,
            version: None,
        });
    }
    Ok(ResolvedFile {
        path,
        content: FileContent::Open(file),
        length,
        modified,
        encoding,
        inline: false,
        version: None,
    })
}

/// Reads at most `length` bytes, the size the validated handle reported. A
/// file that shrank since is served as what was read, with that length; one
/// that grew is cut at the reported size, as the streamed path does.
fn read_whole(mut file: std::fs::File, length: u64) -> io::Result<(Bytes, u64)> {
    use std::io::Read;
    let mut buffer = vec![0_u8; usize::try_from(length).unwrap_or(usize::MAX)];
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    buffer.truncate(filled);
    Ok((Bytes::from(buffer), filled as u64))
}

#[cfg(windows)]
fn open_contained(
    document_root: &Path,
    relative: PathBuf,
) -> Result<(PathBuf, std::fs::File, std::fs::Metadata), FileError> {
    let mut candidate = document_root.join(relative);
    // Index selection only: this decides which name to open and is not a
    // containment check. A directory cannot be opened without
    // FILE_FLAG_BACKUP_SEMANTICS, which also changes access checks when the
    // backup privilege is enabled, so the served handle is never opened that
    // way: opening one fails, and only then is the name looked up as a
    // directory. A file, the common case, costs one open instead of a
    // metadata query (itself an open on Windows) followed by an open. If the
    // namespace changes in between, the object that is opened is still
    // validated below.
    let file = match open_unless_directory(&candidate).map_err(map_io_error)? {
        Some(file) => file,
        None => {
            candidate.push(INDEX_FILE);
            std::fs::File::open(&candidate).map_err(map_io_error)?
        }
    };
    #[cfg(test)]
    test_seam::reached(test_seam::Checkpoint::Opened, &candidate);

    let final_location = final_path_of(&file).map_err(FileError::FinalPath)?;
    // Component-wise: `C:\www` does not contain `C:\www-other`, and a
    // representation mismatch fails closed rather than open.
    if !final_location.starts_with(document_root) {
        return Err(FileError::Forbidden);
    }
    #[cfg(test)]
    test_seam::reached(test_seam::Checkpoint::Validated, &candidate);

    let metadata = file.metadata().map_err(map_io_error)?;
    if !metadata.is_file() {
        return Err(FileError::NotFound);
    }
    Ok((final_location, file, metadata))
}

/// Opens `candidate` for reading, or returns `None` when it names a directory.
/// Opening a directory without backup semantics fails with access denied, so
/// the metadata query runs only on that failure; any other failure, and access
/// denied on something that is not a directory, is returned as it was.
#[cfg(windows)]
fn open_unless_directory(candidate: &Path) -> io::Result<Option<std::fs::File>> {
    match std::fs::File::open(candidate) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            match std::fs::metadata(candidate) {
                Ok(metadata) if metadata.is_dir() => Ok(None),
                _ => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

/// `GetFinalPathNameByHandleW` with `FILE_NAME_NORMALIZED | VOLUME_NAME_DOS`,
/// the same query `std::fs::canonicalize` performs on Windows.
#[cfg(windows)]
fn final_path_of(file: &std::fs::File) -> io::Result<PathBuf> {
    use std::{
        ffi::OsString,
        os::windows::{ffi::OsStringExt, io::AsRawHandle},
    };

    const FILE_NAME_NORMALIZED_VOLUME_NAME_DOS: u32 = 0;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFinalPathNameByHandleW(
            file: std::os::windows::io::RawHandle,
            path: *mut u16,
            path_length: u32,
            flags: u32,
        ) -> u32;
    }

    let mut buffer = vec![0_u16; 512];
    loop {
        let capacity = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
        // SAFETY: the handle is owned by `file` and outlives this call, and
        // `buffer` is writable for `capacity` UTF-16 units.
        let length = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buffer.as_mut_ptr(),
                capacity,
                FILE_NAME_NORMALIZED_VOLUME_NAME_DOS,
            )
        } as usize;
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        // A result shorter than the buffer is the path without its NUL; a
        // larger one is the required size including the NUL.
        if length < buffer.len() {
            buffer.truncate(length);
            return Ok(PathBuf::from(OsString::from_wide(&buffer)));
        }
        buffer.resize(length, 0);
    }
}

/// Opened-handle containment on non-Windows targets.
///
/// The candidate is opened once, following symbolic links as `canonicalize`
/// followed them before, and containment is then decided on where the opened
/// descriptor really is. On Linux that is the
/// kernel's own answer for the descriptor (`/proc/self/fd`), so a rename or
/// link swap after the open cannot substitute a different object, and the
/// served bytes come from the descriptor that was checked. Other Unix targets
/// have no portable equivalent and fall back to canonicalizing the opened
/// name, the pathname model, which is not qualified against concurrent
/// namespace changes; the served bytes still come from the opened descriptor.
///
/// The open is non-blocking so that a FIFO or device node in the document
/// root cannot park a blocking-pool thread waiting for a writer; such an
/// object is refused after the open because it is not a regular file. The
/// flag does not change reads from a regular file.
#[cfg(not(windows))]
fn open_contained(
    document_root: &Path,
    relative: PathBuf,
) -> Result<(PathBuf, std::fs::File, std::fs::Metadata), FileError> {
    let mut candidate = document_root.join(relative);
    let mut file = open_for_reading(&candidate).map_err(map_io_error)?;
    let mut metadata = file.metadata().map_err(map_io_error)?;
    if metadata.is_dir() {
        // Index selection only; the index is validated on its own handle.
        candidate.push(INDEX_FILE);
        file = open_for_reading(&candidate).map_err(map_io_error)?;
        metadata = file.metadata().map_err(map_io_error)?;
    }

    let final_location = final_path_of(&file, &candidate).map_err(FileError::FinalPath)?;
    // Component-wise: `/srv/www` does not contain `/srv/www-other`.
    if !crate::access::within(document_root, &final_location) {
        return Err(FileError::Forbidden);
    }
    if !metadata.is_file() {
        return Err(FileError::NotFound);
    }
    Ok((final_location, file, metadata))
}

#[cfg(not(windows))]
fn open_for_reading(candidate: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nonblocking_open_flag())
        .open(candidate)
}

/// `O_NONBLOCK` where its value is known for the target, otherwise no flag:
/// std exposes no portable constant and this crate does not depend on libc.
#[cfg(not(windows))]
const fn nonblocking_open_flag() -> i32 {
    if cfg!(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "riscv64",
            target_arch = "loongarch64",
            target_arch = "s390x",
            target_arch = "powerpc64"
        )
    )) {
        0o4000
    } else if cfg!(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    )) {
        0x0004
    } else {
        0
    }
}

/// Where the opened descriptor really is. On Linux, `/proc/self/fd/N` names
/// the object the descriptor refers to; a file unlinked after the open is
/// reported with a ` (deleted)` suffix, which still lies under its directory.
#[cfg(target_os = "linux")]
fn final_path_of(file: &std::fs::File, _candidate: &Path) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(all(not(windows), not(target_os = "linux")))]
fn final_path_of(_file: &std::fs::File, candidate: &Path) -> io::Result<PathBuf> {
    std::fs::canonicalize(candidate)
}

pub(crate) fn normalize_path(uri_path: &str) -> Result<PathBuf, PathError> {
    let mut normalized: PathBuf = decode_segments(uri_path)?
        .iter()
        .map(|segment| &**segment)
        .collect();
    if normalized.as_os_str().is_empty() {
        normalized.push(INDEX_FILE);
    }

    Ok(normalized)
}

/// The decoded, validated segments of a request path, in order. Empty and
/// `.` segments are dropped; `..`, encoded separators, NUL and (on Windows)
/// drive or stream syntax are refused, so the segments can only name
/// something beneath whatever root they are joined to.
pub(crate) fn decode_segments(uri_path: &str) -> Result<Vec<Cow<'_, str>>, PathError> {
    if !uri_path.starts_with('/') {
        return Err(PathError::InvalidEncoding);
    }

    let mut segments = Vec::new();
    for encoded_segment in uri_path.split('/') {
        if encoded_segment.is_empty() {
            continue;
        }

        let segment = percent_decode(encoded_segment)?;
        if segment == "." {
            continue;
        }
        if segment == ".."
            || segment.contains('/')
            || segment.contains('\\')
            || segment.contains('\0')
        {
            return Err(PathError::Traversal);
        }
        #[cfg(windows)]
        if segment.contains(':') {
            return Err(PathError::Traversal);
        }

        segments.push(segment);
    }

    Ok(segments)
}

/// What a relative path names beneath a document root, decided on the object
/// actually opened, as `serve` decides it.
pub(crate) enum Lookup {
    /// A regular file whose final location is inside the root. `path` is that
    /// final location, so a name the filesystem rewrote (letter case, trailing
    /// dots or spaces on Windows) is reported as the object it really is.
    File {
        path: PathBuf,
        file: std::fs::File,
        length: u64,
        modified: Option<SystemTime>,
    },
    Directory,
    Missing,
    /// Resolves outside the root, through a link or junction.
    Outside,
}

/// Looks up `relative` beneath `document_root` without the directory index
/// rule. Blocking; call it from a blocking task.
#[cfg(windows)]
pub(crate) fn lookup_within(document_root: &Path, relative: &Path) -> io::Result<Lookup> {
    let candidate = document_root.join(relative);
    let file = match open_unless_directory(&candidate) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(Lookup::Directory),
        Err(error) if is_missing(&error) => return Ok(Lookup::Missing),
        Err(error) => return Err(error),
    };
    let path = final_path_of(&file)?;
    if !path.starts_with(document_root) {
        return Ok(Lookup::Outside);
    }
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Ok(Lookup::Missing);
    }
    Ok(Lookup::File {
        path,
        length: metadata.len(),
        modified: metadata.modified().ok(),
        file,
    })
}

/// Decided on the opened descriptor, as `open_contained` decides it.
#[cfg(not(windows))]
pub(crate) fn lookup_within(document_root: &Path, relative: &Path) -> io::Result<Lookup> {
    let candidate = document_root.join(relative);
    let file = match open_for_reading(&candidate) {
        Ok(file) => file,
        Err(error) if is_missing(&error) => return Ok(Lookup::Missing),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    // As on Windows, a directory is reported before containment: its index
    // is looked up, and validated, on its own.
    if metadata.is_dir() {
        return Ok(Lookup::Directory);
    }
    let path = final_path_of(&file, &candidate)?;
    if !crate::access::within(document_root, &path) {
        return Ok(Lookup::Outside);
    }
    if !metadata.is_file() {
        return Ok(Lookup::Missing);
    }
    Ok(Lookup::File {
        path,
        length: metadata.len(),
        modified: metadata.modified().ok(),
        file,
    })
}

fn is_missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::InvalidFilename
    ) || error.raw_os_error() == Some(123)
}

/// Decoded `input`; borrowed when it holds no escape, the common case.
fn percent_decode(input: &str) -> Result<Cow<'_, str>, PathError> {
    if !input.contains('%') {
        return Ok(Cow::Borrowed(input));
    }
    let input = input.as_bytes();
    let mut decoded = Vec::with_capacity(input.len());
    let mut index = 0;

    while index < input.len() {
        if input[index] == b'%' {
            if index + 2 >= input.len() {
                return Err(PathError::InvalidEncoding);
            }
            let high = hex_value(input[index + 1]).ok_or(PathError::InvalidEncoding)?;
            let low = hex_value(input[index + 2]).ok_or(PathError::InvalidEncoding)?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(input[index]);
            index += 1;
        }
    }

    String::from_utf8(decoded)
        .map(Cow::Owned)
        .map_err(|_| PathError::InvalidEncoding)
}

const fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn file_response(
    path: &std::path::Path,
    body: ResponseBody,
    content_length: u64,
) -> Response<ResponseBody> {
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(mime_type(path)));
    insert_common_headers(&mut response);
    response.headers_mut().insert(
        CONTENT_LENGTH,
        HeaderValue::from_str(&content_length.to_string())
            .expect("a file length is a valid header value"),
    );
    response
        .headers_mut()
        .insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response
}

fn error_response(error: FileError) -> Response<ResponseBody> {
    match error {
        FileError::BadRequest => text_response(StatusCode::BAD_REQUEST, "Bad Request"),
        FileError::Forbidden => text_response(StatusCode::FORBIDDEN, "Forbidden"),
        FileError::NotFound => text_response(StatusCode::NOT_FOUND, "Not Found"),
        FileError::FinalPath(error) => {
            log_error!("cannot determine the final location of an opened static file: {error}");
            text_response(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
        }
        FileError::Io(error) => {
            log_error!("failed to serve static file: {error}");
            text_response(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
        }
    }
}

fn map_io_error(error: io::Error) -> FileError {
    match error.kind() {
        // A request path that runs through a regular file, such as
        // `/style.css/x`, names nothing; it is not a server fault.
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => FileError::NotFound,
        io::ErrorKind::PermissionDenied => FileError::Forbidden,
        _ => FileError::Io(error),
    }
}

fn text_response(status: StatusCode, message: &'static str) -> Response<ResponseBody> {
    if status.is_client_error() || status.is_server_error() {
        let mut response = error_text_response(status, message);
        response
            .extensions_mut()
            .insert(crate::access_log::ErrorReason(message));
        return response;
    }
    error_text_response(status, message)
}

fn error_text_response(status: StatusCode, message: &'static str) -> Response<ResponseBody> {
    let mut response = Response::new(ResponseBody::buffered(Bytes::from_static(
        message.as_bytes(),
    )));
    *response.status_mut() = status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    insert_common_headers(&mut response);
    response
}

fn insert_common_headers(response: &mut Response<ResponseBody>) {
    response
        .headers_mut()
        .insert(SERVER, HeaderValue::from_static(SERVER_NAME));
}

#[cfg(feature = "profiling")]
pub(crate) fn constant_response() -> Response<ResponseBody> {
    text_response(StatusCode::OK, "Hello, Hamster Wheel!")
}

fn mime_type(path: &std::path::Path) -> &'static str {
    let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
        return "application/octet-stream";
    };

    if extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm") {
        "text/html; charset=utf-8"
    } else if extension.eq_ignore_ascii_case("css") {
        "text/css; charset=utf-8"
    } else if extension.eq_ignore_ascii_case("js") || extension.eq_ignore_ascii_case("mjs") {
        "text/javascript; charset=utf-8"
    } else if extension.eq_ignore_ascii_case("json") {
        "application/json"
    } else if extension.eq_ignore_ascii_case("txt") {
        "text/plain; charset=utf-8"
    } else if extension.eq_ignore_ascii_case("svg") {
        "image/svg+xml"
    } else if extension.eq_ignore_ascii_case("png") {
        "image/png"
    } else if extension.eq_ignore_ascii_case("jpg") || extension.eq_ignore_ascii_case("jpeg") {
        "image/jpeg"
    } else if extension.eq_ignore_ascii_case("gif") {
        "image/gif"
    } else if extension.eq_ignore_ascii_case("ico") {
        "image/x-icon"
    } else if extension.eq_ignore_ascii_case("wasm") {
        "application/wasm"
    } else {
        "application/octet-stream"
    }
}

/// Test-only ordering control for the Windows opened-handle path. It does not
/// exist outside unit-test builds of this crate.
#[cfg(all(test, windows))]
mod test_seam {
    use std::{
        path::{Path, PathBuf},
        sync::Mutex,
    };

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Checkpoint {
        /// The candidate handle is open; its final location is not yet known.
        Opened,
        /// The handle passed containment; metadata and the body are next.
        Validated,
    }

    type Action = Box<dyn FnOnce() + Send>;

    static PENDING: Mutex<Vec<(PathBuf, Checkpoint, Action)>> = Mutex::new(Vec::new());

    /// Runs `action` once, on the resolving thread, when a request for a
    /// candidate under `scope` reaches `checkpoint`. Scopes keep concurrently
    /// running tests from triggering each other's actions.
    pub(super) fn arm(
        scope: &Path,
        checkpoint: Checkpoint,
        action: impl FnOnce() + Send + 'static,
    ) {
        PENDING
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push((scope.to_path_buf(), checkpoint, Box::new(action)));
    }

    pub(super) fn reached(checkpoint: Checkpoint, candidate: &Path) {
        let action = {
            let mut pending = PENDING.lock().unwrap_or_else(|error| error.into_inner());
            pending
                .iter()
                .position(|(scope, at, _)| *at == checkpoint && candidate.starts_with(scope))
                .map(|index| pending.remove(index).2)
        };
        if let Some(action) = action {
            action();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;

    #[test]
    fn normalizes_uri_segments() {
        assert_eq!(normalize_path("/").unwrap(), PathBuf::from("index.html"));
        assert_eq!(
            normalize_path("//assets/./hello%20world.txt").unwrap(),
            PathBuf::from("assets").join("hello world.txt")
        );
    }

    #[test]
    fn rejects_path_traversal() {
        for path in [
            "/../secret.txt",
            "/%2e%2e/secret.txt",
            "/safe/%2E%2E/secret.txt",
            "/%2e%2e%5csecret.txt",
            "/safe%2f..%2fsecret.txt",
            "/safe\\secret.txt",
            "/safe%5csecret.txt",
            "/safe\0secret.txt",
            "/safe%00secret.txt",
        ] {
            assert_eq!(normalize_path(path), Err(PathError::Traversal), "{path}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn rejects_windows_drive_and_ads_syntax() {
        for path in [
            "/C:/Windows/win.ini",
            "/file.txt:stream",
            "/file.txt::$DATA",
            "/file.txt%3Astream",
        ] {
            assert_eq!(normalize_path(path), Err(PathError::Traversal), "{path}");
        }
    }

    #[test]
    fn rejects_invalid_percent_encoding_and_utf8() {
        for path in ["/%", "/%2", "/%GG", "/%FF"] {
            assert_eq!(
                normalize_path(path),
                Err(PathError::InvalidEncoding),
                "{path}"
            );
        }
    }

    #[test]
    fn maps_basic_mime_types_case_insensitively() {
        assert_eq!(
            mime_type(Path::new("index.HTML")),
            "text/html; charset=utf-8"
        );
        assert_eq!(mime_type(Path::new("style.css")), "text/css; charset=utf-8");
        assert_eq!(
            mime_type(Path::new("app.js")),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(mime_type(Path::new("image.png")), "image/png");
        assert_eq!(
            mime_type(Path::new("data.unknown")),
            "application/octet-stream"
        );
    }
    #[test]
    fn plain_segments_are_borrowed_and_escaped_ones_decoded() {
        let segments = decode_segments("/assets//./caf%C3%A9/a%2Eb/plain.txt").unwrap();
        assert_eq!(segments, ["assets", "caf\u{e9}", "a.b", "plain.txt"]);
        assert!(matches!(segments[0], Cow::Borrowed(_)));
        assert!(matches!(segments[1], Cow::Owned(_)));
        assert!(matches!(segments[3], Cow::Borrowed(_)));
        assert_eq!(decode_segments("/a/%2E%2E/b"), Err(PathError::Traversal));
        assert_eq!(decode_segments("/a/%2"), Err(PathError::InvalidEncoding));
        assert_eq!(decode_segments("/a/%FF"), Err(PathError::InvalidEncoding));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_filesystem_type {
    use std::path::Path;

    use super::{StaticIo, filesystem_type, unescape_mount_field};

    const TABLE: &str = "\
22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw
30 22 0:26 / /srv rw shared:2 - nfs4 server:/export rw
31 30 0:27 / /srv/local rw shared:3 - tmpfs tmpfs rw
32 22 0:28 / /mnt/with\\040space rw shared:4 - fuse.sshfs host: rw
33 22 0:29 / /srv2 rw shared:5 - xfs /dev/sdb1 rw
34 22 0:30 / /srv2 rw shared:6 - cifs //host/share rw
";

    #[test]
    fn the_most_specific_and_latest_mount_decides() {
        let kind = |path: &str| filesystem_type(TABLE, Path::new(path));
        assert_eq!(kind("/var/www").as_deref(), Some("ext4"));
        assert_eq!(kind("/srv/site").as_deref(), Some("nfs4"));
        assert_eq!(kind("/srv/local/site").as_deref(), Some("tmpfs"));
        // A path that only shares a name prefix is not under the mount.
        assert_eq!(kind("/srv-other").as_deref(), Some("ext4"));
        assert_eq!(kind("/mnt/with space/x").as_deref(), Some("fuse.sshfs"));
        // The later mount on the same point hides the earlier one.
        assert_eq!(kind("/srv2/site").as_deref(), Some("cifs"));
        assert_eq!(filesystem_type("", Path::new("/")), None);
    }

    #[test]
    fn mount_fields_unescape_octal_and_keep_other_backslashes() {
        assert_eq!(unescape_mount_field("/a\\040b\\011c"), "/a b\tc");
        assert_eq!(unescape_mount_field("/a\\134b"), "/a\\b");
        assert_eq!(unescape_mount_field("/a\\9b\\"), "/a\\9b\\");
    }

    #[test]
    fn explicit_choices_ignore_the_filesystem() {
        assert!(StaticIo::Inline.runs_inline(Path::new("/nonexistent")));
        assert!(!StaticIo::BlockingPool.runs_inline(Path::new("/")));
        assert_eq!(StaticIo::parse("auto"), Some(StaticIo::Auto));
        assert_eq!(StaticIo::parse("Auto"), None);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_containment {
    use super::*;
    use std::{fs, io::Read};

    fn scratch(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hamster-wheel-linux-containment-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("public")).expect("scratch root should be created");
        path
    }

    #[test]
    fn replacing_the_file_after_validation_serves_the_validated_object() {
        let parent = scratch("replace");
        let root = fs::canonicalize(parent.join("public")).expect("root canonicalizes");
        fs::write(root.join("page.txt"), b"validated").expect("fixture written");
        fs::write(parent.join("outside.txt"), b"outside").expect("outside written");

        let (path, mut file, metadata) =
            open_contained(&root, PathBuf::from("page.txt")).expect("inside file opens");
        let length = metadata.len();
        assert_eq!(path, root.join("page.txt"));
        // Swap the name for a link that leaves the root, after validation.
        fs::remove_file(root.join("page.txt")).expect("fixture removed");
        std::os::unix::fs::symlink(parent.join("outside.txt"), root.join("page.txt"))
            .expect("link created");

        let mut served = Vec::new();
        file.read_to_end(&mut served)
            .expect("validated handle reads");
        assert_eq!(served, b"validated");
        assert_eq!(length, 9);
        fs::remove_dir_all(&parent).expect("scratch removed");
    }

    #[test]
    fn a_link_leaving_the_root_is_refused_on_the_opened_descriptor() {
        let parent = scratch("escape");
        let root = fs::canonicalize(parent.join("public")).expect("root canonicalizes");
        fs::write(parent.join("outside.txt"), b"outside").expect("outside written");
        std::os::unix::fs::symlink(parent.join("outside.txt"), root.join("link.txt"))
            .expect("link created");
        // A sibling whose name shares the root's prefix is still outside.
        fs::create_dir_all(parent.join("public-other")).expect("sibling created");
        fs::write(parent.join("public-other/x.txt"), b"x").expect("sibling file");
        std::os::unix::fs::symlink(parent.join("public-other/x.txt"), root.join("prefix.txt"))
            .expect("prefix link created");

        assert!(matches!(
            open_contained(&root, PathBuf::from("link.txt")),
            Err(FileError::Forbidden)
        ));
        assert!(matches!(
            open_contained(&root, PathBuf::from("prefix.txt")),
            Err(FileError::Forbidden)
        ));
        assert!(matches!(
            lookup_within(&root, Path::new("link.txt")),
            Ok(Lookup::Outside)
        ));
        fs::remove_dir_all(&parent).expect("scratch removed");
    }
}

#[cfg(all(test, any(target_os = "linux", windows)))]
mod small_file_cache {
    use std::{fs, path::Path};

    use http_body_util::BodyExt;
    use hyper::{HeaderMap, Method, StatusCode, header::IF_NONE_MATCH};

    use super::*;

    async fn get(
        root: &Path,
        cache: &SmallFileCache,
        access: &AccessPolicy,
        headers: &HeaderMap,
        uri_path: &str,
    ) -> (StatusCode, Bytes) {
        let response = respond(
            &Method::GET,
            headers,
            root,
            uri_path,
            access,
            true,
            Precompressed::default(),
            false,
            Some(cache),
        )
        .await;
        let status = response.status();
        (
            status,
            response.into_body().collect().await.unwrap().to_bytes(),
        )
    }

    /// A hit answers with the fields a miss does, for a location with and
    /// without precompressed sidecars, and with the version when asked.
    #[tokio::test]
    async fn a_hit_has_the_header_fields_of_a_miss() {
        let root = std::env::temp_dir().join(format!(
            "hamster-wheel-small-file-head-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(&root).unwrap();
        fs::write(root.join("page.html"), b"<p>one</p>").unwrap();
        settle();
        let access = AccessPolicy::compile(Vec::new(), Vec::new()).unwrap();
        let none = HeaderMap::new();
        for sidecars in [false, true] {
            let precompressed = if sidecars {
                Precompressed::new(&[Encoding::Gzip]).unwrap()
            } else {
                Precompressed::default()
            };
            let cache = SmallFileCache::for_location(StaticIo::Inline, true, &root).unwrap();
            let mut answers = Vec::new();
            for _ in 0..2 {
                let response = respond(
                    &Method::GET,
                    &none,
                    &root,
                    "/page.html",
                    &access,
                    true,
                    precompressed,
                    true,
                    Some(&cache),
                )
                .await;
                assert_eq!(entries(&cache), 1);
                assert_eq!(response.headers().contains_key(VARY), sidecars);
                answers.push((
                    response.status(),
                    response.headers().clone(),
                    response.extensions().get::<FileVersion>().copied(),
                ));
            }
            assert!(answers[0].1.len() >= 6, "{:?}", answers[0].1);
            assert_eq!(answers[0], answers[1]);
        }
        fs::remove_dir_all(&root).unwrap();
    }

    fn entries(cache: &SmallFileCache) -> usize {
        cache.entries.read().unwrap().len()
    }

    /// Waits until files written just before are old enough to be kept:
    /// nothing on Linux, past [`RECENT_CHANGE`] on Windows.
    fn settle() {
        #[cfg(windows)]
        std::thread::sleep(std::time::Duration::from_millis(1_200));
    }

    #[tokio::test]
    async fn serves_kept_bytes_until_the_path_names_another_version() {
        let parent = std::env::temp_dir().join(format!(
            "hamster-wheel-small-file-cache-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&parent);
        fs::create_dir_all(parent.join("public/sub")).unwrap();
        let root = fs::canonicalize(parent.join("public")).unwrap();
        fs::write(root.join("a.txt"), b"one\n").unwrap();
        fs::write(root.join("sub/index.html"), b"index").unwrap();
        fs::write(parent.join("outside.txt"), b"outside").unwrap();
        settle();
        let cache = SmallFileCache::for_location(StaticIo::Inline, true, &root).unwrap();
        let access = AccessPolicy::compile(vec!["/private".into()], Vec::new()).unwrap();
        let none = HeaderMap::new();

        assert_eq!(
            get(&root, &cache, &access, &none, "/a.txt").await.1,
            "one\n"
        );
        assert_eq!(entries(&cache), 1);
        assert_eq!(
            get(&root, &cache, &access, &none, "/a.txt").await.1,
            "one\n"
        );
        // Same length, new content: the change time differs.
        fs::write(root.join("a.txt"), b"two\n").unwrap();
        settle();
        assert_eq!(
            get(&root, &cache, &access, &none, "/a.txt").await.1,
            "two\n"
        );
        // Another file renamed over the name: another inode.
        fs::write(root.join("new.txt"), b"three").unwrap();
        fs::rename(root.join("new.txt"), root.join("a.txt")).unwrap();
        settle();
        assert_eq!(
            get(&root, &cache, &access, &none, "/a.txt").await.1,
            "three"
        );
        // A link out of the root in its place is refused, not served kept.
        // (Making a symbolic link on Windows needs a privilege or Developer
        // Mode; windows_containment_tests covers links there.)
        fs::remove_file(root.join("a.txt")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(parent.join("outside.txt"), root.join("a.txt")).unwrap();
            assert_eq!(
                get(&root, &cache, &access, &none, "/a.txt").await.0,
                StatusCode::FORBIDDEN
            );
            fs::remove_file(root.join("a.txt")).unwrap();
        }
        assert_eq!(
            get(&root, &cache, &access, &none, "/a.txt").await.0,
            StatusCode::NOT_FOUND
        );

        // A directory is kept by its index.
        for uri in ["/sub", "/sub/", "/sub"] {
            assert_eq!(
                get(&root, &cache, &access, &none, uri).await.1,
                "index",
                "{uri}"
            );
        }
        fs::write(root.join("sub/index.html"), b"changed").unwrap();
        settle();
        assert_eq!(
            get(&root, &cache, &access, &none, "/sub").await.1,
            "changed"
        );

        // Denied paths and conditional requests are not kept.
        fs::create_dir_all(root.join("private")).unwrap();
        fs::write(root.join("private/p.txt"), b"p").unwrap();
        let before = entries(&cache);
        assert_eq!(
            get(&root, &cache, &access, &none, "/private/p.txt").await.0,
            StatusCode::NOT_FOUND
        );
        fs::write(root.join("b.txt"), b"b").unwrap();
        let mut conditional = HeaderMap::new();
        conditional.insert(IF_NONE_MATCH, HeaderValue::from_static("\"x\""));
        assert_eq!(
            get(&root, &cache, &access, &conditional, "/b.txt").await.0,
            StatusCode::OK
        );
        assert_eq!(entries(&cache), before);

        // A larger file streams and is not kept.
        fs::write(root.join("large.bin"), vec![1_u8; SMALL_FILE as usize + 1]).unwrap();
        let (status, body) = get(&root, &cache, &access, &none, "/large.bin").await;
        assert_eq!(
            (status, body.len()),
            (StatusCode::OK, SMALL_FILE as usize + 1)
        );
        assert_eq!(entries(&cache), before);
        fs::remove_dir_all(&parent).unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn keeps_a_windows_file_only_once_it_has_settled() {
        let parent = std::env::temp_dir().join(format!(
            "hamster-wheel-small-file-cache-recent-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&parent);
        fs::create_dir_all(parent.join("public")).unwrap();
        let root = fs::canonicalize(parent.join("public")).unwrap();
        // The blocking-pool default on a fixed drive has a cache too.
        let cache = SmallFileCache::for_location(StaticIo::Auto, false, &root).unwrap();
        assert!(SmallFileCache::for_location(StaticIo::BlockingPool, false, &root).is_none());
        let access = AccessPolicy::compile(Vec::new(), Vec::new()).unwrap();
        let none = HeaderMap::new();
        let get = |uri: &'static str| {
            let (root, cache, access, none) = (&root, &cache, &access, &none);
            async move {
                respond(
                    &Method::GET,
                    none,
                    root,
                    uri,
                    access,
                    false,
                    Precompressed::default(),
                    false,
                    Some(cache),
                )
                .await
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
            }
        };

        fs::write(root.join("a.txt"), b"one").unwrap();
        assert_eq!(get("/a.txt").await, "one");
        assert_eq!(entries(&cache), 0, "a file changed this second is not kept");
        // Same length, same tick: had it been kept, "one" would be served.
        fs::write(root.join("a.txt"), b"two").unwrap();
        assert_eq!(get("/a.txt").await, "two");
        settle();
        assert_eq!(get("/a.txt").await, "two");
        assert_eq!(entries(&cache), 1);
        assert_eq!(get("/a.txt").await, "two");
        fs::write(root.join("a.txt"), b"six").unwrap();
        assert_eq!(get("/a.txt").await, "six");
        fs::remove_file(root.join("a.txt")).unwrap();
        let response = respond(
            &Method::GET,
            &none,
            &root,
            "/a.txt",
            &access,
            false,
            Precompressed::default(),
            false,
            Some(&cache),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn is_only_made_for_inline_locations_on_linux() {
        let root = Path::new("/");
        assert!(SmallFileCache::for_location(StaticIo::Auto, false, root).is_none());
        assert!(SmallFileCache::for_location(StaticIo::BlockingPool, false, root).is_none());
        assert!(SmallFileCache::for_location(StaticIo::Inline, true, root).is_some());
    }
}

#[cfg(all(test, windows))]
mod windows_containment_tests {
    use std::{
        fs,
        path::{Path, PathBuf},
        process::Command,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
        time::{SystemTime, UNIX_EPOCH},
    };

    use bytes::Bytes;
    use http_body_util::BodyExt;
    use hyper::{HeaderMap, Method, StatusCode, header::CONTENT_LENGTH};

    use super::{
        Precompressed, respond,
        test_seam::{self, Checkpoint},
    };

    const INSIDE: &[u8] = b"inside-original";
    const SECRET: &[u8] = b"OUTSIDE-SECRET-BYTES-THAT-MUST-NEVER-BE-SERVED";

    /// A document root and a sibling `outside` directory. Junctions are removed
    /// as links before the tree is deleted so cleanup never traverses them.
    struct Fixture {
        base: PathBuf,
        root: PathBuf,
        outside: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            static SEQUENCE: AtomicU64 = AtomicU64::new(0);
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let base = std::env::temp_dir().join(format!(
                "hamster-static-{name}-{}-{unique}-{}",
                std::process::id(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(base.join("www")).unwrap();
            fs::create_dir_all(base.join("outside")).unwrap();
            // The production root is canonical, so the fixture root is too.
            let root = fs::canonicalize(base.join("www")).unwrap();
            let outside = fs::canonicalize(base.join("outside")).unwrap();
            Self {
                base,
                root,
                outside,
            }
        }

        fn junction(&self, link: &Path, target: &Path) {
            let output = Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "mklink /J failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            remove_links(&self.base);
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn remove_links(directory: &Path) {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink() || is_junction(&metadata) {
                let _ = fs::remove_dir(&path);
            } else if metadata.is_dir() {
                remove_links(&path);
            }
        }
    }

    fn is_junction(metadata: &fs::Metadata) -> bool {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }

    struct Fetched {
        status: StatusCode,
        content_length: Option<u64>,
        body: Bytes,
    }

    async fn fetch(is_head: bool, root: &Path, uri_path: &str) -> Fetched {
        let method = if is_head { Method::HEAD } else { Method::GET };
        let response = respond(
            &method,
            &HeaderMap::new(),
            root,
            uri_path,
            &crate::access::AccessPolicy::default(),
            false,
            Precompressed::default(),
            false,
            None,
        )
        .await;
        let status = response.status();
        let content_length = response
            .headers()
            .get(CONTENT_LENGTH)
            .map(|value| value.to_str().unwrap().parse().unwrap());
        let body = response.into_body().collect().await.unwrap().to_bytes();
        Fetched {
            status,
            content_length,
            body,
        }
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle)
    }

    fn assert_not_disclosed(fetched: &Fetched, fixture: &Fixture) {
        assert!(
            !contains(&fetched.body, SECRET),
            "outside bytes were served"
        );
        let outside = fixture.outside.to_string_lossy();
        assert!(
            !contains(&fetched.body, outside.as_bytes()),
            "the outside location was disclosed"
        );
        let unprefixed = outside.trim_start_matches(r"\\?\");
        assert!(!contains(&fetched.body, unprefixed.as_bytes()));
    }

    /// Arms `action` and returns a flag proving it actually ran, so a test
    /// cannot pass vacuously because its namespace change never happened.
    fn arm(
        fixture: &Fixture,
        checkpoint: Checkpoint,
        action: impl FnOnce() + Send + 'static,
    ) -> Arc<AtomicBool> {
        let fired = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&fired);
        test_seam::arm(&fixture.root, checkpoint, move || {
            action();
            flag.store(true, Ordering::Release);
        });
        fired
    }

    #[tokio::test]
    async fn get_and_head_serve_an_inside_file_from_its_opened_handle() {
        let fixture = Fixture::new("inside");
        fs::write(fixture.root.join("a.txt"), INSIDE).unwrap();

        let get = fetch(false, &fixture.root, "/a.txt").await;
        assert_eq!(get.status, StatusCode::OK);
        assert_eq!(get.body, INSIDE);
        assert_eq!(get.content_length, Some(INSIDE.len() as u64));

        let head = fetch(true, &fixture.root, "/a.txt").await;
        assert_eq!(head.status, StatusCode::OK);
        assert_eq!(head.content_length, Some(INSIDE.len() as u64));
        assert!(head.body.is_empty());
    }

    #[tokio::test]
    async fn serves_a_junction_that_resolves_inside_the_root() {
        let fixture = Fixture::new("junction-inside");
        fs::create_dir(fixture.root.join("real")).unwrap();
        fs::write(fixture.root.join("real").join("page.txt"), INSIDE).unwrap();
        fixture.junction(&fixture.root.join("alias"), &fixture.root.join("real"));

        let get = fetch(false, &fixture.root, "/alias/page.txt").await;
        assert_eq!(get.status, StatusCode::OK);
        assert_eq!(get.body, INSIDE);
    }

    #[tokio::test]
    async fn rejects_a_junction_that_resolves_outside_the_root() {
        let fixture = Fixture::new("junction-outside");
        fs::write(fixture.outside.join("secret.txt"), SECRET).unwrap();
        fixture.junction(&fixture.root.join("escape"), &fixture.outside);

        for is_head in [false, true] {
            let fetched = fetch(is_head, &fixture.root, "/escape/secret.txt").await;
            assert_eq!(fetched.status, StatusCode::FORBIDDEN, "head={is_head}");
            assert_ne!(fetched.content_length, Some(SECRET.len() as u64));
            assert_not_disclosed(&fetched, &fixture);
        }
    }

    #[tokio::test]
    async fn get_and_head_agree_on_containment() {
        let fixture = Fixture::new("agreement");
        fs::write(fixture.root.join("a.txt"), INSIDE).unwrap();
        fs::create_dir(fixture.root.join("real")).unwrap();
        fs::write(fixture.root.join("real").join("page.txt"), INSIDE).unwrap();
        fixture.junction(&fixture.root.join("alias"), &fixture.root.join("real"));
        fs::write(fixture.outside.join("secret.txt"), SECRET).unwrap();
        fixture.junction(&fixture.root.join("escape"), &fixture.outside);
        // A sibling sharing the root's name as a string prefix: `www-other`
        // must not count as inside `www`.
        let sibling = fixture.base.join("www-other");
        fs::create_dir(&sibling).unwrap();
        fs::write(sibling.join("secret.txt"), SECRET).unwrap();
        fixture.junction(&fixture.root.join("sibling"), &sibling);

        for (path, expected) in [
            ("/a.txt", StatusCode::OK),
            ("/alias/page.txt", StatusCode::OK),
            ("/escape/secret.txt", StatusCode::FORBIDDEN),
            ("/sibling/secret.txt", StatusCode::FORBIDDEN),
            ("/missing.txt", StatusCode::NOT_FOUND),
        ] {
            let get = fetch(false, &fixture.root, path).await;
            let head = fetch(true, &fixture.root, path).await;
            assert_eq!(get.status, expected, "GET {path}");
            assert_eq!(head.status, get.status, "HEAD and GET disagree on {path}");
            assert!(head.body.is_empty() || head.status != StatusCode::OK);
            if get.status == StatusCode::OK {
                assert_eq!(head.content_length, Some(get.body.len() as u64), "{path}");
            } else {
                assert_not_disclosed(&get, &fixture);
                assert_not_disclosed(&head, &fixture);
            }
        }
    }

    #[tokio::test]
    async fn replacing_the_file_after_open_serves_the_opened_object() {
        let fixture = Fixture::new("replace-file");
        fs::write(fixture.root.join("a.txt"), INSIDE).unwrap();
        let root = fixture.root.clone();
        let fired = arm(&fixture, Checkpoint::Opened, move || {
            fs::rename(root.join("a.txt"), root.join("a.old")).unwrap();
            fs::write(root.join("a.txt"), SECRET).unwrap();
        });

        let get = fetch(false, &fixture.root, "/a.txt").await;
        assert!(fired.load(Ordering::Acquire), "namespace change must run");
        assert_eq!(get.status, StatusCode::OK);
        assert_eq!(get.body, INSIDE);
        assert_not_disclosed(&get, &fixture);
    }

    #[tokio::test]
    async fn retargeting_a_junction_after_open_serves_the_opened_object() {
        let fixture = Fixture::new("retarget-junction");
        fs::create_dir(fixture.root.join("real")).unwrap();
        fs::write(fixture.root.join("real").join("page.txt"), INSIDE).unwrap();
        fs::write(fixture.outside.join("page.txt"), SECRET).unwrap();
        fixture.junction(&fixture.root.join("alias"), &fixture.root.join("real"));

        let alias = fixture.root.join("alias");
        let outside = fixture.outside.clone();
        let fired = arm(&fixture, Checkpoint::Opened, move || {
            fs::remove_dir(&alias).unwrap();
            let output = Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(&alias)
                .arg(&outside)
                .output()
                .unwrap();
            assert!(output.status.success());
        });

        let get = fetch(false, &fixture.root, "/alias/page.txt").await;
        assert!(fired.load(Ordering::Acquire), "namespace change must run");
        assert_eq!(get.status, StatusCode::OK);
        assert_eq!(get.body, INSIDE);
        assert_not_disclosed(&get, &fixture);
    }

    #[tokio::test]
    async fn replacing_an_intermediate_directory_after_open_cannot_redirect() {
        let fixture = Fixture::new("replace-intermediate");
        fs::create_dir(fixture.root.join("dir")).unwrap();
        fs::write(fixture.root.join("dir").join("f.txt"), INSIDE).unwrap();
        fs::write(fixture.outside.join("f.txt"), SECRET).unwrap();

        let root = fixture.root.clone();
        let outside = fixture.outside.clone();
        let replaced = Arc::new(AtomicBool::new(false));
        let replaced_flag = Arc::clone(&replaced);
        let fired = arm(&fixture, Checkpoint::Opened, move || {
            // NTFS refuses to rename a directory while a file below it is
            // open, which is itself part of the protection. Either way the
            // opened object must be the one served.
            if fs::rename(root.join("dir"), root.join("dir.old")).is_ok() {
                let output = Command::new("cmd")
                    .args(["/D", "/C", "mklink", "/J"])
                    .arg(root.join("dir"))
                    .arg(&outside)
                    .output()
                    .unwrap();
                assert!(output.status.success());
                replaced_flag.store(true, Ordering::Release);
            }
        });

        let get = fetch(false, &fixture.root, "/dir/f.txt").await;
        assert!(fired.load(Ordering::Acquire), "namespace change must run");
        eprintln!(
            "intermediate directory replaced after open: {}",
            replaced.load(Ordering::Acquire)
        );
        assert_eq!(get.status, StatusCode::OK);
        assert_eq!(get.body, INSIDE);
        assert_not_disclosed(&get, &fixture);
    }

    /// Falsification: an implementation that validates one handle and then
    /// reopens the pathname would serve the replacement placed here, after
    /// validation. The replacement also has a different length, so HEAD proves
    /// its metadata came from the validated handle too.
    #[tokio::test]
    async fn namespace_change_after_validation_does_not_change_the_served_object() {
        for is_head in [false, true] {
            let fixture = Fixture::new(if is_head {
                "after-validation-head"
            } else {
                "after-validation-get"
            });
            fs::write(fixture.root.join("a.txt"), INSIDE).unwrap();
            let root = fixture.root.clone();
            let fired = arm(&fixture, Checkpoint::Validated, move || {
                fs::rename(root.join("a.txt"), root.join("a.old")).unwrap();
                fs::write(root.join("a.txt"), SECRET).unwrap();
            });

            let fetched = fetch(is_head, &fixture.root, "/a.txt").await;
            assert!(fired.load(Ordering::Acquire), "namespace change must run");
            assert_eq!(fetched.status, StatusCode::OK);
            assert_eq!(fetched.content_length, Some(INSIDE.len() as u64));
            if is_head {
                assert!(fetched.body.is_empty());
            } else {
                assert_eq!(fetched.body, INSIDE);
            }
            assert_not_disclosed(&fetched, &fixture);
        }
    }
}

/// Small files already read whole, kept per static location and
/// configuration generation, so a repeated `GET` costs one metadata query of
/// its path instead of opening, checking, reading and closing the file
/// (doc/BENCHMARKS.md, 2026-12-20 for Linux, 2026-12-22 for Windows).
///
/// An entry holds the bytes read through the checked handle, with the
/// [`Stamp`] of that handle and the path its request names (the directory
/// index included). A request uses the entry only while a query of that path
/// still gives the same stamp. On Linux that is `stat`: the same device and
/// inode, the same length and the same status change time. On Windows it is
/// one `NtQueryFullAttributesFile`: the same change, last-write and creation
/// times, length and attributes. Writing, truncating, replacing or renaming
/// the file over that path changes the change time, and only a deliberate
/// `SetFileInformationByHandle` can set it back on Windows (none on Linux).
/// So the bytes served are the bytes of the object that passed containment
/// and the access rules under that name. What it does not see is a directory
/// higher up renamed and the same file reached by the same name through a new
/// link: the client then gets the bytes it got before from that URL.
///
/// Only a plain `GET` of a file of at most [`SMALL_FILE`] bytes, and only
/// without precompressed sidecars to choose from. Only where the check may run
/// on the connection's thread: where requests run inline (a local filesystem
/// on Linux), and on Windows also where `static_io` is left to `auto` and the
/// document root is on a fixed local drive (the miss still opens the file on
/// the blocking pool). At most [`CACHE_BYTES`] are held; once full, new files
/// are not added until stale entries are dropped.
pub struct SmallFileCache {
    entries: std::sync::RwLock<std::collections::HashMap<Box<str>, CachedFile>>,
    bytes: std::sync::atomic::AtomicU64,
}

/// What one static location keeps at most.
const CACHE_BYTES: u64 = 8 * 1_024 * 1_024;
/// How many files one static location keeps at most.
const CACHE_ENTRIES: usize = 4_096;

struct CachedFile {
    stat_path: PathBuf,
    stamp: Stamp,
    /// The version for the compression cache, where the platform has one.
    version: Option<FileVersion>,
    bytes: Bytes,
    /// The header fields of a plain GET for this version, which depend on
    /// nothing else: building them was a tenth of the work of such a request.
    head: HeaderMap,
}

impl SmallFileCache {
    /// A cache for a location whose check may run on the connection's thread
    /// (see the type); none elsewhere.
    pub(crate) fn for_location(io: StaticIo, inline: bool, document_root: &Path) -> Option<Self> {
        let allowed = if cfg!(target_os = "linux") {
            inline
        } else if cfg!(windows) {
            inline || (io == StaticIo::Auto && on_fixed_drive(document_root))
        } else {
            false
        };
        allowed.then(|| Self {
            entries: std::sync::RwLock::default(),
            bytes: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// The response to a plain GET (no precondition, no range) for `uri_path`,
    /// while its path still names the version that was read.
    fn get(&self, uri_path: &str, versioned: bool) -> Option<Response<ResponseBody>> {
        let entries = self
            .entries
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let entry = entries.get(uri_path)?;
        let current = path_stamp(&entry.stat_path).map(|(stamp, _)| stamp);
        if current != Some(entry.stamp) {
            drop(entries);
            self.remove(uri_path);
            return None;
        }
        let mut response = Response::new(ResponseBody::buffered(entry.bytes.clone()));
        *response.headers_mut() = entry.head.clone();
        if versioned && let Some(version) = entry.version {
            response.extensions_mut().insert(version);
        }
        Some(response)
    }

    /// Keeps a file just read whole for `uri_path`, if it is the version that
    /// its request path names now and there is room. `stamp` is the stamp of
    /// the handle the bytes were read through, `vary` what
    /// [`opened_response`] is given for this location.
    fn insert(
        &self,
        document_root: &Path,
        uri_path: &str,
        file: &ResolvedFile,
        stamp: Stamp,
        vary: bool,
    ) {
        let FileContent::Read(bytes) = &file.content else {
            return;
        };
        let length = bytes.len() as u64;
        if length > SMALL_FILE {
            return;
        }
        let Ok(relative) = relative_request_path(uri_path) else {
            return;
        };
        let mut stat_path = document_root.join(relative);
        // The path must name the object that was read: a directory stands
        // for its index, and a path that names something else now (replaced
        // since the open) is not kept.
        let Some((mut current, directory)) = path_stamp(&stat_path) else {
            return;
        };
        if directory {
            stat_path.push(INDEX_FILE);
            let Some((index, _)) = path_stamp(&stat_path) else {
                return;
            };
            current = index;
        }
        if current != stamp || stamp_is_recent(&stamp) {
            return;
        }
        // Made by the code that answers every other request, so a hit cannot
        // say anything else than a miss does.
        let plain = ResolvedFile {
            path: file.path.clone(),
            content: FileContent::Read(Bytes::new()),
            length,
            modified: file.modified,
            encoding: None,
            inline: true,
            version: None,
        };
        let head = opened_response(&Method::GET, &HeaderMap::new(), plain, vary)
            .into_parts()
            .0
            .headers;
        use std::sync::atomic::Ordering;
        let mut entries = self
            .entries
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if entries.len() >= CACHE_ENTRIES
            || self.bytes.load(Ordering::Relaxed) + length > CACHE_BYTES
        {
            return;
        }
        let previous = entries.insert(
            uri_path.into(),
            CachedFile {
                stat_path,
                stamp,
                version: file.version,
                bytes: bytes.clone(),
                head,
            },
        );
        self.bytes.fetch_add(length, Ordering::Relaxed);
        if let Some(previous) = previous {
            self.bytes
                .fetch_sub(previous.bytes.len() as u64, Ordering::Relaxed);
        }
    }

    fn remove(&self, uri_path: &str) {
        let mut entries = self
            .entries
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(entry) = entries.remove(uri_path) {
            self.bytes.fetch_sub(
                entry.bytes.len() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }
}

/// What a [`SmallFileCache`] entry is checked against: on Unix the
/// [`FileVersion`] that `stat` gives.
#[cfg(not(windows))]
type Stamp = FileVersion;

/// What a [`SmallFileCache`] entry is checked against on Windows. A path
/// query there gives no file identity, so it is the change time (which every
/// write, truncation and rename updates) with the last-write and creation
/// times, the length and the attributes. Not a [`FileVersion`]: many files
/// unpacked in one timer tick can share all of these, which is harmless for
/// one URL's successive versions but not for the compression cache, whose
/// key is the version alone.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    change: i64,
    write: i64,
    creation: i64,
    length: u64,
    attributes: u32,
}

/// The stamp of what `path` names now, following links as the open does,
/// and whether it is a directory.
#[cfg(not(windows))]
fn path_stamp(path: &Path) -> Option<(Stamp, bool)> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((FileVersion::of(&metadata)?, metadata.is_dir()))
}

/// The stamp of an open handle, from its metadata.
#[cfg(not(windows))]
fn handle_stamp(_file: &std::fs::File, metadata: &std::fs::Metadata) -> Option<Stamp> {
    FileVersion::of(metadata)
}

#[cfg(not(windows))]
fn on_fixed_drive(_document_root: &Path) -> bool {
    false
}

/// Linux keeps what `stat` names as soon as it is read (doc/BENCHMARKS.md,
/// 2026-12-20).
#[cfg(not(windows))]
const fn stamp_is_recent(_stamp: &Stamp) -> bool {
    false
}

/// How long after its last change a file is left out of the cache on
/// Windows, in 100 ns units. NTFS takes its times from the system clock,
/// which moves in ticks of up to 15.6 ms, so two writes of the same length in
/// one tick leave the same stamp: a copy kept between them would be served
/// after the second. A file that has not changed for a second can no longer
/// share a stamp with its next version. This is Git's "racy" index rule.
#[cfg(windows)]
const RECENT_CHANGE: i64 = 10_000_000;

/// Whether the file changed too recently to be kept (see [`RECENT_CHANGE`]).
#[cfg(windows)]
fn stamp_is_recent(stamp: &Stamp) -> bool {
    /// 1601-01-01 to 1970-01-01, in 100 ns units.
    const UNIX_EPOCH_AS_FILETIME: i64 = 116_444_736_000_000_000;
    let Ok(since_epoch) = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) else {
        return true;
    };
    let Ok(ticks) = i64::try_from(since_epoch.as_nanos() / 100) else {
        return true;
    };
    stamp.change.max(stamp.write) > ticks + UNIX_EPOCH_AS_FILETIME - RECENT_CHANGE
}

#[cfg(windows)]
mod windows_stamp {
    use std::{
        ffi::c_void,
        os::windows::{ffi::OsStrExt, io::AsRawHandle},
        path::Path,
    };

    use super::Stamp;

    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const OBJ_CASE_INSENSITIVE: u32 = 0x40;
    const FILE_BASIC_INFO_CLASS: i32 = 0;
    const DRIVE_FIXED: u32 = 3;

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *mut u16,
    }

    #[repr(C)]
    struct ObjectAttributes {
        length: u32,
        root_directory: *mut c_void,
        object_name: *const UnicodeString,
        attributes: u32,
        security_descriptor: *mut c_void,
        security_quality_of_service: *mut c_void,
    }

    #[repr(C)]
    #[derive(Default)]
    struct FileNetworkOpenInformation {
        creation_time: i64,
        last_access_time: i64,
        last_write_time: i64,
        change_time: i64,
        allocation_size: i64,
        end_of_file: i64,
        file_attributes: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct FileBasicInfo {
        creation_time: i64,
        last_access_time: i64,
        last_write_time: i64,
        change_time: i64,
        file_attributes: u32,
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryFullAttributesFile(
            attributes: *const ObjectAttributes,
            information: *mut FileNetworkOpenInformation,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            file: std::os::windows::io::RawHandle,
            class: i32,
            information: *mut c_void,
            size: u32,
        ) -> i32;
        fn GetDriveTypeW(root: *const u16) -> u32;
    }

    /// `NtQueryFullAttributesFile` of a verbatim (`\\?\`) path, as the
    /// canonical document root is: its NT name is the same text after
    /// `\??\`, so no Win32 normalization is repeated here that the open did
    /// not do. It follows links as `CreateFileW` does, and runs no open,
    /// read or name query: on NTFS it is one query-open request, which file
    /// system filters see as a single callback (no `CREATE`, `READ`,
    /// `CLEANUP` or name normalization). Any other path gives `None`.
    pub(super) fn path_stamp(path: &Path) -> Option<(Stamp, bool)> {
        let mut name: Vec<u16> = path.as_os_str().encode_wide().collect();
        let verbatim = (*b"\\\\?\\").map(u16::from);
        if !name.starts_with(&verbatim) {
            return None;
        }
        name[1] = u16::from(b'?');
        let bytes = u16::try_from(name.len() * 2).ok()?;
        let object_name = UnicodeString {
            length: bytes,
            maximum_length: bytes,
            buffer: name.as_mut_ptr(),
        };
        let attributes = ObjectAttributes {
            length: u32::try_from(size_of::<ObjectAttributes>()).ok()?,
            root_directory: std::ptr::null_mut(),
            object_name: &raw const object_name,
            attributes: OBJ_CASE_INSENSITIVE,
            security_descriptor: std::ptr::null_mut(),
            security_quality_of_service: std::ptr::null_mut(),
        };
        let mut information = FileNetworkOpenInformation::default();
        // SAFETY: `attributes` points at a counted name in `name`, both live
        // across the call, and `information` is writable for its full size.
        let status =
            unsafe { NtQueryFullAttributesFile(&raw const attributes, &raw mut information) };
        if status < 0 {
            return None;
        }
        Some((
            Stamp {
                change: information.change_time,
                write: information.last_write_time,
                creation: information.creation_time,
                length: u64::try_from(information.end_of_file).ok()?,
                attributes: information.file_attributes,
            },
            information.file_attributes & FILE_ATTRIBUTE_DIRECTORY != 0,
        ))
    }

    /// The stamp of an open handle: its `FILE_BASIC_INFO`, one query, with
    /// the length its metadata already gave.
    pub(super) fn handle_stamp(
        file: &std::fs::File,
        metadata: &std::fs::Metadata,
    ) -> Option<Stamp> {
        let mut information = FileBasicInfo::default();
        // SAFETY: the handle is owned by `file` and outlives this call, and
        // `information` is writable for the size passed.
        let succeeded = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FILE_BASIC_INFO_CLASS,
                (&raw mut information).cast(),
                u32::try_from(size_of::<FileBasicInfo>()).ok()?,
            )
        };
        (succeeded != 0).then_some(Stamp {
            change: information.change_time,
            write: information.last_write_time,
            creation: information.creation_time,
            length: metadata.len(),
            attributes: information.file_attributes,
        })
    }

    /// Whether a canonical document root (`\\?\X:\...`) is on a drive
    /// Windows reports as fixed and local. A network share canonicalizes to
    /// `\\?\UNC\...`, and a mapped or substituted drive to what it stands
    /// for, so neither passes.
    pub(super) fn on_fixed_drive(document_root: &Path) -> bool {
        let text = document_root.as_os_str().to_string_lossy();
        let rest = text.strip_prefix(r"\\?\").unwrap_or(&text);
        let drive = rest.as_bytes();
        if drive.len() < 3
            || !drive[0].is_ascii_alphabetic()
            || drive[1] != b':'
            || drive[2] != b'\\'
        {
            return false;
        }
        let root: Vec<u16> = rest[..3].encode_utf16().chain([0]).collect();
        // SAFETY: `root` is a NUL-terminated UTF-16 string that outlives the
        // call.
        unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_FIXED }
    }
}

#[cfg(windows)]
use windows_stamp::{handle_stamp, on_fixed_drive, path_stamp};

impl std::fmt::Debug for SmallFileCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SmallFileCache")
            .field("bytes", &self.bytes)
            .finish_non_exhaustive()
    }
}
