//! `[server.tls]` options: minimum version, resumption, client certificates
//! and OCSP stapling, each over a real rustls handshake.

use std::{path::Path, sync::Arc, time::Duration};

use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio_rustls::{
    TlsConnector,
    rustls::{
        self, ClientConfig, HandshakeKind, RootCertStore,
        pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
    },
};

use super::{
    MinVersion, TlsListener, TlsOptions, TlsSource,
    test_support::{Pki, ocsp_recording_client, source},
};

fn compile(pki: &Pki, options: TlsOptions, ocsp: Option<&Path>) -> TlsListener {
    let leaf = pki.leaf("site", &["localhost"]);
    let mut certificate = source(&leaf, &["localhost"], true);
    certificate.ocsp = ocsp.map(Path::to_path_buf);
    TlsListener::compile(TlsSource {
        listen: "127.0.0.1:0".parse().expect("address"),
        handshake_timeout: Duration::from_secs(5),
        http2: false,
        http3: false,
        options,
        certificates: vec![certificate],
    })
    .expect("compile TLS listener")
}

/// Runs one handshake over an in-memory pipe. On success the server sends one
/// byte and the client reads it, so a TLS 1.3 session ticket that precedes it
/// has been processed. Returns how the client's handshake went.
async fn handshake(listener: &TlsListener, connector: &TlsConnector) -> Option<HandshakeKind> {
    let (client_io, server_io): (DuplexStream, DuplexStream) = tokio::io::duplex(64 * 1024);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let server = async {
        let (mut stream, _scope) = listener.handshake(server_io, deadline).await?;
        stream.write_all(b"x").await.ok()?;
        stream.flush().await.ok()?;
        // Keep the server side open until the client has read the byte.
        let mut end = [0_u8; 1];
        let _ = stream.read(&mut end).await;
        Some(())
    };
    let client = async {
        let name = ServerName::try_from("localhost").expect("name");
        let mut stream = connector.connect(name, client_io).await.ok()?;
        let mut byte = [0_u8; 1];
        stream.read_exact(&mut byte).await.ok()?;
        let kind = stream.get_ref().1.handshake_kind();
        stream.shutdown().await.ok()?;
        kind
    };
    let (_, kind) = tokio::join!(server, client);
    kind
}

fn client(pki: &Pki, versions: &[&'static rustls::SupportedProtocolVersion]) -> TlsConnector {
    client_with_identity(pki, versions, None)
}

fn client_with_identity(
    pki: &Pki,
    versions: &[&'static rustls::SupportedProtocolVersion],
    identity: Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)>,
) -> TlsConnector {
    let mut roots = RootCertStore::empty();
    roots.add(pki.ca_der()).expect("trust test CA");
    let builder = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(versions)
    .expect("client versions")
    .with_root_certificates(roots);
    let config = match identity {
        None => builder.with_no_client_auth(),
        Some((chain, key)) => builder
            .with_client_auth_cert(chain, key)
            .expect("client identity"),
    };
    TlsConnector::from(Arc::new(config))
}

const BOTH: &[&rustls::SupportedProtocolVersion] =
    &[&rustls::version::TLS13, &rustls::version::TLS12];
const TLS12: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS12];
const TLS13: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS13];

#[tokio::test]
async fn min_version_1_3_refuses_a_tls_1_2_client() {
    let pki = Pki::new("min-version");
    let listener = compile(
        &pki,
        TlsOptions {
            min_version: MinVersion::Tls13,
            ..TlsOptions::default()
        },
        None,
    );
    assert_eq!(handshake(&listener, &client(&pki, TLS12)).await, None);
    assert_eq!(
        handshake(&listener, &client(&pki, TLS13)).await,
        Some(HandshakeKind::Full)
    );
    // The default still accepts TLS 1.2.
    let default = compile(&pki, TlsOptions::default(), None);
    assert_eq!(
        handshake(&default, &client(&pki, TLS12)).await,
        Some(HandshakeKind::Full)
    );
}

#[tokio::test]
async fn a_returning_client_resumes_from_the_session_cache() {
    let pki = Pki::new("resume-cache");
    let listener = compile(&pki, TlsOptions::default(), None);
    for versions in [TLS13, TLS12] {
        let connector = client(&pki, versions);
        assert_eq!(
            handshake(&listener, &connector).await,
            Some(HandshakeKind::Full)
        );
        assert_eq!(
            handshake(&listener, &connector).await,
            Some(HandshakeKind::Resumed),
            "{versions:?}"
        );
    }
}

#[tokio::test]
async fn without_cache_or_tickets_every_handshake_is_full() {
    let pki = Pki::new("resume-off");
    let listener = compile(
        &pki,
        TlsOptions {
            session_cache: 0,
            ..TlsOptions::default()
        },
        None,
    );
    for versions in [TLS13, TLS12] {
        let connector = client(&pki, versions);
        for _ in 0..2 {
            assert_eq!(
                handshake(&listener, &connector).await,
                Some(HandshakeKind::Full),
                "{versions:?}"
            );
        }
    }
}

#[tokio::test]
async fn session_tickets_resume_without_a_cache() {
    let pki = Pki::new("resume-tickets");
    let listener = compile(
        &pki,
        TlsOptions {
            session_cache: 0,
            session_tickets: true,
            ..TlsOptions::default()
        },
        None,
    );
    for versions in [TLS13, TLS12] {
        let connector = client(&pki, versions);
        assert_eq!(
            handshake(&listener, &connector).await,
            Some(HandshakeKind::Full)
        );
        assert_eq!(
            handshake(&listener, &connector).await,
            Some(HandshakeKind::Resumed),
            "{versions:?}"
        );
    }
}

#[tokio::test]
async fn resumption_survives_a_certificate_reload() {
    let pki = Pki::new("resume-reload");
    let listener = compile(&pki, TlsOptions::default(), None);
    let connector = client(&pki, TLS13);
    assert_eq!(
        handshake(&listener, &connector).await,
        Some(HandshakeKind::Full)
    );
    listener.reload_certificates().await.expect("reload");
    assert_eq!(
        handshake(&listener, &connector).await,
        Some(HandshakeKind::Resumed)
    );
}

/// A separate CA for client certificates, and one client identity it issued.
fn client_ca(
    dir: &Path,
) -> (
    std::path::PathBuf,
    Vec<CertificateDer<'static>>,
    PrivateKeyDer<'static>,
) {
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("client CA params");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let issuer =
        CertifiedIssuer::self_signed(params, KeyPair::generate().expect("key")).expect("client CA");
    let ca_path = dir.join("clients-ca.pem");
    std::fs::write(&ca_path, issuer.pem()).expect("write client CA");
    let key = KeyPair::generate().expect("client key");
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("client params");
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    let certificate = params.signed_by(&key, &issuer).expect("sign client");
    let key = PrivateKeyDer::from_pem_slice(key.serialize_pem().as_bytes()).expect("client key");
    (ca_path, vec![certificate.der().clone()], key)
}

#[tokio::test]
async fn client_auth_requires_a_certificate_from_the_configured_ca() {
    let pki = Pki::new("client-auth");
    let (ca, chain, key) = client_ca(&pki.dir);
    let listener = compile(
        &pki,
        TlsOptions {
            client_ca: Some(ca),
            ..TlsOptions::default()
        },
        None,
    );
    for versions in [TLS13, TLS12] {
        assert_eq!(
            handshake(&listener, &client(&pki, versions)).await,
            None,
            "no client certificate, {versions:?}"
        );
        assert_eq!(
            handshake(
                &listener,
                &client_with_identity(&pki, versions, Some((chain.clone(), key.clone_key())))
            )
            .await,
            Some(HandshakeKind::Full),
            "{versions:?}"
        );
    }
    // A certificate from another CA (here: the server's own PKI) is refused.
    let other = Pki::new("client-auth-other");
    let leaf = other.leaf("intruder", &["intruder.test"]);
    let chain = CertificateDer::pem_file_iter(&leaf.cert)
        .expect("read")
        .collect::<Result<Vec<_>, _>>()
        .expect("chain");
    let key = PrivateKeyDer::from_pem_file(&leaf.key).expect("key");
    assert_eq!(
        handshake(
            &listener,
            &client_with_identity(&pki, BOTH, Some((chain, key)))
        )
        .await,
        None
    );
}

#[test]
fn client_auth_reports_an_unusable_ca_file() {
    let pki = Pki::new("client-auth-bad");
    let empty = pki.dir.join("empty.pem");
    std::fs::write(&empty, "not a certificate\n").expect("write");
    let leaf = pki.leaf("site", &["localhost"]);
    let error = TlsListener::compile(TlsSource {
        listen: "127.0.0.1:0".parse().expect("address"),
        handshake_timeout: Duration::from_secs(5),
        http2: false,
        http3: false,
        options: TlsOptions {
            client_ca: Some(empty),
            ..TlsOptions::default()
        },
        certificates: vec![source(&leaf, &["localhost"], true)],
    })
    .expect_err("an empty CA file is refused");
    assert!(error.contains("server.tls.client_auth.ca"), "{error}");
    assert!(error.contains("no CERTIFICATE block"), "{error}");
}

#[tokio::test]
async fn an_ocsp_response_is_stapled_and_reread_on_reload() {
    let pki = Pki::new("ocsp");
    let path = pki.dir.join("site.ocsp");
    // Only the outer DER shape is checked by the server; a client verifies
    // the content. This is a SEQUENCE holding responseStatus = successful.
    let first = vec![0x30, 0x03, 0x0a, 0x01, 0x00];
    std::fs::write(&path, &first).expect("write OCSP");
    let listener = compile(&pki, TlsOptions::default(), Some(&path));
    assert!(listener.certificates()[0].ocsp);
    let (connector, seen) = ocsp_recording_client();
    assert!(handshake(&listener, &connector).await.is_some());
    assert_eq!(
        seen.lock().expect("OCSP").as_deref(),
        Some(first.as_slice())
    );

    let second = vec![0x30, 0x03, 0x0a, 0x01, 0x01];
    std::fs::write(&path, &second).expect("rewrite OCSP");
    listener.reload_certificates().await.expect("reload");
    let (connector, seen) = ocsp_recording_client();
    assert!(handshake(&listener, &connector).await.is_some());
    assert_eq!(
        seen.lock().expect("OCSP").as_deref(),
        Some(second.as_slice())
    );

    // Without the option nothing is stapled.
    let plain = compile(&pki, TlsOptions::default(), None);
    let (connector, seen) = ocsp_recording_client();
    assert!(handshake(&plain, &connector).await.is_some());
    assert_eq!(seen.lock().expect("OCSP").as_deref(), Some(&[][..]));
}

#[test]
fn a_pem_file_is_not_accepted_as_an_ocsp_response() {
    let pki = Pki::new("ocsp-pem");
    let path = pki.dir.join("site.ocsp");
    std::fs::write(&path, "-----BEGIN OCSP RESPONSE-----\n").expect("write");
    let leaf = pki.leaf("site", &["localhost"]);
    let mut certificate = source(&leaf, &["localhost"], true);
    certificate.ocsp = Some(path);
    let error = TlsListener::compile(TlsSource {
        listen: "127.0.0.1:0".parse().expect("address"),
        handshake_timeout: Duration::from_secs(5),
        http2: false,
        http3: false,
        options: TlsOptions::default(),
        certificates: vec![certificate],
    })
    .expect_err("PEM is refused");
    assert!(error.contains(".ocsp"), "{error}");
    assert!(error.contains("not a DER OCSP response"), "{error}");
}

#[tokio::test]
async fn a_client_auth_reload_drops_sessions_so_a_removed_ca_cannot_resume() {
    let pki = Pki::new("client-auth-reload");
    let (ca, chain, key) = client_ca(&pki.dir);
    let listener = compile(
        &pki,
        TlsOptions {
            client_ca: Some(ca.clone()),
            ..TlsOptions::default()
        },
        None,
    );
    for versions in [TLS13, TLS12] {
        let connector =
            client_with_identity(&pki, versions, Some((chain.clone(), key.clone_key())));
        assert_eq!(
            handshake(&listener, &connector).await,
            Some(HandshakeKind::Full)
        );
        assert_eq!(
            handshake(&listener, &connector).await,
            Some(HandshakeKind::Resumed),
            "{versions:?}"
        );
        // The same bundle again: sessions are still dropped, so the client
        // proves its certificate once more.
        listener.reload_certificates().await.expect("reload");
        assert_eq!(
            handshake(&listener, &connector).await,
            Some(HandshakeKind::Full),
            "{versions:?}"
        );
    }

    // Replace the bundle with another CA: the old client holds a session but
    // is refused, because there is nothing left to resume from.
    let connector = client_with_identity(&pki, TLS13, Some((chain, key)));
    assert_eq!(
        handshake(&listener, &connector).await,
        Some(HandshakeKind::Full)
    );
    assert_eq!(
        handshake(&listener, &connector).await,
        Some(HandshakeKind::Resumed)
    );
    let other = Pki::new("client-auth-reload-other");
    let (other_ca, _, _) = client_ca(&other.dir);
    std::fs::copy(&other_ca, &ca).expect("replace client CA bundle");
    listener.reload_certificates().await.expect("reload");
    assert_eq!(handshake(&listener, &connector).await, None);
}

#[test]
fn an_oversized_file_is_not_accepted_as_an_ocsp_response() {
    let pki = Pki::new("ocsp-large");
    let path = pki.dir.join("site.ocsp");
    let mut der = vec![0x30, 0x82, 0xa0, 0x00];
    der.resize(40 * 1024, 0);
    std::fs::write(&path, der).expect("write");
    let leaf = pki.leaf("site", &["localhost"]);
    let mut certificate = source(&leaf, &["localhost"], true);
    certificate.ocsp = Some(path);
    let error = TlsListener::compile(TlsSource {
        listen: "127.0.0.1:0".parse().expect("address"),
        handshake_timeout: Duration::from_secs(5),
        http2: false,
        http3: false,
        options: TlsOptions::default(),
        certificates: vec![certificate],
    })
    .expect_err("oversized response is refused");
    assert!(error.contains("40960 bytes"), "{error}");
}
