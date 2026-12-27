//! What `--validate` prints: the resources a configuration file compiles to.
//!
//! The 0.8 scope asks for a `validate` CLI operation. Its value is not that it
//! parses TOML — a server start does that too, loudly — but that it does so
//! **without starting anything**: no PHP worker is spawned, no listener is
//! bound, no log file is created, no Job Object is established. An operator
//! can therefore check a replacement configuration on the machine that will
//! run it, while the current server keeps serving. The one program it runs is
//! PHP itself, for a moment and without the application, to say with which
//! settings the workers would run.
//!
//! The report is `key=value` lines, like the control protocol, so it can be
//! read by a person and grepped by a script. It lists the resources the file
//! compiles to rather than the full route table: the compiled router answers
//! routing questions and does not enumerate itself, and inventing a second
//! description of the routes here would be a second thing to keep true.

use std::{collections::BTreeMap, fmt::Write as _};

use crate::{config::RuntimeConfig, php_sizing::PhpSettings};

/// The report for a configuration that compiled. `php` is what each pool's PHP
/// said about its own settings, by label (`php_sizing::ask_php`); a pool that
/// is not in it is reported without them.
pub fn report(config: &RuntimeConfig, php: &BTreeMap<String, PhpSettings>) -> String {
    let mut out = String::with_capacity(1_024);
    out.push_str("configuration=ok\n");
    // Which build read the file. A deployment that validates with one binary
    // and starts another has learned nothing, so the answer names itself.
    let _ = writeln!(
        out,
        "version={} build={}",
        crate::config::VERSION,
        single_line(crate::config::BUILD_STAMP)
    );

    if let Some(address) = config.listen_address() {
        let _ = writeln!(out, "listener=http://{address}");
    }
    if let Some(tls) = config.tls() {
        let certificates = tls.certificates();
        let _ = writeln!(
            out,
            "listener=https://{} certificates={} handshake_timeout_seconds={} http2={}",
            tls.address(),
            certificates.len(),
            tls.handshake_timeout().as_secs(),
            tls.http2()
        );
        let _ = writeln!(out, "tls {}", tls.options_summary());
        for certificate in certificates.iter() {
            // Expiry is the one fact about a certificate file that an operator
            // most often wants before a deployment, and loading it is the main
            // thing that can fail here.
            let _ = writeln!(
                out,
                "certificate={} names={} not_after={} days_left={} ocsp={}",
                single_line(&certificate.field),
                single_line(&certificate.names),
                single_line(&certificate.not_after),
                certificate.days_left,
                if certificate.ocsp { "stapled" } else { "none" }
            );
            if let Some(note) = certificate.note {
                let _ = writeln!(
                    out,
                    "certificate={} note={}",
                    single_line(&certificate.field),
                    note
                );
            }
        }
    }

    let limits = config.http_limits();
    let _ = writeln!(
        out,
        "max_connections={} header_read_timeout_seconds={} body_read_timeout_seconds={} write_progress_timeout_seconds={} max_body_memory_bytes={} http1_max_buffer_size_bytes={}",
        limits.max_connections(),
        limits.header_read_timeout().as_secs(),
        limits.body_read_timeout().as_secs(),
        limits.write_progress_timeout().as_secs(),
        limits.max_body_memory(),
        limits.http1_max_buffer_size()
    );

    if let Some(name) = config.control_name() {
        let _ = writeln!(out, "control={}", single_line(name));
    }
    if let Some(admin) = config.admin() {
        let _ = writeln!(out, "admin=http://{}", admin.listen());
    }
    if let Some(access_log) = config.access_log() {
        let _ = writeln!(
            out,
            "access_log={} include_query={} queue_capacity={}",
            single_line(&access_log.target_description()),
            access_log.include_query(),
            access_log.queue_capacity()
        );
    }
    if let Some(log) = config.log() {
        let _ = writeln!(
            out,
            "log={} level={} format={} rotate_bytes={} keep={}",
            log.path().map_or_else(
                || "stderr".to_owned(),
                |path| single_line(&path.display().to_string())
            ),
            log.level().name(),
            log.format().name(),
            log.rotate_bytes().unwrap_or(0),
            log.keep()
        );
    }
    if let Some(request_id) = config.request_id() {
        let _ = writeln!(
            out,
            "request_id={} trust_incoming={} response_header={}",
            request_id.header(),
            request_id.trust_incoming(),
            request_id.response_header()
        );
        if let Some(warning) = request_id.warning() {
            let _ = writeln!(out, "warning=request_id {warning}");
        }
    }

    for pool in config.php_workers() {
        let _ = writeln!(
            out,
            "php_pool={} workers={} queue_capacity={} request_timeout_seconds={}",
            single_line(pool.label()),
            pool.snapshot().target_workers,
            pool.queue_capacity(),
            pool.request_timeout().as_secs()
        );
    }
    for (pool, sizing) in config.php_sizing() {
        // A memory_limit left to PHP is named as such, not by its value.
        let php = php.get(pool.label());
        let _ = writeln!(
            out,
            "php_sizing={} workers_setting={} workers_from={} auto_would_be={} memory_limit={} memory_limit_from={}",
            single_line(pool.label()),
            sizing.setting,
            sizing.workers_origin.name(),
            sizing.auto_workers,
            sizing
                .memory_limit
                .as_ref()
                .map_or("php", |limit| limit.as_str()),
            sizing.memory_origin.name()
        );
        for warning in sizing.warnings(php) {
            let _ = writeln!(out, "warning={} {warning}", single_line(pool.label()));
        }
        let opcache = php.and_then(|php| php.opcache.as_ref());
        let _ = writeln!(
            out,
            "php_opcache={} opcache_setting={} opcache_from={} {}",
            single_line(pool.label()),
            sizing.opcache.map_or("php", |setting| setting.name()),
            sizing.opcache_origin.name(),
            opcache.map_or_else(
                || "php=unknown opcache=unknown jit=unknown".to_owned(),
                |opcache| opcache.fields()
            )
        );
        for warning in opcache.into_iter().flat_map(|opcache| {
            opcache
                .security_warning()
                .into_iter()
                .chain(opcache.warning(sizing.opcache, pool.shares_opcache()))
        }) {
            let _ = writeln!(
                out,
                "warning={} {}",
                single_line(pool.label()),
                single_line(&warning)
            );
        }
    }
    for upstream in config.upstreams() {
        let _ = writeln!(
            out,
            "proxy_upstream={} address={}{}",
            single_line(upstream.label()),
            upstream.address(),
            upstream.health().map_or_else(String::new, |health| format!(
                " health_check={} interval_seconds={} timeout_seconds={} fails={} passes={}",
                single_line(&health.path),
                health.interval.as_secs(),
                health.timeout.as_secs(),
                health.fails,
                health.passes
            ))
        );
    }
    for backend in config.fastcgi_backends() {
        let servers = backend
            .servers()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let _ = writeln!(
            out,
            "fastcgi={} servers={}",
            single_line(backend.label()),
            servers
        );
    }

    if let Some(redirect) = config.router().cleartext_redirect() {
        let _ = writeln!(out, "redirect_cleartext={}", redirect.description());
    }
    for (label, target) in config.redirects() {
        let _ = writeln!(out, "redirect={} {}", single_line(label), target);
    }

    // What validation did not do. Stating it is the difference between a
    // report an operator can rely on and one that invites a wrong conclusion.
    out.push_str("not_checked=listener_bind,log_write,worker_startup,backend_reachability\n");
    out
}

/// Keeps a configured name on its own line, as the control protocol does.
fn single_line(value: &str) -> String {
    value.replace(['\r', '\n'], " ")
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::config;

    fn compiled(source: &str) -> RuntimeConfig {
        config::compile_str(source, Path::new(".")).expect("the test source should compile")
    }

    fn report_without_php(config: &RuntimeConfig) -> String {
        report(config, &BTreeMap::new())
    }

    const HOSTS: &str = "\n\n[[hosts]]\nname = \"localhost\"\nlocations = [{ path = \"/\", handler = \"not_found\" }]\n";

    #[test]
    fn a_minimal_configuration_reports_its_listener_and_limits() {
        let report = report_without_php(&compiled(&format!(
            "[server]\nlisten = \"127.0.0.1:8080\"{HOSTS}"
        )));
        assert!(report.starts_with("configuration=ok\n"), "{report}");
        assert!(
            report.contains("listener=http://127.0.0.1:8080\n"),
            "{report}"
        );
        assert!(report.contains("max_connections=1024"), "{report}");
        assert!(
            report.contains("header_read_timeout_seconds=30"),
            "{report}"
        );
        // Absent sections say nothing rather than saying "none".
        assert!(!report.contains("control="), "{report}");
        assert!(!report.contains("admin="), "{report}");
        assert!(!report.contains("access_log="), "{report}");
        assert!(!report.contains("php_pool="), "{report}");
    }

    #[test]
    fn the_report_names_what_validation_did_not_check() {
        // A report that looked complete would invite the conclusion that a
        // validated configuration is a working deployment.
        let report = report_without_php(&compiled(&format!(
            "[server]\nlisten = \"127.0.0.1:8080\"{HOSTS}"
        )));
        let last = report.lines().last().unwrap();
        assert_eq!(
            last,
            "not_checked=listener_bind,log_write,worker_startup,backend_reachability"
        );
    }

    #[test]
    fn configured_surfaces_each_appear_once_with_their_settings() {
        let report = report_without_php(&compiled(&format!(
            "[server]\nlisten = \"127.0.0.1:8080\"\n\n[server.admin]\nlisten = \"127.0.0.1:9090\"\n\n\
             [server.access_log]\npath = \"logs/access.jsonl\"\ninclude_query = true\nqueue_capacity = 32{HOSTS}"
        )));
        assert!(report.contains("admin=http://127.0.0.1:9090\n"), "{report}");
        assert_eq!(report.matches("admin=").count(), 1, "{report}");
        assert!(
            report.contains("include_query=true queue_capacity=32"),
            "{report}"
        );
        assert!(report.contains("access_log="), "{report}");
    }

    #[test]
    fn the_server_log_and_request_ids_are_reported() {
        let report = report_without_php(&compiled(&format!(
            "[server]\nlisten = \"127.0.0.1:8080\"\n\n[server.log]\nlevel = \"warn\"\nformat = \"json\"\n\n\
             [server.request_id]\ntrust_incoming = true{HOSTS}"
        )));
        assert!(
            report.contains("log=stderr level=warn format=json rotate_bytes=0 keep=4\n"),
            "{report}"
        );
        assert!(
            report.contains("request_id=x-request-id trust_incoming=true response_header=true\n"),
            "{report}"
        );
    }

    #[test]
    fn a_costly_request_id_header_is_a_warning() {
        let report = |header: &str| {
            report_without_php(&compiled(&format!(
                "[server]\nlisten = \"127.0.0.1:8080\"\n\n[server.request_id]\nheader = \"{header}\"{HOSTS}"
            )))
        };
        let warned = report("X_Request_Id");
        assert!(warned.contains("request_id=x_request_id "), "{warned}");
        assert!(
            warned.contains("\nwarning=request_id header x_request_id "),
            "{warned}"
        );
        assert!(!report("X-Request-Id").contains("warning="));
    }

    #[test]
    fn a_proxy_upstream_reports_the_address_it_resolved_to() {
        let report = report_without_php(&compiled(
            "[server]\nlisten = \"127.0.0.1:8080\"\n\n[[hosts]]\nname = \"localhost\"\n\n\
             [[hosts.locations]]\npath = \"/\"\nhandler = \"proxy\"\n\n\
             [hosts.locations.proxy]\nupstream = \"http://127.0.0.1:3000\"\n",
        ));
        // The address was resolved once at compile time, so this is the
        // address the running server would use, not the name in the file.
        assert!(
            report.contains("proxy_upstream=localhost/ address=127.0.0.1:3000"),
            "{report}"
        );
    }

    #[test]
    fn a_configured_name_cannot_add_a_line_to_the_report() {
        assert_eq!(single_line("a\nb\rc"), "a b c");
    }
}
