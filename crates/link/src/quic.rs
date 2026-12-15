//! quinn endpoints over a session's (already hole-punched) UDP socket, with TLS
//! peer authentication by certificate fingerprint only (no CA, no names).
//!
//! Stream contract: the viewer marks the connection it picked by opening the first
//! *unidirectional* stream and sending [`CHOSEN`]; `link` consumes it on the host.
//! Bidirectional stream 0 is left untouched for the session's control stream.
use pairing::{fingerprint_of, Identity};
use quinn::congestion::BbrConfig;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{Connection, Endpoint, EndpointConfig, IdleTimeout, TokioRuntime, TransportConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    verify_tls12_signature, verify_tls13_signature, CryptoProvider, WebPkiSupportedAlgorithms,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, SignatureScheme};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::task::JoinSet;

/// Session protocol 1 (phase 1/2 peers).
pub const ALPN_V1: &[u8] = b"rmt/1";
/// Session protocol 2: adds `HostCaps` / `SecureAttention`.
pub const ALPN_V2: &[u8] = b"rmt/2";
/// What a viewer offers, in order of preference.
pub const ALPN_OFFERED: &[&[u8]] = &[ALPN_V2, ALPN_V1];
/// What a host accepts (rustls picks the first of these the client offers).
pub const ALPN_ACCEPTED: &[&[u8]] = &[ALPN_V2, ALPN_V1];
/// Payload of the viewer's "this is the connection I use" unidirectional stream.
pub const CHOSEN: &[u8] = b"RMT-CHOSEN";
const SERVER_NAME: &str = "rmt.local";
const KEEP_ALIVE: Duration = Duration::from_secs(2);
const IDLE_TIMEOUT: Duration = Duration::from_secs(10);
/// Datagram send and receive buffer size of every link connection (bytes).
pub const DATAGRAM_BUFFER: usize = 4 * 1024 * 1024;

type TlsResult<T> = Result<T, rustls::Error>;

fn provider() -> Arc<CryptoProvider> {
    #[allow(deprecated)] // ring only: aws-lc-rs cannot build here; post-quantum KX not needed
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Accepts exactly one end-entity certificate: the one whose SHA-256 is `expected`.
/// Handshake signatures are still verified, proving the peer holds the key.
#[derive(Debug)]
struct PinnedVerifier {
    expected: [u8; 32],
    algs: WebPkiSupportedAlgorithms,
}

impl PinnedVerifier {
    fn new(expected: [u8; 32]) -> Arc<Self> {
        Arc::new(PinnedVerifier {
            expected,
            algs: provider().signature_verification_algorithms,
        })
    }

    fn check(&self, end_entity: &CertificateDer<'_>) -> TlsResult<()> {
        if fingerprint_of(end_entity.as_ref()) == self.expected {
            Ok(())
        } else {
            Err(rustls::Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ))
        }
    }
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> TlsResult<ServerCertVerified> {
        self.check(end_entity)
            .map(|_| ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> TlsResult<HandshakeSignatureValid> {
        verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> TlsResult<HandshakeSignatureValid> {
        verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

impl ClientCertVerifier for PinnedVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> TlsResult<ClientCertVerified> {
        self.check(end_entity)
            .map(|_| ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> TlsResult<HandshakeSignatureValid> {
        verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> TlsResult<HandshakeSignatureValid> {
        verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

fn cert_and_key(me: &Identity) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
    (
        vec![CertificateDer::from(me.cert_der.clone())],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(me.key_der.clone())),
    )
}

/// Datagrams on, keep-alive 2 s, idle timeout 10 s, BBR.
fn transport() -> Arc<TransportConfig> {
    let mut t = TransportConfig::default();
    t.max_idle_timeout(Some(IdleTimeout::try_from(IDLE_TIMEOUT).expect("10s fits")))
        .keep_alive_interval(Some(KEEP_ALIVE))
        .datagram_receive_buffer_size(Some(DATAGRAM_BUFFER))
        .datagram_send_buffer_size(DATAGRAM_BUFFER)
        .congestion_controller_factory(Arc::new(BbrConfig::default()))
        // Control stream + a few side streams (files, clipboard); bounds what a
        // peer can make the other side track.
        .max_concurrent_bidi_streams(16u32.into());
    Arc::new(t)
}

/// Client side (viewer): presents `me`'s certificate, accepts only `server_fp`,
/// offers [`ALPN_OFFERED`].
pub fn client_config(me: &Identity, server_fp: [u8; 32]) -> Result<quinn::ClientConfig, String> {
    client_config_offering(me, server_fp, ALPN_OFFERED)
}

/// [`client_config`] offering `alpn` instead (tests stand in for older viewers).
#[doc(hidden)]
pub fn client_config_offering(
    me: &Identity,
    server_fp: [u8; 32],
    alpn: &[&[u8]],
) -> Result<quinn::ClientConfig, String> {
    let (certs, key) = cert_and_key(me);
    let mut tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(PinnedVerifier::new(server_fp))
        .with_client_auth_cert(certs, key)
        .map_err(|e| e.to_string())?;
    tls.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    let crypto = QuicClientConfig::try_from(tls).map_err(|e| e.to_string())?;
    let mut cfg = quinn::ClientConfig::new(Arc::new(crypto));
    cfg.transport_config(transport());
    Ok(cfg)
}

/// Server side (host): presents `me`'s certificate, requires a client certificate
/// whose fingerprint is `client_fp`.
pub fn server_config(me: &Identity, client_fp: [u8; 32]) -> Result<quinn::ServerConfig, String> {
    let (certs, key) = cert_and_key(me);
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .with_client_cert_verifier(PinnedVerifier::new(client_fp))
        .with_single_cert(certs, key)
        .map_err(|e| e.to_string())?;
    tls.alpn_protocols = ALPN_ACCEPTED.iter().map(|p| p.to_vec()).collect();
    let crypto = QuicServerConfig::try_from(tls).map_err(|e| e.to_string())?;
    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    cfg.transport_config(transport());
    Ok(cfg)
}

/// The ALPN protocol the handshake settled on (`None` before it completes).
pub fn negotiated_alpn(conn: &Connection) -> Option<Vec<u8>> {
    conn.handshake_data()?
        .downcast::<quinn::crypto::rustls::HandshakeData>()
        .ok()?
        .protocol
}

/// Session protocol version for a negotiated ALPN: 2 for [`ALPN_V2`], else 1.
pub fn protocol_version(alpn: Option<&[u8]>) -> u32 {
    match alpn {
        Some(p) if p == ALPN_V2 => 2,
        _ => 1,
    }
}

fn endpoint(sock: UdpSocket, server: Option<quinn::ServerConfig>) -> Result<Endpoint, String> {
    let std_sock = sock.into_std().map_err(|e| e.to_string())?;
    Endpoint::new(
        EndpointConfig::default(),
        server,
        std_sock,
        Arc::new(TokioRuntime),
    )
    .map_err(|e| e.to_string())
}

pub fn server_endpoint(sock: UdpSocket, cfg: quinn::ServerConfig) -> Result<Endpoint, String> {
    endpoint(sock, Some(cfg))
}

pub fn client_endpoint(sock: UdpSocket, cfg: quinn::ClientConfig) -> Result<Endpoint, String> {
    let mut ep = endpoint(sock, None)?;
    ep.set_default_client_config(cfg);
    Ok(ep)
}

/// Dials every target at once; the first completed handshake wins and is marked
/// with the [`CHOSEN`] stream. The losers are dropped (closed). `None` if nothing
/// connects within `timeout`.
pub async fn connect_any(
    ep: &Endpoint,
    targets: &[SocketAddr],
    timeout: Duration,
) -> Option<Connection> {
    let mut set = JoinSet::new();
    for t in targets {
        if let Ok(connecting) = ep.connect(*t, SERVER_NAME) {
            set.spawn(connecting);
        }
    }
    let first = async {
        while let Some(r) = set.join_next().await {
            if let Ok(Ok(conn)) = r {
                return Some(conn);
            }
        }
        None
    };
    let conn = tokio::time::timeout(timeout, first).await.ok().flatten()?;
    drop(set); // abort / close the losers
    let mut s = conn.open_uni().await.ok()?;
    s.write_all(CHOSEN).await.ok()?;
    s.finish().ok()?;
    Some(conn)
}

/// Accepts incoming connections until one carries the viewer's [`CHOSEN`] stream.
pub async fn accept_chosen(ep: &Endpoint, timeout: Duration) -> Option<Connection> {
    let mut set: JoinSet<Option<Connection>> = JoinSet::new();
    let wait = async {
        loop {
            tokio::select! {
                inc = ep.accept() => {
                    let inc = inc?;
                    set.spawn(async move {
                        let conn = inc.await.ok()?;
                        let mut r = conn.accept_uni().await.ok()?;
                        let marker = r.read_to_end(CHOSEN.len()).await.ok()?;
                        (marker == CHOSEN).then_some(conn)
                    });
                }
                Some(r) = set.join_next(), if !set.is_empty() => {
                    if let Ok(Some(conn)) = r {
                        return Some(conn);
                    }
                }
            }
        }
    };
    tokio::time::timeout(timeout, wait).await.ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn try_pair(
        server_expects: [u8; 32],
        client_expects: [u8; 32],
        a: &Identity,
        b: &Identity,
    ) -> bool {
        let ssock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let saddr = ssock.local_addr().unwrap();
        let server = server_endpoint(ssock, server_config(a, server_expects).unwrap()).unwrap();
        let csock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = client_endpoint(csock, client_config(b, client_expects).unwrap()).unwrap();
        let t = Duration::from_secs(2);
        let targets = [saddr];
        let (c, s) = tokio::join!(connect_any(&client, &targets, t), accept_chosen(&server, t));
        c.is_some() && s.is_some()
    }

    #[tokio::test]
    async fn pinned_fingerprints_decide_the_handshake() {
        let host = Identity::create("h");
        let viewer = Identity::create("v");
        let stranger = Identity::create("x");
        assert!(try_pair(viewer.fingerprint(), host.fingerprint(), &host, &viewer).await);
        // Host expects someone else as client.
        assert!(!try_pair(stranger.fingerprint(), host.fingerprint(), &host, &viewer).await);
        // Viewer expects a different host.
        assert!(!try_pair(viewer.fingerprint(), stranger.fingerprint(), &host, &viewer).await);
    }

    /// Connects a host accepting [`ALPN_ACCEPTED`] with a client offering `offer`;
    /// returns what each side sees as negotiated.
    async fn negotiate(offer: &[&[u8]]) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
        let host = Identity::create("h");
        let viewer = Identity::create("v");
        let ssock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let saddr = ssock.local_addr().unwrap();
        let server =
            server_endpoint(ssock, server_config(&host, viewer.fingerprint()).unwrap()).unwrap();
        let csock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let ccfg = client_config_offering(&viewer, host.fingerprint(), offer).unwrap();
        let client = client_endpoint(csock, ccfg).unwrap();
        let t = Duration::from_secs(2);
        let targets = [saddr];
        let (c, s) = tokio::join!(connect_any(&client, &targets, t), accept_chosen(&server, t));
        (negotiated_alpn(&c.unwrap()), negotiated_alpn(&s.unwrap()))
    }

    #[test]
    fn alpn_lists_prefer_v2_and_keep_v1() {
        assert_eq!(ALPN_V1, b"rmt/1");
        assert_eq!(ALPN_V2, b"rmt/2");
        assert_eq!(ALPN_OFFERED, &[ALPN_V2, ALPN_V1]);
        assert_eq!(ALPN_ACCEPTED, &[ALPN_V2, ALPN_V1]);
        assert_eq!(protocol_version(Some(b"rmt/2")), 2);
        assert_eq!(protocol_version(Some(b"rmt/1")), 1);
        assert_eq!(protocol_version(None), 1);
    }

    #[tokio::test]
    async fn new_peers_negotiate_v2_old_viewers_v1() {
        let v2 = Some(ALPN_V2.to_vec());
        let v1 = Some(ALPN_V1.to_vec());
        assert_eq!(negotiate(ALPN_OFFERED).await, (v2.clone(), v2));
        assert_eq!(negotiate(&[ALPN_V1]).await, (v1.clone(), v1));
    }

    #[tokio::test]
    async fn connect_any_gives_up_on_silent_targets() {
        let me = Identity::create("v");
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap(); // never answers
        let client = client_endpoint(
            UdpSocket::bind("127.0.0.1:0").await.unwrap(),
            client_config(&me, [0; 32]).unwrap(),
        )
        .unwrap();
        let start = std::time::Instant::now();
        let r = connect_any(
            &client,
            &[silent.local_addr().unwrap()],
            Duration::from_millis(500),
        )
        .await;
        assert!(r.is_none());
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
