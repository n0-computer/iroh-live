//! The relay gets its certificate over ACME from a local Pebble CA, which
//! validates the TLS-ALPN-01 challenge on the relay's HTTPS listener.
//!
//! Needs the `pebble` and `pebble-challtestsrv` binaries, from `PEBBLE_BIN`
//! and `CHALLTESTSRV_BIN` or else the `PATH`. `go install
//! github.com/letsencrypt/pebble/v2/cmd/...@latest` installs both. Run with
//! `cargo test -p iroh-live-relay --test acme -- --ignored`.

#![cfg(feature = "acme")]

use std::{
    future::IntoFuture,
    net::{Ipv4Addr, SocketAddr, TcpListener, UdpSocket},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use iroh_live_node::test_util::{endpoint, step};
use iroh_live_relay::{Config, Relay};
use n0_future::task::AbortOnDropHandle;

/// The domain the relay gets its certificate for. Pebble's DNS resolves every name to loopback.
const DOMAIN: &str = "relay.acme.test";
const LOCALHOST: Ipv4Addr = Ipv4Addr::LOCALHOST;
/// How long Pebble may take to issue the certificate.
const ISSUE_TIMEOUT: Duration = Duration::from_secs(60);

/// The Pebble and DNS processes, killed when dropped.
struct Pebble {
    acme: u16,
    management: u16,
    /// The CA of Pebble's own HTTPS certificate.
    ca: PathBuf,
    processes: Vec<Child>,
}

impl Drop for Pebble {
    fn drop(&mut self) {
        for process in &mut self.processes {
            let _ = process.kill();
            let _ = process.wait();
        }
    }
}

impl Pebble {
    /// Starts Pebble, which validates challenges on `tls_alpn_port`, with its files in `dir`.
    async fn start(dir: &Path, tls_alpn_port: u16) -> Self {
        let (ca, cert, key) = wfe_certificate(dir);
        let [acme, management, http, challtestsrv] = [(); 4].map(|()| free_port());
        let dns = free_port();
        let config = dir.join("pebble.json");
        std::fs::write(
            &config,
            format!(
                r#"{{"pebble": {{
                    "listenAddress": "127.0.0.1:{acme}",
                    "managementListenAddress": "127.0.0.1:{management}",
                    "certificate": {cert:?},
                    "privateKey": {key:?},
                    "httpPort": {http},
                    "tlsPort": {tls_alpn_port},
                    "ocspResponderURL": "",
                    "externalAccountBindingRequired": false
                }}}}"#
            ),
        )
        .expect("writes the Pebble config");
        let dns = format!("127.0.0.1:{dns}");
        let mut dns_server = Command::new(binary("CHALLTESTSRV_BIN", "pebble-challtestsrv"));
        dns_server
            .args(["-dnsserver", &dns])
            .args(["-management", &format!("127.0.0.1:{challtestsrv}")])
            .args(["-defaultIPv4", "127.0.0.1", "-defaultIPv6", ""]);
        // The relay answers the challenges itself.
        for flag in ["-http01", "-https01", "-tlsalpn01", "-doh"] {
            dns_server.args([flag, ""]);
        }
        let mut pebble = Command::new(binary("PEBBLE_BIN", "pebble"));
        pebble
            .arg("-config")
            .arg(&config)
            .args(["-dnsserver", &dns])
            .env("PEBBLE_VA_NOSLEEP", "1")
            .env("PEBBLE_WFE_NONCEREJECT", "0");
        let mut processes = Vec::new();
        for (name, mut command) in [("pebble-challtestsrv", dns_server), ("pebble", pebble)] {
            let log = std::fs::File::create(dir.join(format!("{name}.log"))).expect("a log file");
            let child = command
                .stdout(log.try_clone().expect("the log file"))
                .stderr(log)
                .stdin(Stdio::null())
                .spawn()
                .unwrap_or_else(|err| panic!("{name} does not start ({err}), see the module docs"));
            processes.push(child);
        }
        let pebble = Self {
            acme,
            management,
            ca,
            processes,
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while tokio::net::TcpStream::connect((LOCALHOST, acme))
            .await
            .is_err()
        {
            assert!(Instant::now() < deadline, "Pebble does not listen");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        pebble
    }

    /// Returns the ACME directory URL.
    fn directory(&self) -> url::Url {
        format!("https://127.0.0.1:{}/dir", self.acme)
            .parse()
            .expect("a URL")
    }

    /// Returns the PEM of the root that Pebble issues the relay's certificate under.
    async fn issuing_root(&self) -> Vec<u8> {
        let ca = std::fs::read(&self.ca).expect("reads the CA");
        let client = reqwest::Client::builder()
            .tls_certs_only([reqwest::Certificate::from_pem(&ca).expect("a certificate")])
            .build()
            .expect("an HTTPS client");
        let root = client
            .get(format!("https://127.0.0.1:{}/roots/0", self.management))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .expect("Pebble's root");
        root.bytes().await.expect("the root's PEM").to_vec()
    }
}

/// Returns the path of `name`, from the environment variable `env` or else the `PATH`.
fn binary(env: &str, name: &str) -> PathBuf {
    std::env::var_os(env).map_or_else(|| PathBuf::from(name), PathBuf::from)
}

/// Returns a loopback port that is free over both TCP and UDP.
fn free_port() -> u16 {
    loop {
        let tcp = TcpListener::bind((LOCALHOST, 0)).expect("a TCP port");
        let port = tcp.local_addr().expect("its address").port();
        if UdpSocket::bind((LOCALHOST, port)).is_ok() {
            return port;
        }
    }
}

/// Writes a CA, and a certificate it signs for Pebble's HTTPS on `127.0.0.1`, into `dir`.
///
/// Returns the paths of the CA, the certificate and its key.
fn wfe_certificate(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let ca_key = rind_rcgen::KeyPair::generate().expect("a CA key");
    let mut ca_params = rcgen::CertificateParams::new(Vec::new()).expect("CA params");
    ca_params.serial_number = Some(1u64.into());
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Pebble WFE test CA");
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key).expect("the CA");
    let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);

    let key = rind_rcgen::KeyPair::generate().expect("a key");
    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).expect("params");
    params.serial_number = Some(2u64.into());
    params
        .subject_alt_names
        .push(rcgen::SanType::IpAddress(LOCALHOST.into()));
    let cert = params.signed_by(&key, &issuer).expect("the certificate");

    let paths = ["ca.pem", "wfe.pem", "wfe.key"].map(|name| dir.join(name));
    for (path, pem) in paths
        .iter()
        .zip([ca.pem(), cert.pem(), key.serialize_pem()])
    {
        std::fs::write(path, pem).expect("writes a PEM file");
    }
    let [ca, cert, key] = paths;
    (ca, cert, key)
}

/// The relay orders a certificate for `--tls-acme`, answers the CA's challenge
/// on its HTTPS listener, and then serves the certificate over HTTPS and QUIC.
#[tokio::test]
#[ignore = "needs the pebble and pebble-challtestsrv binaries, see the module docs"]
async fn the_relay_gets_its_certificate_over_acme() {
    let _ = tracing_subscriber::fmt::try_init();
    let dir = tempfile::tempdir().expect("a temp dir");
    // QUIC and HTTPS share the port, which Pebble validates on.
    let port = free_port();
    let pebble = Pebble::start(dir.path(), port).await;

    let mut config = Config::default();
    config.bind = SocketAddr::from((LOCALHOST, port));
    config.auth.open = true;
    config.tls_acme = vec![DOMAIN.to_owned()];
    config.tls_acme_contact = Some("ops@example.com".to_owned());
    config.tls_acme_directory = Some(pebble.directory());
    config.tls_acme_ca = Some(pebble.ca.clone());
    let cache = dir.path().join("acme");
    config.tls_acme_cache = Some(cache.clone());
    let endpoint = endpoint().await;
    let relay = Relay::bind(config, endpoint.clone())
        .await
        .expect("the relay binds")
        .with_signals(false);
    assert_eq!(relay.https_addr().map(|addr| addr.port()), Some(port));
    assert_eq!(relay.acme_domains(), [DOMAIN]);
    let _router = relay
        .mount(iroh::protocol::Router::builder(endpoint))
        .spawn();
    let _task = AbortOnDropHandle::new(tokio::spawn(async move {
        relay.run().await.expect("the relay runs");
    }));

    let root = pebble.issuing_root().await;
    let client = reqwest::Client::builder()
        .tls_certs_only([reqwest::Certificate::from_pem(&root).expect("Pebble's root")])
        .resolve(DOMAIN, SocketAddr::from((LOCALHOST, port)))
        .build()
        .expect("an HTTPS client");
    let deadline = Instant::now() + ISSUE_TIMEOUT;
    let page = loop {
        match client.get(format!("https://{DOMAIN}:{port}/")).send().await {
            Ok(page) => break page,
            Err(err) => {
                assert!(
                    Instant::now() < deadline,
                    "the relay serves no certificate from Pebble: {err:#}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };
    assert!(page.status().is_success());

    let root_path = dir.path().join("pebble-root.pem");
    std::fs::write(&root_path, &root).expect("writes the root");
    let mut connect = moq_tokio::connect::Config::default();
    connect.tls.root = vec![root_path];
    connect.tls.host_name = Some(DOMAIN.to_owned());
    let client = connect
        .init(moq_tokio::quic::Config::default())
        .expect("a client")
        .with_reconnect(false);
    let url: url::Url = format!("https://127.0.0.1:{port}").parse().expect("a URL");
    let _session = step(
        "the WebTransport session",
        client.connect(url).into_future(),
    )
    .await
    .expect("the relay presents the ACME certificate over QUIC");

    let cached = std::fs::read_dir(&cache).expect("the cache").count();
    assert!(cached > 0, "the certificate and account are cached");
}
