//! TLS for `chronos serve`, over HTTP and the Postgres protocol: a certificate chain and its
//! private key, in PEM files (`--tls-cert` and `--tls-key`, or CHRONOS_TLS_CERT and CHRONOS_TLS_KEY).
//!
//! Client certificates (`--tls-client-ca ca.pem`, `--tls-client-cert off|optional|require`): a client's certificate
//! signed by that CA is verified in the handshake, on both ports. On the Postgres port one whose subject CN is the
//! startup's user name logs that role or agent in with no password (Postgres's `cert` login); with `require` every
//! connection must send one, and its CN must be the user (see `pg::Conn::startup`). The HTTP port only checks it:
//! a request still needs its token.

use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use rustls::server::WebPkiClientVerifier;
use std::io;
use std::sync::Arc;

/// Whether clients send a certificate (`--tls-client-cert`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClientCerts {
    /// none asked for (the default)
    Off,
    /// asked for: one sent must be signed by the client CA; without one, a client logs in with a password as before
    Optional,
    /// every connection sends one signed by the client CA, and on the Postgres port its CN is the user
    Require,
}

impl ClientCerts {
    pub fn parse(s: &str) -> Option<ClientCerts> {
        match s {
            "off" => Some(ClientCerts::Off),
            "optional" => Some(ClientCerts::Optional),
            "require" => Some(ClientCerts::Require),
            _ => None,
        }
    }
}

/// A server's TLS: its settings, and its certificate's tls-server-end-point hash, which a
/// Postgres client logging in with SCRAM-SHA-256-PLUS binds to (None: the certificate is signed
/// with a hash channel binding can't use; see `chronos::sql::scram::end_point`).
#[derive(Clone)]
pub struct Tls {
    pub cfg: Arc<ServerConfig>,
    pub end_point: Option<Vec<u8>>,
    /// client certificates: off, or verified against the client CA
    pub client: ClientCerts,
}

pub fn config(cert: &str, key: &str) -> io::Result<Tls> {
    config_with_clients(cert, key, None)
}

/// `config`, with client certificates verified against the CA certificates in PEM file `client.0`.
pub fn config_with_clients(cert: &str, key: &str, client: Option<(&str, ClientCerts)>) -> io::Result<Tls> {
    let bad = |what: &str, file: &str, e: &dyn std::fmt::Display| io::Error::other(format!("{what} {file}: {e}"));
    let certs = CertificateDer::pem_file_iter(cert)
        .and_then(|i| i.collect::<Result<Vec<_>, _>>())
        .map_err(|e| bad("reading the certificate", cert, &e))?;
    let Some(end_point) = certs.first().map(|c| chronos::sql::scram::end_point(c)) else {
        return Err(io::Error::other(format!("{cert} has no certificate (expected PEM: -----BEGIN CERTIFICATE-----)")));
    };
    let key = PrivateKeyDer::from_pem_file(key).map_err(|e| bad("reading the private key", key, &e))?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::other(format!("TLS: {e}")))?;
    let (builder, mode) = match client {
        None | Some((_, ClientCerts::Off)) => (builder.with_no_client_auth(), ClientCerts::Off),
        Some((ca, mode)) => {
            let mut roots = rustls::RootCertStore::empty();
            for c in CertificateDer::pem_file_iter(ca).map_err(|e| bad("reading the client CA", ca, &e))? {
                let c = c.map_err(|e| bad("reading the client CA", ca, &e))?;
                roots.add(c).map_err(|e| bad("the client CA", ca, &e))?;
            }
            if roots.is_empty() {
                return Err(io::Error::other(format!(
                    "{ca} has no certificate (expected PEM: -----BEGIN CERTIFICATE-----)"
                )));
            }
            let v = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider);
            let v = match mode {
                ClientCerts::Optional => v.allow_unauthenticated(),
                _ => v,
            };
            let v = v.build().map_err(|e| bad("the client CA", ca, &e))?;
            (builder.with_client_cert_verifier(v), mode)
        }
    };
    let cfg = builder.with_single_cert(certs, key).map_err(|e| io::Error::other(format!("TLS: {e}")))?;
    Ok(Tls { cfg: Arc::new(cfg), end_point, client: mode })
}
