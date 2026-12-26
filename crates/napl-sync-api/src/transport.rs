use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, InvalidDnsNameError, ServerName};
use rustls::{ClientConfig, RootCertStore};
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::config::{Host, SslMode};
use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream};

#[derive(Clone)]
pub struct Transport {
    pub allow_plaintext: bool,
    tls: Arc<ClientConfig>,
}

fn loopback_name(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    bare.eq_ignore_ascii_case("localhost")
        || bare
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn loopback_database(config: &tokio_postgres::Config) -> bool {
    let named = config.get_hosts().iter().all(|host| match host {
        Host::Tcp(name) => loopback_name(name),
        #[cfg(unix)]
        Host::Unix(_) => true,
    });
    let addressed = config.get_hostaddrs();
    if addressed.is_empty() {
        named
    } else {
        addressed.iter().all(IpAddr::is_loopback)
    }
}

impl Transport {
    pub fn new(allow_plaintext: bool, extra_roots: Option<&[u8]>) -> Result<Transport, String> {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        if let Some(pem) = extra_roots {
            let mut added = 0;
            for certificate in CertificateDer::pem_slice_iter(pem) {
                let certificate =
                    certificate.map_err(|error| format!("the CA file is not PEM: {error}"))?;
                roots
                    .add(certificate)
                    .map_err(|error| format!("the CA file: {error}"))?;
                added += 1;
            }
            if added == 0 {
                return Err("the CA file holds no certificate".to_string());
            }
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| format!("TLS: {error}"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Transport {
            allow_plaintext,
            tls: Arc::new(tls),
        })
    }

    pub fn client_config(&self) -> ClientConfig {
        self.tls.as_ref().clone()
    }

    pub fn secure_database(&self, config: &mut tokio_postgres::Config) -> Result<(), String> {
        let plain_ok = self.allow_plaintext || loopback_database(config);
        match config.get_ssl_mode() {
            SslMode::Require => {}
            SslMode::Prefer | SslMode::Disable if plain_ok => {
                config.ssl_mode(SslMode::Disable);
            }
            SslMode::Disable => {
                return Err(
                    "the database url disables TLS to a host that is not loopback; remove sslmode=disable, or pass --allow-plaintext on a development machine"
                        .to_string(),
                );
            }
            _ => {
                config.ssl_mode(SslMode::Require);
            }
        }
        Ok(())
    }

    pub fn secure_endpoint(&self, endpoint: &str) -> Result<(), String> {
        let url: reqwest::Url = endpoint
            .parse()
            .map_err(|error| format!("S3 endpoint {endpoint}: {error}"))?;
        match url.scheme() {
            "https" => Ok(()),
            "http" if self.allow_plaintext || url.host_str().is_some_and(loopback_name) => Ok(()),
            "http" => Err(format!(
                "S3 endpoint {endpoint} is plain http to a host that is not loopback; use https, or pass --allow-plaintext on a development machine"
            )),
            other => Err(format!("S3 endpoint {endpoint}: {other} is not http or https")),
        }
    }
}

pub struct Handshake {
    connector: tokio_rustls::TlsConnector,
    domain: ServerName<'static>,
}

pub struct Encrypted<S>(tokio_rustls::client::TlsStream<S>);

impl<S> MakeTlsConnect<S> for Transport
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = Encrypted<S>;
    type TlsConnect = Handshake;
    type Error = InvalidDnsNameError;

    fn make_tls_connect(&mut self, domain: &str) -> Result<Handshake, InvalidDnsNameError> {
        Ok(Handshake {
            connector: tokio_rustls::TlsConnector::from(self.tls.clone()),
            domain: ServerName::try_from(domain.to_string())?,
        })
    }
}

impl<S> TlsConnect<S> for Handshake
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = Encrypted<S>;
    type Error = std::io::Error;
    type Future = Pin<Box<dyn Future<Output = std::io::Result<Encrypted<S>>> + Send>>;

    fn connect(self, stream: S) -> Self::Future {
        Box::pin(async move {
            self.connector
                .connect(self.domain, stream)
                .await
                .map(Encrypted)
        })
    }
}

impl<S> TlsStream for Encrypted<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn channel_binding(&self) -> ChannelBinding {
        ChannelBinding::none()
    }
}

impl<S> AsyncRead for Encrypted<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, buffer)
    }
}

impl<S> AsyncWrite for Encrypted<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, bytes)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(url: &str, allow: bool) -> Result<SslMode, String> {
        let mut config: tokio_postgres::Config = url.parse().expect("a url");
        Transport::new(allow, None)?.secure_database(&mut config)?;
        Ok(config.get_ssl_mode())
    }

    #[test]
    fn plaintext_reaches_loopback_only_unless_the_dev_flag_is_given() {
        for (url, allow, expected) in [
            ("postgres://u@127.0.0.1/d", false, SslMode::Disable),
            ("postgres://u@localhost/d", false, SslMode::Disable),
            (
                "postgres://u@localhost/d?sslmode=require",
                false,
                SslMode::Require,
            ),
            ("postgres://u@db.example.org/d", false, SslMode::Require),
            ("postgres://u@db.example.org/d", true, SslMode::Disable),
            (
                "postgres://u@localhost/d?hostaddr=10.0.0.4",
                false,
                SslMode::Require,
            ),
        ] {
            assert_eq!(mode(url, allow), Ok(expected), "{url}");
        }
        assert!(mode("postgres://u@db.example.org/d?sslmode=disable", false).is_err());
        let strict = Transport::new(false, None).expect("transport");
        assert!(strict.secure_endpoint("http://127.0.0.1:9000").is_ok());
        assert!(strict.secure_endpoint("https://s3.example.org").is_ok());
        assert!(strict.secure_endpoint("http://s3.example.org").is_err());
        assert!(Transport::new(true, None)
            .expect("transport")
            .secure_endpoint("http://minio:9000")
            .is_ok());
    }

    #[test]
    fn a_ca_file_without_a_certificate_is_refused() {
        assert!(Transport::new(false, Some(b"nothing")).is_err());
    }
}
