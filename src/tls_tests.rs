use std::net::TcpListener;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use rustls::NamedGroup;
use rustls::crypto::aws_lc_rs::{self as provider, kx_group};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;

/// Always the same key. The "certificate" is not one: the key exchange is settled in the
/// ServerHello, before the client looks at the certificate, so the client failing on it later
/// does not change what was negotiated.
#[derive(Debug)]
struct OneKey(Arc<CertifiedKey>);

impl ResolvesServerCert for OneKey {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.0.clone())
    }
}

fn throwaway_key() -> Arc<CertifiedKey> {
    use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};
    let rng = aws_lc_rs::rand::SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8.as_ref().to_vec()));
    let key = provider::sign::any_ecdsa_type(&der).unwrap();
    let cert = CertificateDer::from(b"not a certificate".to_vec());
    Arc::new(CertifiedKey::new(vec![cert], key))
}

/// A one-connection TLS 1.3 server on 127.0.0.1 that offers only X25519MLKEM768. Its thread
/// returns the group it negotiated, or None when the handshake found no common group.
fn post_quantum_only_server() -> (u16, JoinHandle<Option<NamedGroup>>) {
    let mut p = provider::default_provider();
    p.kx_groups = vec![kx_group::X25519MLKEM768];
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(p))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(OneKey(throwaway_key())));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().ok()?;
        sock.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
        let mut conn = rustls::ServerConnection::new(Arc::new(config)).ok()?;
        loop {
            if conn.read_tls(&mut sock).ok()? == 0 {
                return None;
            }
            conn.process_new_packets().ok()?;
            while conn.wants_write() {
                conn.write_tls(&mut sock).ok()?;
            }
            if let Some(g) = conn.negotiated_key_exchange_group() {
                return Some(g.name());
            }
        }
    });
    (port, server)
}

/// re's HTTPS clients (reqwest on the process provider, as built in openai, llmster, copilot
/// and the worker host) negotiate the post-quantum hybrid with a server that offers only it.
#[tokio::test]
async fn https_clients_negotiate_x25519mlkem768() {
    super::install_provider();
    let (port, server) = post_quantum_only_server();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    // The request itself fails on the fake certificate; the group is already chosen by then.
    let _ = client
        .get(format!("https://127.0.0.1:{port}/"))
        .send()
        .await;
    let group = tokio::task::spawn_blocking(move || server.join().unwrap())
        .await
        .unwrap();
    assert_eq!(group, Some(NamedGroup::X25519MLKEM768));
}

/// The control: a client that offers only classical groups gets no handshake from that server,
/// so the test above cannot pass on a classical fallback.
#[test]
fn a_classical_only_client_gets_no_handshake() {
    use std::io::Write;
    let (port, server) = post_quantum_only_server();
    let mut p = provider::default_provider();
    p.kx_groups = vec![kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1];
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(p))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
    let name = "localhost".try_into().unwrap();
    let conn = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
    let sock = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut tls = rustls::StreamOwned::new(conn, sock);
    assert!(tls.write_all(b"GET / HTTP/1.1\r\n\r\n").is_err());
    assert_eq!(server.join().unwrap(), None);
}

/// ring is not built into re: the TLS stack has one provider, aws-lc-rs. The control lookup of
/// aws-lc-rs must find it, so an empty answer for ring is not a failed command.
#[test]
fn ring_is_not_in_the_build() {
    let tree = |krate: &str| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let out = std::process::Command::new(cargo)
            .args(["tree", "--locked", "--target", "all", "-e", "normal,build"])
            .args(["--prefix", "none", "-i", krate])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "cargo tree -i {krate}: {stderr}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert!(
        tree("aws-lc-rs").contains("rustls"),
        "control lookup found nothing"
    );
    let ring = tree("ring");
    assert!(ring.trim().is_empty(), "ring is in the build:\n{ring}");
}
