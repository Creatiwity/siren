//! TLS for the async pool.
//!
//! diesel-async opens its connections through tokio-postgres without TLS,
//! whatever the URL says. The same `DATABASE_URL` also reaches libpq (the sync
//! connections: migrations, COPY), so it is read here the libpq way:
//! - `sslmode`: `disable`, `allow` / `prefer` (default), `require`,
//!   `verify-ca`, `verify-full`;
//! - `sslrootcert`: PEM file of the CA. Once given, the chain is verified even
//!   with `prefer` / `require`, as libpq does; the host name only with
//!   `verify-full`. Without it the certificate is not verified, and `verify-*`
//!   are refused.
//!
//! Absent from the URL, they come from `PGSSLMODE` / `PGSSLROOTCERT`, as in
//! libpq: with the chart's `pg*` fields the URL is built without them.
//!
//! Only the URL form (`postgresql://…`) gets this; the `key=value` form goes
//! to tokio-postgres untouched.

use diesel::{ConnectionError, ConnectionResult};
use diesel_async::AsyncPgConnection;
use percent_encoding::percent_decode_str;
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
};
use std::sync::Arc;
use tokio_postgres::config::SslMode;
use tokio_postgres_rustls::MakeRustlsConnect;

/// Connection settings and TLS connector, built once from `DATABASE_URL`.
#[derive(Clone)]
pub struct PgTls {
    config: tokio_postgres::Config,
    connector: MakeRustlsConnect,
}

impl PgTls {
    pub fn from_url(database_url: &str) -> Result<Self, String> {
        Self::from_url_and_env(database_url, |name| std::env::var(name).ok())
    }

    fn from_url_and_env(
        database_url: &str,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let (url, mut params) = split_ssl_params(database_url);
        // The key=value form may set sslmode itself, which the env must not override.
        if database_url.starts_with("postgres://") || database_url.starts_with("postgresql://") {
            params.mode = params.mode.or_else(|| env("PGSSLMODE"));
            params.root_cert = params.root_cert.or_else(|| env("PGSSLROOTCERT"));
        }
        let mode = params.mode.as_deref().unwrap_or("prefer");
        let (ssl_mode, check_name) = match mode {
            "disable" => (SslMode::Disable, false),
            // tokio-postgres has no `allow`: TLS whenever the server offers it.
            "allow" | "prefer" => (SslMode::Prefer, false),
            "require" | "verify-ca" => (SslMode::Require, false),
            "verify-full" => (SslMode::Require, true),
            other => return Err(format!("unsupported sslmode {other}")),
        };
        if mode.starts_with("verify-") && params.root_cert.is_none() {
            return Err(format!("sslmode={mode} needs sslrootcert"));
        }

        // The parse error never quotes the URL, so no password leaks.
        let mut config: tokio_postgres::Config = url
            .parse()
            .map_err(|error| format!("invalid database URL: {error}"))?;
        // Absent everywhere: keep what tokio-postgres parsed (key=value form).
        if params.mode.is_some() {
            config.ssl_mode(ssl_mode);
        }

        let roots = params.root_cert.as_deref().map(load_roots).transpose()?;
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let verifier = Verifier::new(roots, check_name, provider.clone())?;
        let tls = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| error.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();

        Ok(PgTls {
            config,
            connector: MakeRustlsConnect::new(tls),
        })
    }

    pub async fn connect(&self) -> ConnectionResult<AsyncPgConnection> {
        let (client, connection) = self
            .config
            .connect(self.connector.clone())
            .await
            // The cause (certificate, pg_hba…) is only in `source()`.
            .map_err(|error| {
                ConnectionError::BadConnection(match std::error::Error::source(&error) {
                    Some(cause) => format!("{error}: {cause}"),
                    None => error.to_string(),
                })
            })?;
        AsyncPgConnection::try_from_client_and_connection(client, connection).await
    }
}

#[derive(Debug, Default, PartialEq)]
struct SslParams {
    mode: Option<String>,
    root_cert: Option<String>,
}

/// Takes `sslmode` and `sslrootcert` out of the query string: tokio-postgres
/// rejects `sslrootcert` and the `verify-*` modes. The other parameters stay
/// as written.
fn split_ssl_params(url: &str) -> (String, SslParams) {
    let mut params = SslParams::default();
    let Some((base, query)) = url.split_once('?') else {
        return (url.to_owned(), params);
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let value = || percent_decode_str(value).decode_utf8_lossy().into_owned();
            match key {
                "sslmode" => params.mode = Some(value()),
                "sslrootcert" => params.root_cert = Some(value()),
                _ => return true,
            }
            false
        })
        .collect();
    let url = if kept.is_empty() {
        base.to_owned()
    } else {
        format!("{base}?{}", kept.join("&"))
    };
    (url, params)
}

fn load_roots(path: &str) -> Result<RootCertStore, String> {
    let error = |error: &dyn std::fmt::Display| format!("sslrootcert {path}: {error}");
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(path).map_err(|e| error(&e))? {
        roots
            .add(cert.map_err(|e| error(&e))?)
            .map_err(|e| error(&e))?;
    }
    if roots.is_empty() {
        return Err(error(&"no certificate"));
    }
    Ok(roots)
}

/// libpq's verification levels: none, the chain alone (`verify-ca`, or a root
/// certificate with a weaker mode), the chain and the host name (`verify-full`).
/// Handshake signatures are always checked.
#[derive(Debug)]
struct Verifier {
    chain: Option<Arc<WebPkiServerVerifier>>,
    check_name: bool,
    algorithms: WebPkiSupportedAlgorithms,
}

impl Verifier {
    fn new(
        roots: Option<RootCertStore>,
        check_name: bool,
        provider: Arc<rustls::crypto::CryptoProvider>,
    ) -> Result<Self, String> {
        let algorithms = provider.signature_verification_algorithms;
        let chain = roots
            .map(|roots| {
                WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider).build()
            })
            .transpose()
            .map_err(|error| error.to_string())?;
        Ok(Verifier {
            chain,
            check_name,
            algorithms,
        })
    }
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let Some(chain) = &self.chain else {
            return Ok(ServerCertVerified::assertion());
        };
        // webpki checks the name only once the chain is trusted, so this
        // error means a valid chain issued for another name.
        match chain.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now) {
            Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) if !self.check_name => Ok(ServerCertVerified::assertion()),
            result => result,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TESTDATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/connectors/testdata");

    fn ssl_mode(url: &str) -> SslMode {
        PgTls::from_url(url)
            .map(|tls| tls.config.get_ssl_mode())
            .unwrap()
    }

    #[test]
    fn splits_only_the_ssl_params() {
        let (url, params) = split_ssl_params(
            "postgresql://u:p%40ss@h:5432/db?sslmode=verify-full&options=-c%20a%3Db&sslrootcert=%2Fetc%2Fca.pem",
        );
        assert_eq!(url, "postgresql://u:p%40ss@h:5432/db?options=-c%20a%3Db");
        assert_eq!(params.mode.as_deref(), Some("verify-full"));
        assert_eq!(params.root_cert.as_deref(), Some("/etc/ca.pem"));

        let (url, params) = split_ssl_params("postgresql://h/db?sslmode=require");
        assert_eq!(url, "postgresql://h/db");
        assert_eq!(params.mode.as_deref(), Some("require"));
    }

    #[test]
    fn maps_libpq_modes() {
        assert_eq!(ssl_mode("postgresql://h/db"), SslMode::Prefer);
        assert_eq!(
            ssl_mode("postgresql://h/db?sslmode=disable"),
            SslMode::Disable
        );
        assert_eq!(
            ssl_mode("postgresql://h/db?sslmode=require"),
            SslMode::Require
        );
        let ca = format!("{TESTDATA}/ca.pem");
        assert_eq!(
            ssl_mode(&format!(
                "postgresql://h/db?sslmode=verify-ca&sslrootcert={ca}"
            )),
            SslMode::Require
        );
        // key=value form: tokio-postgres' own sslmode is kept.
        assert_eq!(ssl_mode("host=h sslmode=require"), SslMode::Require);
    }

    #[test]
    fn falls_back_on_libpq_env_vars() {
        let ca = format!("{TESTDATA}/ca.pem");
        let env = |name: &str| match name {
            "PGSSLMODE" => Some("verify-full".to_owned()),
            "PGSSLROOTCERT" => Some(ca.clone()),
            _ => None,
        };
        let mode = |url| PgTls::from_url_and_env(url, env).map(|tls| tls.config.get_ssl_mode());
        assert_eq!(mode("postgresql://h/db"), Ok(SslMode::Require));
        // The URL wins over the env.
        assert_eq!(
            mode("postgresql://h/db?sslmode=disable"),
            Ok(SslMode::Disable)
        );
        assert_eq!(mode("host=h sslmode=disable"), Ok(SslMode::Disable));
        // verify-full from the env, without the root certificate: refused.
        let no_root = |name: &str| (name == "PGSSLMODE").then(|| "verify-full".to_owned());
        assert!(PgTls::from_url_and_env("postgresql://h/db", no_root).is_err());
    }

    #[test]
    fn refuses_unverifiable_settings() {
        assert!(PgTls::from_url("postgresql://h/db?sslmode=verify-full").is_err());
        assert!(PgTls::from_url("postgresql://h/db?sslmode=bogus").is_err());
        assert!(PgTls::from_url("postgresql://h/db?sslrootcert=/nonexistent.pem").is_err());
    }

    fn verify(
        root: &str,
        check_name: bool,
        host: &str,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let roots = load_roots(&format!("{TESTDATA}/{root}")).unwrap();
        let verifier = Verifier::new(Some(roots), check_name, provider).unwrap();
        let server = CertificateDer::from_pem_file(format!("{TESTDATA}/server.pem")).unwrap();
        let name = ServerName::try_from(host.to_owned()).unwrap();
        verifier.verify_server_cert(&server, &[], &name, &[], UnixTime::now())
    }

    #[test]
    fn verifies_chain_and_name_like_libpq() {
        // The server certificate is issued by ca.pem for db.example.test.
        assert!(verify("ca.pem", true, "db.example.test").is_ok());
        assert!(
            verify("ca.pem", false, "10.0.0.1").is_ok(),
            "verify-ca ignores the name"
        );
        assert!(
            verify("ca.pem", true, "10.0.0.1").is_err(),
            "verify-full checks the name"
        );
        assert!(
            verify("other-ca.pem", false, "db.example.test").is_err(),
            "unknown CA"
        );
    }
}
