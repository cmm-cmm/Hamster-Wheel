# Static File Opened-Handle Containment

Status: Windows since 0.5; Linux since 12/12/2026 (see Linux below). Other Unix
targets keep the pathname model.

## Problem

The previous static path decided containment on a pathname and then opened the
file by that pathname:

```text
normalize -> pathname metadata -> canonicalize -> starts_with(root)
          -> File::open(canonical pathname) -> metadata(handle) -> serve handle
```

A controlled probe showed that the namespace can change between the
containment check and `File::open`. Final-file replacement, intermediate
directory replacement and junction replacement were all reproduced. In the
junction case the validated location was inside the document root while the
opened handle resolved outside it.

## Windows model

Windows static containment validates the final resolved location of the opened
file handle and serves that same handle:

```text
normalize -> open candidate (index selection only if that open is refused)
          -> GetFinalPathNameByHandleW(handle) -> starts_with(root)
          -> metadata(handle) -> GET of <= 64 KiB: read through the handle
                               -> larger GET streams handle / HEAD drops handle
```

No pathname is reopened after validation. The open, final-path query,
containment check, metadata and -- for a GET of at most 64 KiB -- the read all
run in one `spawn_blocking` call, so a small file costs one blocking-pool
round trip. Above that size the validated `std::fs::File` becomes the
`tokio::fs::File` owned by `ResponseBody::file`, so streaming, the 128 KiB
frame limit and Hyper backpressure are unchanged. GET and HEAD share one
resolution and therefore one containment decision. A file that shrank between
the metadata and the read is served as what was read, with that length.

### Representation

`std::fs::canonicalize` on Windows is itself `CreateFileW` plus
`GetFinalPathNameByHandleW(VOLUME_NAME_DOS)` (Rust 1.98.1 standard library).
The document root is canonicalized that way when configuration compiles, and
the opened handle is queried with the same flags, so both sides use the same
`\\?\C:\...` form and the names the filesystem stores. Measured on NTFS:

- canonical pathname and handle final path were byte-identical for a file, a
  nested file, an inside junction and an outside junction;
- opening a file through an upper-cased path returned the stored casing;
- `Path::starts_with` compares components, so `\\?\C:\www` does not contain
  `\\?\C:\www-other`; the drive letter compares case-insensitively; other
  components compare exactly; and a `\\?\` path never matches a non-verbatim
  one, which fails closed.

No lowercase or other string normalization is applied. Because both sides are
filesystem-reported names, exact comparison is also correct inside a
per-directory case-sensitive directory. Renaming the document root to
different casing after startup makes every request fail closed with 403.

### Reparse points

Junctions and symbolic links are followed by the open, as before. A target that
resolves inside the root is served; a target that resolves outside it is
rejected with 403. `FILE_FLAG_OPEN_REPARSE_POINT` is not used because it would
open the link rather than the object being served. Symbolic-link creation needs
a privilege this development machine does not hold, so only junctions have been
exercised here.

### Directory and index selection

The candidate is opened first. A plain open of a directory returns
`ERROR_ACCESS_DENIED`, and only on that failure does a pathname metadata lookup
decide whether to append `index.html`; access denied on anything else is
returned as it was. This is index selection, not containment: opening a
directory would need `FILE_FLAG_BACKUP_SEMANTICS`, and that flag also changes
access checks when the backup privilege is enabled. The served handle is
therefore always a plain read open. On Windows a metadata query is itself an
open, so a file now costs one open where it used to cost two (2026-10-19). If
the namespace changes after the lookup, whatever is opened is still validated
by its handle.

### Observed filesystem behavior

- Renaming a file after it is opened moves the handle's final path with it; the
  handle keeps reading the original object.
- NTFS refuses to rename a directory while a file below it is open.
- A file deleted after it is opened reports a final path under
  `\\?\C:\$Extend\$Deleted\`, so it is rejected with 403.

## Errors

| Case | Response |
|---|---|
| candidate or index not found | 404 |
| open denied | 403 |
| opened final location outside the root | 403 |
| final-path query failed | 500, operator log without a path |
| opened object is not a regular file | 404 |
| other I/O error | 500, operator log |

Response bodies are fixed strings and never contain a resolved path.

## Evidence

Unit tests in `src/static_files.rs` (`windows_containment_tests`) use a
test-only seam that pauses resolution after the open and after validation.
They cover inside and outside files, inside and outside junctions, a
`www-other` sibling reached through a junction, file replacement, junction
retargeting and intermediate-directory replacement after open, and a namespace
change after validation. Each seam test asserts that its namespace change ran.
The seam does not exist outside unit-test builds.

The tests were run against four deliberately wrong implementations. Reopening
the pathname after validation, taking HEAD metadata from the pathname, the old
canonicalize-then-open model, and a string-prefix containment check each fail
at least one of them.

Raced on Windows (2026-12-15): `tests/containment_race.rs` races three NTFS
shapes against eight concurrent clients under both `static_io = "inline"` and
`"blocking_pool"`: `/flip/secret.txt` (junction retargeted atomically in place
via `FSCTL_SET_REPARSE_POINT` between an inside directory and an outside
directory), `/nest/sub/secret.txt` (intermediate junction retargeted atomically
in place between an inside tree and an outside tree), and `/swap/secret.txt`
(real directory renamed back and forth against an outside junction). Every
response must be `200` with the inside bytes, `403`, or `404`, and both
served and refused outcomes must occur. A 60-second release run per mode
served 436,986 requests across 22,517 swap rounds inline and 505,561 requests
across 21,540 swap rounds on the blocking pool (942,547 requests total) with
zero bytes from outside. Checked against a pathname-model mutant
(`std::fs::canonicalize(&candidate)` instead of `final_path_of(&file)`): both
`tests/containment_race.rs` (0.10 s, serving outside bytes on `/flip` and
`/nest`) and `sendfile::tests::a_name_swapped_under_it_never_serves_outside_the_root`
(0.01 s, racing an atomic in-place junction under `lookup_within`) fail
immediately.

Performance: see `benchmarks/results/static_containment_20260921.md` and
`doc/BENCHMARKS.md` (Windows `static_io` A/B and saturation sweep, 2026-12-15).

## Linux

The candidate is opened once with `O_NONBLOCK` (a FIFO or device node cannot
park a blocking-pool thread; it is refused afterwards as not a regular file).
A directory selects its `index.html`, which is opened and validated on its own
descriptor. The final location is `readlink("/proc/self/fd/N")`, compared
component-wise with the canonical root, and the same descriptor supplies the
metadata and the body; a small GET is read in that same blocking task. A file
unlinked after the open reads back with a ` (deleted)` suffix, which still lies
beneath its directory. Without `/proc` the request fails closed with 500.

Verified natively on Linux: `static_files::linux_containment` (an escaping link
swapped in after validation does not change the served bytes; a prefix sibling
`public-other` is outside) and `tests/static_files.rs`
(`unix_links_are_decided_on_where_they_resolve`,
`unix_special_files_and_file_prefixes_are_not_found_without_blocking`).

Raced on Linux (2026-12-14): `tests/containment_race.rs` swaps names from
another thread while eight clients request them, under both `static_io`
modes: a symlink renamed over between a directory inside and one outside, a
directory replaced by a symlink to the outside one and back, and a file
replaced by a symlink to an outside file and back. Every response must be
`200` with the inside bytes, `403` or `404`, and both kinds must occur, so
the swaps really landed during requests. The default run is two seconds per
mode; `HAMSTER_RACE_SECONDS=60` in release served 1.98 million requests
inline and 1.45 million on the blocking pool with no byte from outside.
Checked against a mutant that takes the opened *name* as the final location
(the pathname model): all three shapes then serve the outside file within
the two-second run. `lookup_within`, which FastCGI static files and
`X-Sendfile` use, has the same race in
`sendfile::tests::a_name_swapped_under_it_never_serves_outside_the_root`,
which the same mutant also fails. Hard links are outside this model: a hard
link inside the root is a name inside the root, and only the operator can
keep one from pointing at a private file.

### Kept small files

Since 2026-12-20 an inline location on Linux keeps the small files it has
read whole (`SmallFileCache` in `src/static_files.rs`): a plain GET of at
most 64 KiB, with no precompressed sidecar to choose from, stores the bytes
it read through the validated descriptor, with that descriptor's device,
inode, length and status change time, and the path the request named (a
directory's `index.html` included). The entry is kept only after the
containment check, the access rules and the PHP-source rule have passed for
that object, and only if `stat` of the path still names it at that moment.
A later GET for the same request path calls `stat` on that path and serves
the kept bytes only when all four values match; anything else drops the
entry and takes the full path above. Writing or truncating the file changes
its change time, and renaming another file or a link over its name changes
the inode, so a link swapped in to the outside is opened and refused as
before, and the kept bytes are always those of the object that was
validated under that name. Not seen: a directory higher up renamed, with the
same inode reached by the same name through a new link; the client then gets
the bytes it already got from that URL. The cache belongs to one
configuration generation (a reload starts empty), holds at most 8 MiB or
4,096 files per location, and stops adding when full. It saved five of six
system calls per small GET: CPU per request fell from 18.1 to 12.9 µs at
C32 (doc/BENCHMARKS.md, 2026-12-20).

Since 2026-12-22 Windows keeps them too, where the location's `static_io` is
`auto` and the root is on a drive `GetDriveTypeW` calls fixed (a network
share canonicalizes to `\\?\UNC\...` and never qualifies), or where it is
`inline`. A hit there costs one `NtQueryFullAttributesFile` of the path, run
on the connection's thread: no open, read, name query or close, so none of
the 8 file-system requests and 24 filter callbacks per GET that the
2026-12-15 ETW profile found, and no blocking-pool hand-off. A miss still
opens, checks and reads on the blocking pool. A path query gives no file
identity, so the stamp compared is the change time (updated by every write,
truncation and rename, and set back only by a deliberate
`SetFileInformationByHandle`) with the last-write and creation times, the
length and the attributes; the handle's own `FILE_BASIC_INFO` gives the
stamp of what was read, and the entry is kept only when the path still gives
the same one. NTFS takes those times from a clock that moves in ticks of up
to 15.6 ms, so two writes of the same length in one tick would leave one
stamp: a file is therefore not kept until a second after its last change,
Git's "racy" rule. This stamp is not a `FileVersion`, so the compression
cache, keyed by version alone, still keeps nothing on Windows: files unpacked
in one tick can share every one of these values. Measured on a GitHub
Windows runner: 5.1x the requests per second and a sixth of the CPU per
request at C32 (doc/BENCHMARKS.md, 2026-12-22).

### Which thread runs it

`static_io` (doc/CONFIGURATION.md) only chooses the thread: the connection's
runtime thread or Tokio's blocking pool. The open, the containment decision on
the opened descriptor and the read are the same code either way, and the
static tests run the link, FIFO and file-prefix cases in both modes. Inline is
safe from a FIFO because the open is non-blocking.

## Other Unix targets

macOS and the BSDs canonicalize the opened name for the containment check, the
pathname model. They serve the opened descriptor but are not qualified against
concurrent namespace changes.

## Not established

UNC/SMB roots, volumes mounted in folders, ReFS, hard links and per-directory
case-sensitive directories have not been exercised. Content changed through the
same file object after validation is served as changed; this design fixes which
object is served, not its contents.
