//! CLI tests, compiled into the single `screen-spy-tests` executable.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::Parser;

use crate::cli::{Cli, Command, LiveAction, MediaAction, PkiAction};
use crate::client::{api_url, auth_header, build_client, ApiClient};
use crate::config::{self, CliConfig, Settings};
use crate::jpeg;
use crate::keygen;
use crate::output::{self, OutputTarget};
use crate::pki;

fn temp_dir(tag: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "screen-spy-cli-test-{tag}-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn settings(server_url: String, token: Option<&str>) -> Settings {
    Settings {
        server_url,
        token: token.map(str::to_string),
        ca_cert: None,
        client_cert: None,
        client_key: None,
        timeout_secs: 5,
        config_path: PathBuf::from("unused"),
    }
}

fn tls_settings(
    server_url: String,
    token: Option<&str>,
    ca: Option<PathBuf>,
    identity: Option<(&PathBuf, &PathBuf)>,
) -> Settings {
    Settings {
        ca_cert: ca,
        client_cert: identity.map(|(cert, _)| cert.clone()),
        client_key: identity.map(|(_, key)| key.clone()),
        ..settings(server_url, token)
    }
}

fn parse(args: &[&str]) -> Cli {
    Cli::try_parse_from(args).unwrap_or_else(|err| panic!("{err}\nargs: {args:?}"))
}

#[cfg_attr(test, test)]
fn cli_parses_every_subcommand() {
    assert!(matches!(
        parse(&["screen-spy", "health"]).command,
        Command::Health
    ));
    assert!(matches!(
        parse(&["screen-spy", "agents"]).command,
        Command::Agents
    ));

    let Command::Init { force } = parse(&["screen-spy", "init", "--force"]).command else {
        panic!("expected init");
    };
    assert!(force);

    let Command::Keygen { name } = parse(&["screen-spy", "keygen", "--name", "cam"]).command else {
        panic!("expected keygen");
    };
    assert_eq!(name, "cam");

    let Command::Pki {
        action: PkiAction::InitCa { name, dir },
    } = parse(&["screen-spy", "pki", "init-ca", "--dir", "/tmp/pki"]).command
    else {
        panic!("expected pki init-ca");
    };
    assert_eq!(name, "ca");
    assert_eq!(dir, Some(PathBuf::from("/tmp/pki")));

    // `--server` here must not collide with the global `--server URL` flag.
    let Command::Pki {
        action:
            PkiAction::Issue {
                name,
                ca,
                server_cert,
                client,
                san,
                san_ip,
                dir,
            },
    } = parse(&[
        "screen-spy",
        "--server",
        "https://spy.lan:8787",
        "pki",
        "issue",
        "--name",
        "server",
        "--ca",
        "ca",
        "--server",
        "--san",
        "localhost",
        "--san-ip",
        "127.0.0.1",
        "--dir",
        "/tmp/pki",
    ])
    .command
    else {
        panic!("expected pki issue");
    };
    assert_eq!(name, "server");
    assert_eq!(ca, "ca");
    assert!(server_cert);
    assert!(!client);
    assert_eq!(san, vec!["localhost".to_string()]);
    assert_eq!(
        san_ip,
        vec!["127.0.0.1".parse::<std::net::IpAddr>().unwrap()]
    );
    assert_eq!(dir, Some(PathBuf::from("/tmp/pki")));

    let Command::Pki {
        action: PkiAction::Show { cert },
    } = parse(&["screen-spy", "pki", "show", "--cert", "/tmp/pki/server.crt"]).command
    else {
        panic!("expected pki show");
    };
    assert_eq!(cert, PathBuf::from("/tmp/pki/server.crt"));

    let Command::Status { agent } = parse(&["screen-spy", "status", "kid-pc"]).command else {
        panic!("expected status");
    };
    assert_eq!(agent, "kid-pc");

    let Command::Snapshot {
        agent,
        max_width,
        quality,
        output,
    } = parse(&[
        "screen-spy",
        "snapshot",
        "kid-pc",
        "--max-width",
        "640",
        "--quality",
        "70",
        "-o",
        "still.jpg",
    ])
    .command
    else {
        panic!("expected snapshot");
    };
    assert_eq!(agent, "kid-pc");
    assert_eq!(max_width, Some(640));
    assert_eq!(quality, Some(70));
    assert_eq!(output, Some(PathBuf::from("still.jpg")));

    let Command::Segments { agent, limit } =
        parse(&["screen-spy", "segments", "kid-pc", "--limit", "5"]).command
    else {
        panic!("expected segments");
    };
    assert_eq!(agent, "kid-pc");
    assert_eq!(limit, Some(5));

    let Command::Logs { agent, lines } =
        parse(&["screen-spy", "logs", "kid-pc", "--lines", "25"]).command
    else {
        panic!("expected logs");
    };
    assert_eq!(agent, "kid-pc");
    assert_eq!(lines, Some(25));

    let Command::Download {
        agent,
        segment,
        output,
    } = parse(&[
        "screen-spy",
        "download",
        "kid-pc",
        "20261128-120000.webm",
        "-o",
        "out.webm",
    ])
    .command
    else {
        panic!("expected download");
    };
    assert_eq!(agent, "kid-pc");
    assert_eq!(segment, "20261128-120000.webm");
    assert_eq!(output, Some(PathBuf::from("out.webm")));

    let Command::Command { agent, payload } =
        parse(&["screen-spy", "command", "kid-pc", r#"{"action":"status"}"#]).command
    else {
        panic!("expected command");
    };
    assert_eq!(agent, "kid-pc");
    assert_eq!(payload, r#"{"action":"status"}"#);

    let Command::Live { action } = parse(&[
        "screen-spy",
        "live",
        "start",
        "kid-pc",
        "--fps",
        "7.5",
        "--width",
        "1280",
        "--quality",
        "55",
        "--audio",
    ])
    .command
    else {
        panic!("expected live");
    };
    let LiveAction::Start {
        agent,
        fps,
        width,
        quality,
        audio,
    } = action
    else {
        panic!("expected live start");
    };
    assert_eq!(agent, "kid-pc");
    assert_eq!(fps, Some(7.5));
    assert_eq!(width, Some(1280));
    assert_eq!(quality, Some(55));
    assert!(audio);

    let Command::Live {
        action: LiveAction::Stop { agent },
    } = parse(&["screen-spy", "live", "stop", "kid-pc"]).command
    else {
        panic!("expected live stop");
    };
    assert_eq!(agent, "kid-pc");

    let Command::Media {
        action: MediaAction::Info { agent },
    } = parse(&["screen-spy", "media", "info", "kid-pc"]).command
    else {
        panic!("expected media info");
    };
    assert_eq!(agent, "kid-pc");

    let Command::Media {
        action:
            MediaAction::Start {
                agent,
                fps,
                width,
                bitrate,
                no_audio,
            },
    } = parse(&[
        "screen-spy",
        "media",
        "start",
        "kid-pc",
        "--fps",
        "10",
        "--width",
        "1280",
        "--bitrate",
        "2500",
        "--no-audio",
    ])
    .command
    else {
        panic!("expected media start");
    };
    assert_eq!(agent, "kid-pc");
    assert_eq!(fps, Some(10.0));
    assert_eq!(width, Some(1280));
    assert_eq!(bitrate, Some(2500));
    assert!(no_audio);

    let Command::Media {
        action: MediaAction::Stop { agent },
    } = parse(&["screen-spy", "media", "stop", "kid-pc"]).command
    else {
        panic!("expected media stop");
    };
    assert_eq!(agent, "kid-pc");

    // Global flags are accepted before or after the subcommand.
    let cli = parse(&[
        "screen-spy",
        "--server",
        "http://example:8787",
        "--token",
        "tok",
        "--json",
        "agents",
    ]);
    assert_eq!(cli.server.as_deref(), Some("http://example:8787"));
    assert_eq!(cli.token.as_deref(), Some("tok"));
    assert!(cli.json);
    let cli = parse(&["screen-spy", "agents", "--json"]);
    assert!(cli.json);
}

#[cfg_attr(test, test)]
fn config_roundtrip() {
    let dir = temp_dir("config");
    let path = dir.join("cli.toml");
    config::init_config(&path, Some("http://example:9000"), Some("tok"), false).unwrap();

    let loaded = config::load_config(&path).unwrap();
    assert_eq!(loaded.server_url, "http://example:9000");
    assert_eq!(loaded.token.as_deref(), Some("tok"));
    assert_eq!(loaded.timeout_secs, config::DEFAULT_TIMEOUT_SECS);

    // A file with every optional field roundtrips through serde.
    let full = CliConfig {
        server_url: "https://spy.lan:8787".into(),
        token: Some("secret".into()),
        ca_cert: Some(PathBuf::from("/etc/spy/ca.crt")),
        client_cert: Some(PathBuf::from("/etc/spy/client.crt")),
        client_key: Some(PathBuf::from("/etc/spy/client.key")),
        timeout_secs: 12,
    };
    let text = toml::to_string(&full).unwrap();
    let back: CliConfig = toml::from_str(&text).unwrap();
    assert_eq!(full, back);

    // A missing file loads defaults.
    let missing = config::load_config(&dir.join("nope.toml")).unwrap();
    assert_eq!(missing, CliConfig::default());

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg_attr(test, test)]
fn token_and_server_precedence() {
    let cfg = CliConfig {
        server_url: "http://cfg:1".into(),
        token: Some("cfg-token".into()),
        ..Default::default()
    };
    let path = PathBuf::from("cli.toml");

    let cli = config::Overrides {
        server: Some("http://cli:2".into()),
        token: Some("cli-token".into()),
        ..config::Overrides::default()
    };
    let resolved = config::resolve(
        path.clone(),
        cfg.clone(),
        cli,
        Some("http://env:3".into()),
        Some("env-token".into()),
    );
    assert_eq!(resolved.server_url, "http://cli:2");
    assert_eq!(resolved.token.as_deref(), Some("cli-token"));

    let resolved = config::resolve(
        path.clone(),
        cfg.clone(),
        config::Overrides::default(),
        Some("http://env:3".into()),
        Some("env-token".into()),
    );
    assert_eq!(resolved.server_url, "http://env:3");
    assert_eq!(resolved.token.as_deref(), Some("env-token"));

    let resolved = config::resolve(
        path.clone(),
        cfg.clone(),
        config::Overrides::default(),
        None,
        None,
    );
    assert_eq!(resolved.server_url, "http://cfg:1");
    assert_eq!(resolved.token.as_deref(), Some("cfg-token"));

    // Blank flag/env values fall through to the next source.
    let blank = config::Overrides {
        server: Some("  ".into()),
        token: Some(String::new()),
        ..config::Overrides::default()
    };
    let resolved = config::resolve(
        path.clone(),
        cfg.clone(),
        blank,
        Some(String::new()),
        Some("  ".into()),
    );
    assert_eq!(resolved.server_url, "http://cfg:1");
    assert_eq!(resolved.token.as_deref(), Some("cfg-token"));

    // Nothing configured: default URL, no token.
    let resolved = config::resolve(
        path,
        CliConfig::default(),
        config::Overrides::default(),
        None,
        None,
    );
    assert_eq!(resolved.server_url, config::DEFAULT_SERVER_URL);
    assert_eq!(resolved.token, None);
    assert!(resolved.require_token().is_err());
}

#[cfg_attr(test, test)]
fn url_and_header_construction() {
    assert_eq!(
        api_url("http://127.0.0.1:8787", "/api/agents"),
        "http://127.0.0.1:8787/api/agents"
    );
    assert_eq!(
        api_url("http://127.0.0.1:8787/", "api/agents"),
        "http://127.0.0.1:8787/api/agents"
    );
    assert_eq!(
        api_url("https://spy.lan", "/health"),
        "https://spy.lan/health"
    );
    // The token never belongs in the URL.
    let url = api_url("http://host", "/api/agents");
    assert!(!url.contains("secret-token"));

    assert_eq!(
        auth_header("secret-token").unwrap().to_str().unwrap(),
        "Bearer secret-token"
    );
    assert!(auth_header("bad\nheader").is_err());

    // Plain HTTP builds without certificate files.
    assert!(build_client(&settings("http://127.0.0.1:8787".into(), Some("tok"))).is_ok());
}

#[cfg_attr(test, test)]
fn output_selection_and_writes() {
    assert_eq!(
        output::choose_output(&None, || PathBuf::from("default.jpg")),
        OutputTarget::File(PathBuf::from("default.jpg"))
    );
    assert_eq!(
        output::choose_output(&Some(PathBuf::from("-")), || PathBuf::from("unused")),
        OutputTarget::Stdout
    );
    assert_eq!(
        output::choose_output(&Some(PathBuf::from("chosen.jpg")), || {
            panic!("default must not be used")
        }),
        OutputTarget::File(PathBuf::from("chosen.jpg"))
    );

    let dir = temp_dir("output");
    let path = dir.join("blob.bin");
    let written = output::write_binary(&OutputTarget::File(path.clone()), b"abc").unwrap();
    assert_eq!(written, Some(path.clone()));
    assert_eq!(std::fs::read(&path).unwrap(), b"abc");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg_attr(test, test)]
fn init_refuses_overwrite_without_force() {
    let dir = temp_dir("init");
    let path = dir.join("cli.toml");

    config::init_config(&path, Some("http://one:1"), Some("first"), false).unwrap();
    assert!(config::init_config(&path, None, Some("second"), false).is_err());
    assert_eq!(
        config::load_config(&path).unwrap().token.as_deref(),
        Some("first")
    );

    config::init_config(&path, Some("http://two:2"), Some("second"), true).unwrap();
    let config = config::load_config(&path).unwrap();
    assert_eq!(config.server_url, "http://two:2");
    assert_eq!(config.token.as_deref(), Some("second"));

    // Init without a token writes a usable config with no token set.
    let no_token = dir.join("no-token.toml");
    config::init_config(&no_token, None, None, false).unwrap();
    let config = config::load_config(&no_token).unwrap();
    assert_eq!(config.server_url, config::DEFAULT_SERVER_URL);
    assert_eq!(config.token, None);

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg_attr(test, test)]
fn keygen_writes_private_key_and_parses_cert() {
    let dir = temp_dir("keygen");
    let out = keygen::keygen("cam", &dir).unwrap();

    assert!(out.key_path.exists());
    assert!(out.cert_path.exists());
    assert_eq!(out.key_path, dir.join("cam.key"));
    assert_eq!(out.cert_path, dir.join("cam.crt"));

    let key_pem = std::fs::read_to_string(&out.key_path).unwrap();
    let cert_pem = std::fs::read_to_string(&out.cert_path).unwrap();
    assert!(key_pem.contains("BEGIN PRIVATE KEY"));
    assert!(cert_pem.contains("BEGIN CERTIFICATE"));
    assert_ne!(key_pem, cert_pem);
    // The key cannot leak through the printed fingerprint.
    assert!(!out.fingerprint.contains("PRIVATE"));
    assert_eq!(out.fingerprint.split(':').count(), 32);
    assert!(out
        .fingerprint
        .chars()
        .all(|c| c.is_ascii_hexdigit() || c == ':'));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let key_mode = std::fs::metadata(&out.key_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let cert_mode = std::fs::metadata(&out.cert_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(key_mode, 0o600, "private key must be 0600");
        assert_eq!(cert_mode, 0o644, "certificate must be 0644");
    }

    // The certificate is valid DER that reqwest (rustls) can parse.
    reqwest::Certificate::from_pem(cert_pem.as_bytes()).unwrap();

    // A second run refuses to clobber the existing pair.
    assert!(keygen::keygen("cam", &dir).is_err());
    // Names cannot escape the config directory.
    assert!(keygen::keygen("../escape", &dir).is_err());
    assert!(keygen::keygen("a/b", &dir).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg_attr(test, test)]
fn jpeg_dimensions_are_read_from_sof() {
    // SOI, SOF0 (17-byte segment), 16x32, EOI.
    let jpeg = [
        0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x10, 0x00, 0x20, 0x03, 0x01, 0x11, 0x00,
        0x02, 0x11, 0x01, 0x03, 0x11, 0x01, 0xFF, 0xD9,
    ];
    assert_eq!(jpeg::dimensions(&jpeg), Some((32, 16)));

    assert_eq!(jpeg::dimensions(b"not a jpeg"), None);
    assert_eq!(jpeg::dimensions(&[]), None);
    assert_eq!(jpeg::dimensions(&jpeg[..2]), None);
    assert_eq!(jpeg::dimensions(&jpeg[..10]), None);
}

/// Start the real router on an ephemeral loopback port in a background thread.
/// The blocking CLI client runs on the test thread.
fn start_test_server(token: &str) -> std::net::SocketAddr {
    let token = token.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let hub = Arc::new(screen_spy_server::Hub::new(token));
            let app = screen_spy_server::build_router(hub);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tx.send(addr).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    rx.recv().unwrap()
}

#[cfg_attr(test, test)]
fn local_http_health_agents_and_wrong_token() {
    let addr = start_test_server("secret");
    let base = format!("http://{addr}");

    // /health is open even without a token.
    let public = ApiClient::new(&settings(base.clone(), None)).unwrap();
    let health = public.get_public("/health").unwrap();
    assert_eq!(health["ok"], true);
    assert!(health["version"].is_string());

    // A correct token sees an empty agent list.
    let client = ApiClient::new(&settings(base.clone(), Some("secret"))).unwrap();
    let agents = client.get_json("/api/agents").unwrap();
    assert!(agents.as_array().unwrap().is_empty());

    // A wrong token maps to a clear 401 error.
    let wrong = ApiClient::new(&settings(base.clone(), Some("wrong"))).unwrap();
    let error = wrong.get_json("/api/agents").unwrap_err().to_string();
    assert!(error.contains("unauthorized"), "unexpected error: {error}");
    assert!(error.contains("401"), "unexpected error: {error}");

    // No token at all fails before a request is sent, with an actionable hint.
    let missing = ApiClient::new(&settings(base, None)).unwrap();
    let error = missing.get_json("/api/agents").unwrap_err().to_string();
    assert!(
        error.contains("no token configured"),
        "unexpected error: {error}"
    );
    assert!(!error.contains("secret"));
}

#[cfg_attr(test, test)]
fn pki_issues_server_and_client_certificates() {
    let dir = temp_dir("pki");
    let ca = pki::init_ca("ca", &dir).unwrap();
    assert!(ca.key_path.exists());
    assert!(ca.cert_path.exists());
    assert_eq!(ca.fingerprint.split(':').count(), 32);

    // Default server SANs cover loopback by name and address.
    let server = pki::issue("server", "ca", pki::CertKind::Server, &[], &[], &dir).unwrap();
    let info = pki::show(&server.cert_path).unwrap();
    assert!(info.subject.contains("CN=server"));
    assert!(info.sans.iter().any(|san| san == "DNS:localhost"));
    assert!(info.sans.iter().any(|san| san == "IP:127.0.0.1"));
    assert!(info.sans.iter().any(|san| san == "IP:::1"));
    assert!(info.not_before.contains('T'), "RFC3339 expected");
    assert!(info.not_after.contains('T'), "RFC3339 expected");
    assert_eq!(info.fingerprint, server.fingerprint);

    // Explicit SANs replace the defaults; a path form of --ca works.
    let client = pki::issue(
        "client",
        ca.cert_path.to_str().unwrap(),
        pki::CertKind::Client,
        &["cli.lan".into()],
        &["192.0.2.10".parse().unwrap()],
        &dir,
    )
    .unwrap();
    let client_info = pki::show(&client.cert_path).unwrap();
    assert_eq!(
        client_info.sans,
        vec!["DNS:cli.lan".to_string(), "IP:192.0.2.10".to_string()]
    );

    let key_pem = std::fs::read_to_string(&server.key_path).unwrap();
    assert!(key_pem.contains("BEGIN PRIVATE KEY"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ca_key_mode = std::fs::metadata(&ca.key_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let leaf_key_mode = std::fs::metadata(&server.key_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(ca_key_mode, 0o600, "CA key must be 0600");
        assert_eq!(leaf_key_mode, 0o600, "leaf key must be 0600");
    }

    // Names cannot escape the directory, and nothing is overwritten.
    assert!(pki::init_ca("ca", &dir).is_err());
    assert!(pki::issue("server", "ca", pki::CertKind::Server, &[], &[], &dir).is_err());
    assert!(pki::issue("../escape", "ca", pki::CertKind::Client, &[], &[], &dir).is_err());
    assert!(pki::issue("missing", "nope", pki::CertKind::Client, &[], &[], &dir).is_err());
    assert!(pki::show(&dir.join("missing.crt")).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg_attr(test, test)]
fn https_health_agents_with_and_without_client_identity() {
    use screen_spy_server::config::ClientAuth;
    use screen_spy_server::tls::test_support::{generate, spawn};

    let dir = temp_dir("https");
    let pki = generate(&dir, &["localhost"]).unwrap();

    let required = spawn(
        Arc::new(screen_spy_server::Hub::new("secret".into())),
        pki.tls_config(ClientAuth::Required),
    );
    let required_url = format!("https://127.0.0.1:{}/", required.port());
    let identity = (&pki.client_cert, &pki.client_key);

    // CA + client identity: health and an authenticated API call succeed.
    let client = ApiClient::new(&tls_settings(
        required_url.clone(),
        Some("secret"),
        Some(pki.ca_cert.clone()),
        Some(identity),
    ))
    .unwrap();
    assert_eq!(client.get_public("/health").unwrap()["ok"], true);
    assert!(client.get_json("/api/agents").unwrap().is_array());

    // CA only under client_auth = required is a TLS/certificate failure, not
    // a 401, and the message names the CA/client identity as the culprit.
    let ca_only = ApiClient::new(&tls_settings(
        required_url.clone(),
        Some("secret"),
        Some(pki.ca_cert.clone()),
        None,
    ))
    .unwrap();
    let error = ca_only.get_public("/health").unwrap_err().to_string();
    assert!(
        error.contains("certificate/TLS error") || error.contains("TLS"),
        "expected a TLS error, got: {error}"
    );
    assert!(
        !error.contains("HTTP 401") && !error.contains("unauthorized"),
        "a TLS failure is not a 401: {error}"
    );
    assert!(
        error.contains("client identity") || error.contains("client-cert"),
        "the error should point at the client identity: {error}"
    );

    // A partial identity is refused by the builder itself.
    let partial = tls_settings(
        required_url,
        Some("secret"),
        Some(pki.ca_cert.clone()),
        None,
    );
    let partial = Settings {
        client_cert: Some(pki.client_cert.clone()),
        ..partial
    };
    let error = build_client(&partial).unwrap_err().to_string();
    assert!(error.contains("configured together"), "got: {error}");

    // client_auth = none: the CA is enough, no client identity needed.
    let none = spawn(
        Arc::new(screen_spy_server::Hub::new("secret".into())),
        pki.tls_config(ClientAuth::None),
    );
    let none_url = format!("https://127.0.0.1:{}/", none.port());
    let ca_only = ApiClient::new(&tls_settings(
        none_url.clone(),
        Some("secret"),
        Some(pki.ca_cert.clone()),
        None,
    ))
    .unwrap();
    assert_eq!(ca_only.get_public("/health").unwrap()["ok"], true);
    assert!(ca_only.get_json("/api/agents").unwrap().is_array());

    // client_auth = optional: both CA-only and CA + identity are accepted.
    let optional = spawn(
        Arc::new(screen_spy_server::Hub::new("secret".into())),
        pki.tls_config(ClientAuth::Optional),
    );
    let optional_url = format!("https://127.0.0.1:{}/", optional.port());
    let optional_ca_only = ApiClient::new(&tls_settings(
        optional_url.clone(),
        Some("secret"),
        Some(pki.ca_cert.clone()),
        None,
    ))
    .unwrap();
    assert_eq!(optional_ca_only.get_public("/health").unwrap()["ok"], true);
    let optional_identity = ApiClient::new(&tls_settings(
        optional_url,
        Some("secret"),
        Some(pki.ca_cert.clone()),
        Some(identity),
    ))
    .unwrap();
    assert_eq!(optional_identity.get_public("/health").unwrap()["ok"], true);

    // A different CA does not verify this server.
    let other = generate(&dir.join("other"), &["localhost"]).unwrap();
    let wrong = ApiClient::new(&tls_settings(
        none_url,
        Some("secret"),
        Some(other.ca_cert.clone()),
        None,
    ))
    .unwrap();
    let error = wrong.get_public("/health").unwrap_err().to_string();
    assert!(
        error.contains("certificate/TLS error") || error.contains("TLS"),
        "expected a TLS error, got: {error}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

pub(crate) fn cases() -> Vec<(&'static str, fn())> {
    vec![
        ("cli_parses_every_subcommand", cli_parses_every_subcommand),
        ("config_roundtrip", config_roundtrip),
        ("token_and_server_precedence", token_and_server_precedence),
        ("url_and_header_construction", url_and_header_construction),
        ("output_selection_and_writes", output_selection_and_writes),
        (
            "init_refuses_overwrite_without_force",
            init_refuses_overwrite_without_force,
        ),
        (
            "keygen_writes_private_key_and_parses_cert",
            keygen_writes_private_key_and_parses_cert,
        ),
        (
            "jpeg_dimensions_are_read_from_sof",
            jpeg_dimensions_are_read_from_sof,
        ),
        (
            "local_http_health_agents_and_wrong_token",
            local_http_health_agents_and_wrong_token,
        ),
        (
            "pki_issues_server_and_client_certificates",
            pki_issues_server_and_client_certificates,
        ),
        (
            "https_health_agents_with_and_without_client_identity",
            https_health_agents_with_and_without_client_identity,
        ),
    ]
}
