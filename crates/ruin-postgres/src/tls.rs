//! TLS for Postgres connections, following libpq's `sslmode` semantics.
//!
//! | `sslmode`     | Encrypts            | Verifies certificate        |
//! |---------------|---------------------|-----------------------------|
//! | `disable`     | no                  | -                           |
//! | `allow`/`prefer` (default) | if the server offers | no             |
//! | `require`     | yes                 | no (chain, if `sslrootcert` is given) |
//! | `verify-ca`   | yes                 | chain                       |
//! | `verify-full` | yes                 | chain and hostname          |
//!
//! The `postgres` crate understands only `disable`, `prefer` and `require`, so the URL is
//! rewritten for it and the certificate checks are done by the rustls configuration built here.
//! `sslrootcert=<path>` names a PEM file of trusted roots; without it the platform's roots are
//! used. Only URL-style connection strings are rewritten; key/value strings pass through with
//! the default (`prefer`, unverified).

use std::path::PathBuf;
use std::sync::Arc;

use ruin_core::{Error, Result};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, ring, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio_postgres_rustls::MakeRustlsConnect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verify {
    None,
    Chain,
    Full,
}

#[derive(Debug, PartialEq, Eq)]
struct Settings {
    /// The connection string to hand to the `postgres` crate.
    url: String,
    verify: Verify,
    root_cert: Option<PathBuf>,
}

/// Splits ruin's TLS settings out of a connection URL.
fn settings(url: &str) -> Result<Settings> {
    let invalid = |msg: String| Error::Database(format!("invalid connection URL: {msg}"));
    let Some((base, query)) = url.split_once('?') else {
        return Ok(Settings { url: url.to_string(), verify: Verify::None, root_cert: None });
    };

    let mut kept = Vec::new();
    let mut mode = "prefer".to_string();
    let mut root_cert = None;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        match key {
            "sslmode" => mode = value.to_string(),
            "sslrootcert" => root_cert = Some(PathBuf::from(value)),
            _ => kept.push(pair.to_string()),
        }
    }

    let (pg_mode, verify) = match mode.as_str() {
        "disable" => ("disable", Verify::None),
        "allow" | "prefer" => ("prefer", Verify::None),
        // libpq: with a root certificate available, `require` also checks the chain.
        "require" if root_cert.is_some() => ("require", Verify::Chain),
        "require" => ("require", Verify::None),
        "verify-ca" => ("require", Verify::Chain),
        "verify-full" => ("require", Verify::Full),
        other => return Err(invalid(format!("unknown sslmode `{other}`"))),
    };
    kept.push(format!("sslmode={pg_mode}"));
    Ok(Settings { url: format!("{base}?{}", kept.join("&")), verify, root_cert })
}

/// The URL to connect with and the TLS connector implementing its `sslmode`.
pub(crate) fn connector(url: &str) -> Result<(String, MakeRustlsConnect)> {
    let settings = settings(url)?;
    let provider = Arc::new(ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Database(format!("TLS setup: {e}")))?;

    let config = match settings.verify {
        Verify::None => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerification(provider)))
            .with_no_client_auth(),
        Verify::Chain | Verify::Full => {
            let roots = Arc::new(root_store(settings.root_cert.as_ref())?);
            let webpki = WebPkiServerVerifier::builder_with_provider(roots, provider)
                .build()
                .map_err(|e| Error::Database(format!("TLS setup: {e}")))?;
            let verifier: Arc<dyn ServerCertVerifier> =
                if settings.verify == Verify::Full { webpki } else { Arc::new(ChainOnly(webpki)) };
            builder.dangerous().with_custom_certificate_verifier(verifier).with_no_client_auth()
        }
    };
    Ok((settings.url, MakeRustlsConnect::new(config)))
}

fn root_store(root_cert: Option<&PathBuf>) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    match root_cert {
        Some(path) => {
            let certs = CertificateDer::pem_file_iter(path)
                .and_then(|iter| iter.collect::<std::result::Result<Vec<_>, _>>())
                .map_err(|e| Error::Database(format!("sslrootcert {}: {e}", path.display())))?;
            let (added, _) = roots.add_parsable_certificates(certs);
            if added == 0 {
                return Err(Error::Database(format!(
                    "sslrootcert {}: no usable certificates",
                    path.display()
                )));
            }
        }
        None => {
            roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        }
    }
    Ok(roots)
}

/// libpq's `require`: encrypt, accept any certificate.
#[derive(Debug)]
struct NoVerification(Arc<CryptoProvider>);

impl ServerCertVerifier for NoVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// libpq's `verify-ca`: the chain must lead to a trusted root; the hostname is not checked.
#[derive(Debug)]
struct ChainOnly(Arc<WebPkiServerVerifier>);

impl ServerCertVerifier for ChainOnly {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        match self.0.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now) {
            Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            other => other,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(url: &str) -> Settings {
        settings(url).unwrap()
    }

    #[test]
    fn defaults_to_prefer_without_verification() {
        let got = s("postgres://h/db");
        assert_eq!((got.url.as_str(), got.verify), ("postgres://h/db", Verify::None));
    }

    #[test]
    fn rewrites_libpq_modes_for_the_driver() {
        assert_eq!(s("postgres://h/db?sslmode=verify-full").url, "postgres://h/db?sslmode=require");
        assert_eq!(s("postgres://h/db?sslmode=verify-full").verify, Verify::Full);
        assert_eq!(s("postgres://h/db?sslmode=verify-ca").verify, Verify::Chain);
        assert_eq!(s("postgres://h/db?sslmode=allow").url, "postgres://h/db?sslmode=prefer");
        assert_eq!(s("postgres://h/db?sslmode=require").verify, Verify::None);
    }

    #[test]
    fn root_cert_is_stripped_and_upgrades_require() {
        let got = s("postgres://h/db?sslrootcert=/ca.pem&application_name=ruin&sslmode=require");
        assert_eq!(got.url, "postgres://h/db?application_name=ruin&sslmode=require");
        assert_eq!(got.verify, Verify::Chain);
        assert_eq!(got.root_cert, Some(PathBuf::from("/ca.pem")));
    }

    #[test]
    fn rejects_unknown_modes() {
        assert!(settings("postgres://h/db?sslmode=sometimes").is_err());
    }
}
