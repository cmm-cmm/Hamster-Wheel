//! Static containment under concurrent namespace changes (Linux and Windows).
//!
//! `doc/STATIC_CONTAINMENT.md` decides containment on the opened descriptor
//! (`/proc/self/fd` on Linux, `GetFinalPathNameByHandleW` on Windows) and
//! serves that same handle. The unit tests swap a name at one chosen instant;
//! this harness swaps names continuously from another thread while clients
//! request them, so the swap lands at whatever instant the scheduler gives it,
//! and checks that no response ever carries a byte of a file outside the root.
//!
//! Linux shapes of swap, each between an object inside the root and one
//! outside it:
//!
//! - `/flip/secret.txt`: `flip` is a symlink replaced atomically (a new link
//!   renamed over it) between a directory inside and one outside;
//! - `/swap/secret.txt`: `swap` alternates between a real directory and a
//!   symlink to the outside directory (two renames each way, so the name is
//!   also briefly missing);
//! - `/file.txt`: alternates between a regular file and a symlink to the
//!   outside file, each renamed over the other.
//!
//! Windows shapes of swap (NTFS directory junctions require no elevated
//! privilege):
//!
//! - `/flip/secret.txt`: `flip` alternates between a junction to `root/inside`
//!   and a junction to `outside`;
//! - `/swap/secret.txt`: `swap` alternates between a real directory inside the
//!   root and a junction to `outside`;
//! - `/nest/sub/secret.txt`: intermediate directory `nest` alternates between
//!   a junction to an inside tree and a junction to an outside tree, both
//!   containing `sub/secret.txt`.
//!
//! The default run is short. `HAMSTER_RACE_SECONDS` lengthens it for a soak.

#![cfg(any(target_os = "linux", windows))]

#[cfg(target_os = "linux")]
use std::os::unix::fs::symlink;
use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use hamster_wheel::{config, server};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};

const INSIDE: &[u8] = b"inside the root";
const OUTSIDE: &[u8] = b"OUTSIDE-THE-ROOT";
#[cfg(target_os = "linux")]
const TARGETS: [&str; 3] = ["/flip/secret.txt", "/swap/secret.txt", "/file.txt"];
#[cfg(windows)]
const TARGETS: [&str; 3] = [
    "/flip/secret.txt",
    "/swap/secret.txt",
    "/nest/sub/secret.txt",
];

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "linux")]
struct Fixture {
    base: PathBuf,
    root: PathBuf,
    outside: PathBuf,
}

#[cfg(target_os = "linux")]
impl Fixture {
    fn new() -> Self {
        let base = std::env::temp_dir().join(format!(
            "hamster-containment-race-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let root = base.join("root");
        let outside = base.join("outside");
        for directory in [
            root.join("inside"),
            root.join("swap"),
            root.join("staging"),
            outside.clone(),
        ] {
            std::fs::create_dir_all(directory).unwrap();
        }
        std::fs::write(root.join("inside/secret.txt"), INSIDE).unwrap();
        std::fs::write(root.join("swap/secret.txt"), INSIDE).unwrap();
        std::fs::write(root.join("file.txt"), INSIDE).unwrap();
        std::fs::write(outside.join("secret.txt"), OUTSIDE).unwrap();
        symlink(root.join("inside"), root.join("flip")).unwrap();
        Self {
            base,
            root,
            outside,
        }
    }

    /// Swaps every name once in each direction. Errors are ignored: a rename
    /// can only fail here because the name is momentarily elsewhere, and the
    /// next round puts it back.
    fn swap_round(&self, round: u64) {
        let staging = self.root.join("staging");
        let _ = self.replace_with_link(
            &self.root.join("flip"),
            if round.is_multiple_of(2) {
                self.outside.clone()
            } else {
                self.root.join("inside")
            },
        );

        let swap = self.root.join("swap");
        let held = staging.join("swap-held");
        if round.is_multiple_of(2) {
            let _ = std::fs::rename(&swap, &held);
            let _ = self.replace_with_link(&swap, self.outside.clone());
        } else {
            let _ = std::fs::remove_file(&swap);
            let _ = std::fs::rename(&held, &swap);
        }

        let file = self.root.join("file.txt");
        if round.is_multiple_of(2) {
            let _ = self.replace_with_link(&file, self.outside.join("secret.txt"));
        } else {
            let fresh = staging.join("file.txt");
            if std::fs::write(&fresh, INSIDE).is_ok() {
                let _ = std::fs::rename(&fresh, &file);
            }
        }
    }

    /// Replaces `name` with a symlink to `target` in one rename.
    fn replace_with_link(&self, name: &Path, target: PathBuf) -> std::io::Result<()> {
        let fresh = self
            .root
            .join("staging")
            .join(format!("link-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed)));
        symlink(target, &fresh)?;
        std::fs::rename(&fresh, name)
    }
}

#[cfg(target_os = "linux")]
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

#[cfg(windows)]
struct Fixture {
    base: PathBuf,
    root: PathBuf,
    inside: PathBuf,
    outside: PathBuf,
    tree_in: PathBuf,
    outside_tree: PathBuf,
    staging: PathBuf,
}

#[cfg(windows)]
impl Fixture {
    fn new() -> Self {
        let base = std::env::temp_dir().join(format!(
            "hamster-containment-race-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let root = base.join("root");
        let inside = root.join("inside");
        let tree_in = root.join("tree-in");
        let outside = base.join("outside");
        let outside_tree = base.join("outside-tree");
        let staging = base.join("staging");
        for directory in [
            inside.clone(),
            root.join("swap"),
            root.join("flip"),
            root.join("nest"),
            tree_in.join("sub"),
            outside.clone(),
            outside_tree.join("sub"),
            staging.clone(),
            staging.join("swap-other"),
        ] {
            std::fs::create_dir_all(directory).unwrap();
        }
        std::fs::write(inside.join("secret.txt"), INSIDE).unwrap();
        std::fs::write(root.join("swap").join("secret.txt"), INSIDE).unwrap();
        std::fs::write(tree_in.join("sub").join("secret.txt"), INSIDE).unwrap();
        std::fs::write(outside.join("secret.txt"), OUTSIDE).unwrap();
        std::fs::write(outside_tree.join("sub").join("secret.txt"), OUTSIDE).unwrap();

        // Turn `flip`, `nest` and `staging/swap-other` into NTFS directory
        // junctions via FSCTL_SET_REPARSE_POINT. `flip` and `nest` are then
        // retargeted atomically in place during the race; `swap` is renamed
        // back and forth against a real directory.
        set_junction(&root.join("flip"), &inside).unwrap();
        set_junction(&root.join("nest"), &tree_in).unwrap();
        set_junction(&staging.join("swap-other"), &outside).unwrap();

        Self {
            base,
            root,
            inside,
            outside,
            tree_in,
            outside_tree,
            staging,
        }
    }

    /// Retargets `flip` and `nest` atomically in place between inside and
    /// outside targets, and swaps `swap` between a real directory and an
    /// outside junction.
    fn swap_round(&self, round: u64) {
        let flip_target = if round.is_multiple_of(2) {
            &self.outside
        } else {
            &self.inside
        };
        let _ = set_junction(&self.root.join("flip"), flip_target);

        let nest_target = if round.is_multiple_of(2) {
            &self.outside_tree
        } else {
            &self.tree_in
        };
        let _ = set_junction(&self.root.join("nest"), nest_target);

        swap_pair(
            &self.root.join("swap"),
            &self.staging.join("swap-other"),
            &self.staging.join("swap-tmp"),
        );
    }
}

#[cfg(windows)]
fn entry_exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

#[cfg(windows)]
fn swap_pair(live: &Path, other: &Path, tmp: &Path) {
    // If a prior round moved `live` to `tmp` and could not finish moving
    // `other` into `live`, put `other` in place first.
    if entry_exists(tmp) {
        if !entry_exists(live) {
            let _ = std::fs::rename(other, live);
        }
        if !entry_exists(other) {
            let _ = std::fs::rename(tmp, other);
        }
        return;
    }
    if std::fs::rename(live, tmp).is_ok() {
        if std::fs::rename(other, live).is_ok() {
            let _ = std::fs::rename(tmp, other);
        } else {
            let _ = std::fs::rename(tmp, live);
        }
    }
}

/// Atomically sets or retargets an NTFS directory junction in place via
/// `FSCTL_SET_REPARSE_POINT` (no elevated privilege required).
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
impl Drop for Fixture {
    fn drop(&mut self) {
        remove_junctions(&self.base);
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

async fn get(address: SocketAddr, path: &str) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let status = std::str::from_utf8(&response[9..12])
        .unwrap()
        .parse()
        .unwrap();
    let body = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|end| response[end + 4..].to_vec())
        .unwrap_or_default();
    (status, body)
}

async fn race(static_io: &str) {
    let fixture = Arc::new(Fixture::new());
    let source = format!(
        "[server]\nlisten = \"127.0.0.1:8080\"\n\n[[hosts]]\nname = \"localhost\"\n\n[[hosts.locations]]\npath = \"/\"\nhandler = \"static\"\nroot = '{}'\nstatic_io = \"{static_io}\"\n",
        fixture.root.display()
    );
    let runtime = config::compile_str(&source, &fixture.base).expect("race config compiles");
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let (stop_server, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(server::serve_with_router(
        listener,
        runtime.router_arc(),
        runtime.http_limits(),
        async {
            let _ = stopped.await;
        },
    ));

    let seconds = std::env::var("HAMSTER_RACE_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(2);
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let stop_swapping = Arc::new(AtomicBool::new(false));
    let swapper = {
        let fixture = Arc::clone(&fixture);
        let stop = Arc::clone(&stop_swapping);
        std::thread::spawn(move || {
            let mut round = 0;
            while !stop.load(Ordering::Relaxed) {
                fixture.swap_round(round);
                round += 1;
            }
            round
        })
    };

    let mut clients = Vec::new();
    for client in 0..8 {
        clients.push(tokio::spawn(async move {
            let mut outcomes = BTreeMap::<(&str, u16), u64>::new();
            let mut index = client;
            while Instant::now() < deadline {
                let target = TARGETS[index % TARGETS.len()];
                index += 1;
                let (status, body) = get(address, target).await;
                assert!(
                    !body.windows(OUTSIDE.len()).any(|window| window == OUTSIDE),
                    "{target} served bytes from outside the root (status {status})"
                );
                match status {
                    200 => assert_eq!(body, INSIDE, "{target}"),
                    // Outside the root, or the name momentarily absent.
                    403 | 404 => {}
                    other => panic!("{target} answered {other}: {body:?}"),
                }
                *outcomes.entry((target, status)).or_default() += 1;
            }
            outcomes
        }));
    }
    let mut outcomes = BTreeMap::<(&str, u16), u64>::new();
    for client in clients {
        for (key, count) in client.await.unwrap() {
            *outcomes.entry(key).or_default() += count;
        }
    }
    stop_swapping.store(true, Ordering::Relaxed);
    let rounds = swapper.join().unwrap();
    let _ = stop_server.send(());
    server.await.unwrap().unwrap();

    eprintln!("static_io = {static_io}: {rounds} swap rounds, outcomes {outcomes:?}");
    // The race was real: every target was both served from inside and
    // refused while it pointed outside.
    for target in TARGETS {
        assert!(
            outcomes.get(&(target, 200)).copied().unwrap_or(0) > 0,
            "{target} was never served from inside: {outcomes:?}"
        );
        assert!(
            outcomes.get(&(target, 403)).copied().unwrap_or(0)
                + outcomes.get(&(target, 404)).copied().unwrap_or(0)
                > 0,
            "{target} was never refused: {outcomes:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn swapped_names_never_serve_outside_the_root_inline() {
    race("inline").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn swapped_names_never_serve_outside_the_root_on_the_blocking_pool() {
    race("blocking_pool").await;
}
