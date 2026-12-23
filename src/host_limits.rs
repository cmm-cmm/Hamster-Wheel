//! What this process may use: CPUs, and memory with where its limit comes
//! from.
//!
//! PHP workers are sized from it (`src/php_sizing.rs`). In a container the
//! machine's own figures are the wrong ones: `docker run --memory 512m` on a
//! 64 GiB host leaves 512 MiB, and going past it does not fail an allocation,
//! it has the kernel kill a process.

use std::num::NonZeroUsize;

/// Where a memory limit comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemorySource {
    /// A control group: a container's `--memory`, a Kubernetes limit or
    /// systemd's `MemoryMax=`.
    ControlGroup,
    /// The machine's physical memory.
    Machine,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryLimit {
    pub bytes: u64,
    pub source: MemorySource,
}

impl MemoryLimit {
    /// `a 512 MiB memory limit`, for the log.
    pub fn describe(self) -> String {
        let mib = self.bytes / (1024 * 1024);
        match self.source {
            MemorySource::ControlGroup => format!("a {mib} MiB memory limit"),
            MemorySource::Machine => format!("{mib} MiB of machine memory"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostLimits {
    /// CPUs this process may use. The standard library already applies the
    /// scheduler affinity and a control group's CPU quota, rounded down.
    pub cpus: usize,
    /// `None` when the platform offers no reading.
    pub memory: Option<MemoryLimit>,
}

pub fn detect() -> HostLimits {
    HostLimits {
        cpus: std::thread::available_parallelism().map_or(1, NonZeroUsize::get),
        memory: memory_limit(),
    }
}

/// Whether this process runs in a container made from an image, as far as
/// Docker, Podman and Kubernetes show it. Only for the wording of advice.
pub fn in_container() -> bool {
    cfg!(target_os = "linux")
        && (["/.dockerenv", "/run/.containerenv"]
            .iter()
            .any(|marker| std::path::Path::new(marker).exists())
            || std::env::var_os("KUBERNETES_SERVICE_HOST").is_some())
}

/// The smaller of the control group's limit and the machine's memory.
fn memory_limit() -> Option<MemoryLimit> {
    effective(physical_memory(), control_group::memory_limit())
}

fn effective(machine: Option<u64>, group: Option<u64>) -> Option<MemoryLimit> {
    match (machine, group) {
        // An "unlimited" version 1 group reports a number near 2^63.
        (Some(machine), Some(group)) if group >= machine => Some(MemoryLimit {
            bytes: machine,
            source: MemorySource::Machine,
        }),
        (_, Some(group)) => Some(MemoryLimit {
            bytes: group,
            source: MemorySource::ControlGroup,
        }),
        (Some(machine), None) => Some(MemoryLimit {
            bytes: machine,
            source: MemorySource::Machine,
        }),
        (None, None) => None,
    }
}

/// Processes the kernel has killed in this process's control group because it
/// reached its memory limit, since the group was created. `None` without a
/// control group reading.
pub fn out_of_memory_kills() -> Option<u64> {
    control_group::out_of_memory_kills()
}

#[cfg(target_os = "linux")]
fn physical_memory() -> Option<u64> {
    parse_mem_total(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

#[cfg(any(target_os = "linux", test))]
fn parse_mem_total(meminfo: &str) -> Option<u64> {
    let line = meminfo.lines().find(|line| line.starts_with("MemTotal:"))?;
    let kib: u64 = line["MemTotal:".len()..]
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse()
        .ok()?;
    kib.checked_mul(1024)
}

#[cfg(windows)]
fn physical_memory() -> Option<u64> {
    #[repr(C)]
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(status: *mut MemoryStatusEx) -> i32;
    }

    let mut status = MemoryStatusEx {
        length: u32::try_from(std::mem::size_of::<MemoryStatusEx>()).ok()?,
        memory_load: 0,
        total_phys: 0,
        avail_phys: 0,
        total_page_file: 0,
        avail_page_file: 0,
        total_virtual: 0,
        avail_virtual: 0,
        avail_extended_virtual: 0,
    };
    // SAFETY: `status` is writable and `length` is its exact size, as the
    // call requires.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    (ok != 0).then_some(status.total_phys)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn physical_memory() -> Option<u64> {
    None
}

#[cfg(not(target_os = "linux"))]
mod control_group {
    pub(super) fn memory_limit() -> Option<u64> {
        None
    }

    pub(super) fn out_of_memory_kills() -> Option<u64> {
        None
    }
}

/// Linux control groups, versions 1 and 2.
#[cfg(target_os = "linux")]
mod control_group {
    use std::{
        fs,
        path::{Component, Path, PathBuf},
    };

    const ROOT: &str = "/sys/fs/cgroup";

    pub(super) fn memory_limit() -> Option<u64> {
        limit_under(
            Path::new(ROOT),
            &fs::read_to_string("/proc/self/cgroup").ok()?,
        )
    }

    pub(super) fn out_of_memory_kills() -> Option<u64> {
        kills_under(
            Path::new(ROOT),
            &fs::read_to_string("/proc/self/cgroup").ok()?,
        )
    }

    /// The memory controller's directories for this process, innermost first:
    /// its own group and every group above it, up to the mount.
    ///
    /// Inside a container `/proc/self/cgroup` may name the group as the host
    /// sees it while the mount shows only the container's own, so the named
    /// path does not exist there and the mount itself is the answer. Walking
    /// up reaches it either way.
    fn groups(root: &Path, membership: &str) -> Option<(Version, Vec<PathBuf>)> {
        let mut unified = None;
        let mut memory = None;
        for line in membership.lines() {
            let mut fields = line.splitn(3, ':');
            let (Some(_), Some(controllers), Some(path)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if controllers.is_empty() {
                unified = Some(path);
            } else if controllers.split(',').any(|name| name == "memory") {
                memory = Some(path);
            }
        }
        // A hybrid system lists both; the memory controller is where it says.
        let (version, mount, path) = match (memory, unified) {
            (Some(path), _) => (Version::One, root.join("memory"), path),
            (None, Some(path)) => (Version::Two, root.to_path_buf(), path),
            (None, None) => return None,
        };
        let relative: PathBuf = Path::new(path)
            .components()
            .filter(|component| matches!(component, Component::Normal(_)))
            .collect();
        Some((
            version,
            relative
                .ancestors()
                .map(|ancestor| mount.join(ancestor))
                .collect(),
        ))
    }

    #[derive(Clone, Copy)]
    enum Version {
        One,
        Two,
    }

    /// The smallest limit on the way up: a group is held to every limit above
    /// it as well as its own.
    pub(super) fn limit_under(root: &Path, membership: &str) -> Option<u64> {
        let (version, groups) = groups(root, membership)?;
        let file = match version {
            Version::One => "memory.limit_in_bytes",
            Version::Two => "memory.max",
        };
        groups
            .iter()
            .filter_map(|group| fs::read_to_string(group.join(file)).ok())
            // `max` in version 2 means no limit and does not parse.
            .filter_map(|limit| limit.trim().parse().ok())
            .min()
    }

    pub(super) fn kills_under(root: &Path, membership: &str) -> Option<u64> {
        let (version, groups) = groups(root, membership)?;
        let file = match version {
            Version::One => "memory.oom_control",
            Version::Two => "memory.events",
        };
        let events = groups
            .iter()
            .find_map(|group| fs::read_to_string(group.join(file)).ok())?;
        events
            .lines()
            .find_map(|line| line.strip_prefix("oom_kill "))?
            .trim()
            .parse()
            .ok()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        struct Tree(PathBuf);

        impl Tree {
            fn new(name: &str) -> Self {
                let path = std::env::temp_dir()
                    .join(format!("hamster-cgroup-{name}-{}", std::process::id()));
                let _ = fs::remove_dir_all(&path);
                fs::create_dir_all(&path).unwrap();
                Self(path)
            }

            fn write(&self, file: &str, text: &str) {
                let path = self.0.join(file);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, text).unwrap();
            }
        }

        impl Drop for Tree {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        #[test]
        fn version_two_takes_the_smallest_limit_on_the_way_up() {
            let tree = Tree::new("v2");
            tree.write("system.slice/memory.max", "536870912\n");
            tree.write("system.slice/hamster.service/memory.max", "max\n");
            tree.write(
                "system.slice/hamster.service/memory.events",
                "low 0\nhigh 0\nmax 12\noom 3\noom_kill 2\n",
            );
            let membership = "0::/system.slice/hamster.service\n";
            assert_eq!(limit_under(&tree.0, membership), Some(536_870_912));
            assert_eq!(kills_under(&tree.0, membership), Some(2));
        }

        #[test]
        fn a_container_reads_its_own_mount() {
            // Version 2 with a private namespace, then version 1, where the
            // path is the host's and exists only outside the container.
            let tree = Tree::new("container");
            tree.write("memory.max", "268435456\n");
            assert_eq!(limit_under(&tree.0, "0::/\n"), Some(268_435_456));
            tree.write("memory/memory.limit_in_bytes", "134217728\n");
            tree.write(
                "memory/memory.oom_control",
                "oom_kill_disable 0\nunder_oom 0\noom_kill 5\n",
            );
            let membership = "5:cpu,cpuacct:/docker/abc\n4:memory:/docker/abc\n0::/docker/abc\n";
            assert_eq!(limit_under(&tree.0, membership), Some(134_217_728));
            assert_eq!(kills_under(&tree.0, membership), Some(5));
        }

        #[test]
        fn no_limit_is_no_reading() {
            let tree = Tree::new("none");
            tree.write("memory.max", "max\n");
            assert_eq!(limit_under(&tree.0, "0::/\n"), None);
            assert_eq!(limit_under(&tree.0, "garbage"), None);
            assert_eq!(kills_under(&tree.0, "0::/\n"), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_group_limit_above_the_machine_is_no_limit() {
        let machine = MemoryLimit {
            bytes: 1 << 30,
            source: MemorySource::Machine,
        };
        assert_eq!(effective(Some(1 << 30), None), Some(machine));
        assert_eq!(
            effective(Some(1 << 30), Some(9_223_372_036_854_771_712)),
            Some(machine)
        );
        assert_eq!(
            effective(Some(1 << 30), Some(1 << 29)),
            Some(MemoryLimit {
                bytes: 1 << 29,
                source: MemorySource::ControlGroup
            })
        );
        assert_eq!(effective(None, None), None);
    }

    #[test]
    fn reads_total_memory_in_bytes() {
        assert_eq!(
            parse_mem_total("MemTotal:       16465232 kB\nMemFree: 1 kB\n"),
            Some(16_465_232 * 1024)
        );
        assert_eq!(parse_mem_total("MemFree: 1 kB\n"), None);
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn detects_this_machine() {
        let limits = detect();
        assert!(limits.cpus >= 1);
        let memory = limits.memory.expect("a memory reading");
        assert!(memory.bytes > 64 * 1024 * 1024, "{memory:?}");
    }
}
