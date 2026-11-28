//! `arcly-prototype` — an embedded arcly-stream origin used to gate whether
//! arcly-stream 0.8.3 is viable for screen-spy's live path.
//!
//! One `Engine` serves RTMP ingest and an RTSP server (egress *and* ANNOUNCE
//! ingest) on one cancellation token. A 250 ms supervisor watches the engine's
//! live stream registry and attaches exactly one HLS packager per live stream.
//! SIGINT/SIGTERM cancel the token; the process exits cleanly.

use std::collections::HashMap;
use std::error::Error;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arcly_prototype::Supervisor;
use arcly_stream::inbound::IngestContext;
use arcly_stream::packager::{HlsSegmenter, MpegTsMuxer};
use arcly_stream::prelude::*;
use arcly_stream::protocol::rtmp::RtmpHandler;
use arcly_stream::protocol::rtsp::RtspServer;
use arcly_stream::storage::FsStorage;
use arcly_stream::StreamId;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Everything the prototype needs from the command line.
struct Args {
    rtmp_bind: SocketAddr,
    rtsp_bind: SocketAddr,
    /// `None` means "create a per-PID directory under the system temp dir".
    hls_dir: Option<PathBuf>,
    seconds: Option<u64>,
    /// HMAC secret for `TokenAuthenticator` (publish gate) when set.
    token: Option<String>,
    /// With `--token`, print a signed publish token for `app/stream` and exit.
    mint_token: Option<String>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            rtmp_bind: SocketAddr::from(([127, 0, 0, 1], 1935)),
            rtsp_bind: SocketAddr::from(([127, 0, 0, 1], 8554)),
            hls_dir: None,
            seconds: None,
            token: None,
            mint_token: None,
        }
    }
}

const USAGE: &str = "\
arcly-prototype — embedded arcly-stream 0.8.3 RTMP/RTSP -> HLS origin

USAGE:
    arcly-prototype [OPTIONS]

OPTIONS:
    --rtmp-bind <ADDR>     RTMP listener (default 127.0.0.1:1935)
    --rtsp-bind <ADDR>     RTSP listener (default 127.0.0.1:8554)
    --hls-dir <DIR>        HLS output root (default: temp dir per PID)
    --seconds <N>          cancel and exit cleanly after N seconds
    --token <SECRET>       enable arcly TokenAuthenticator for publishes;
                           clients publish with ?token=<signed token>
    --mint-token <APP/ID>  with --token, print a 1-hour publish token and exit
    -h, --help             print this help
";

fn parse_args() -> std::result::Result<Args, Box<dyn Error>> {
    let mut args = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || -> std::result::Result<String, Box<dyn Error>> {
            it.next()
                .ok_or_else(|| format!("{flag} requires a value").into())
        };
        match flag.as_str() {
            "--rtmp-bind" => {
                args.rtmp_bind = value()?.parse().map_err(|e| {
                    format!("invalid --rtmp-bind value (expected host:port): {e}")
                })?
            }
            "--rtsp-bind" => {
                args.rtsp_bind = value()?.parse().map_err(|e| {
                    format!("invalid --rtsp-bind value (expected host:port): {e}")
                })?
            }
            "--hls-dir" => args.hls_dir = Some(PathBuf::from(value()?)),
            "--seconds" => {
                args.seconds = Some(
                    value()?
                        .parse()
                        .map_err(|e| format!("invalid --seconds value: {e}"))?,
                )
            }
            "--token" => args.token = Some(value()?),
            "--mint-token" => args.mint_token = Some(value()?),
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other:?}\n\n{USAGE}").into()),
        }
    }
    Ok(args)
}

fn default_hls_dir() -> PathBuf {
    std::env::temp_dir().join(format!("arcly-prototype-hls-{}", std::process::id()))
}

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = parse_args()?;

    // Optional signed-token mode. `--token` is the HMAC secret; minting uses
    // arcly's own TokenAuthenticator (no auth logic reimplemented here).
    let token_auth = args
        .token
        .as_ref()
        .map(|secret| TokenAuthenticator::new(secret.clone()));
    if let Some(target) = &args.mint_token {
        let auth = token_auth
            .as_ref()
            .ok_or("--mint-token requires --token <SECRET>")?;
        let (app, stream) = target
            .split_once('/')
            .ok_or("--mint-token expects <app>/<stream>")?;
        let expiry = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 3600;
        println!("{}", auth.sign(&StreamKey::new(app, stream), expiry));
        return Ok(());
    }

    let hls_dir = args.hls_dir.clone().unwrap_or_else(default_hls_dir);
    std::fs::create_dir_all(&hls_dir)?;

    let mut builder = Engine::builder().application(
        AppSpec::new("live")
            .gop_cache(120)
            .broadcast_capacity(4096),
    );
    if let Some(auth) = token_auth {
        builder = builder.authenticator(auth);
    }
    let engine = builder
        .protocol(RtmpHandler::new(args.rtmp_bind))
        .build();

    let shutdown = CancellationToken::new();

    // One OS-signal watcher for the whole process.
    {
        let token = shutdown.clone();
        tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            info!("shutdown signal received; cancelling");
            token.cancel();
        });
    }
    if let Some(seconds) = args.seconds {
        let token = shutdown.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            info!(seconds, "auto-exit timer elapsed; cancelling");
            token.cancel();
        });
    }

    // RTSP server runs alongside the RTMP worker registered on the engine.
    let rtsp = RtspServer::new(
        engine.clone(),
        IngestContext::new(engine.clone()),
        args.rtsp_bind,
    );
    let rtsp_shutdown = shutdown.clone();
    let rtsp_task = tokio::spawn(async move {
        let result = rtsp.run(rtsp_shutdown.clone()).await;
        if result.is_err() {
            // A bind/listener fault must tear the whole process down, not leave
            // the RTMP worker running alone.
            rtsp_shutdown.cancel();
        }
        result
    });

    let sup_task = tokio::spawn(supervise(engine.clone(), shutdown.clone(), hls_dir.clone()));

    info!(
        rtmp = %args.rtmp_bind,
        rtsp = %args.rtsp_bind,
        hls = %hls_dir.display(),
        "arcly prototype listening"
    );

    // This drives the RTMP worker and returns once shutdown cancels every
    // handler (or one handler fails, which cancels the shared token).
    let serve_result = engine.serve_registered(shutdown.clone()).await;
    shutdown.cancel();

    let rtsp_result = match rtsp_task.await {
        Ok(result) => result,
        Err(join) => return Err(format!("rtsp task panicked: {join}").into()),
    };
    // The supervisor observes the same token and drains its packagers.
    let _ = sup_task.await;

    serve_result?;
    rtsp_result?;
    info!("clean shutdown");
    Ok(())
}

/// Poll the engine's live registry and keep exactly one HLS packager per stream.
async fn supervise(engine: Arc<Engine>, shutdown: CancellationToken, hls_dir: PathBuf) {
    let mut supervisor = Supervisor::new("live");
    let mut tasks: HashMap<StreamId, JoinHandle<()>> = HashMap::new();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = tick.tick() => {
                // Tasks whose publisher went away (package_to returns when the
                // stream bus closes) are removed so a reconnect can respawn.
                let finished: Vec<StreamId> = tasks
                    .iter()
                    .filter(|(_, task)| task.is_finished())
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in &finished {
                    tasks.remove(id);
                }

                let live = engine.list_streams(supervisor.app()).unwrap_or_default();
                for id in supervisor.reconcile(&live, &finished) {
                    let key = supervisor.key_for(&id);
                    let Ok(handle) = engine.get_stream(&key) else {
                        // Publish ended between list_streams and get_stream.
                        supervisor.mark_finished(&id);
                        continue;
                    };
                    let dir = hls_dir.clone();
                    let token = shutdown.clone();
                    let stream_id = id.clone();
                    let prefix = format!("live/{}", stream_id.as_str());
                    let task = tokio::spawn(async move {
                        let mut packager = HlsSegmenter::new(
                            MpegTsMuxer::new(),
                            FsStorage::new(dir),
                            prefix,
                            2, // target segment seconds
                            5, // live window
                        );
                        info!(stream = %stream_id, "hls packager started");
                        match handle.package_to(&token, &mut packager).await {
                            Ok(()) => info!(stream = %stream_id, "hls packager finished"),
                            Err(e) => warn!(stream = %stream_id, error = %e, "hls packager error"),
                        }
                    });
                    tasks.insert(id, task);
                }
            }
        }
    }

    // Shutdown: the token is cancelled, so package_to flushes the final segment
    // and writes #EXT-X-ENDLIST. Bound the wait so a wedged task cannot hang us.
    for (_, task) in tasks {
        let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
    }
}

/// Resolve on SIGINT or, on Unix, SIGTERM.
async fn wait_for_shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            warn!(error = %e, "failed to install Ctrl-C handler");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                warn!(error = %e, "failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
