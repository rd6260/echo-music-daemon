mod api;
mod config;
mod db;
mod events;
mod integrations;
mod library;
mod lastfm_stats;
mod lyrics;
mod models;
mod player;
mod playlists;
mod process;
mod rules;
mod scrobble;
mod stats;
mod stats_details;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tokio::sync::mpsc;
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::events::{Event, EventBus};
use crate::library::Library;
use crate::library::covers::CoverStore;
use crate::library::scanner::Scanner;

#[derive(Parser)]
#[command(version, about = "A music daemon: local playback, streaming server, MPRIS, Discord and Last.fm")]
struct Cli {
    /// Config file (default: ~/.config/echo-music-daemon/config.jsonc, or config.json if only that exists)
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the daemon in the foreground (default).
    Run,
    /// Start the daemon in the background.
    Start,
    /// Stop the running daemon.
    Stop,
    /// Stop the daemon if it runs, then start it in the background.
    Restart,
    /// Show whether the daemon is running.
    Status,
    /// Update the library database. Asks the running daemon, or scans directly if none is running.
    Scan {
        /// Re-read every file instead of only new and changed ones.
        #[arg(long)]
        full: bool,
    },
    /// Write a config file with the default settings.
    InitConfig,
    /// List audio output devices.
    Devices,
    /// Print what the scanner reads from a file.
    Tags { file: PathBuf },
    /// Print the path of the current log file.
    Logs {
        /// Follow it instead (`tail -F`).
        #[arg(short, long)]
        follow: bool,
    },
}


fn main() -> Result<()> {
    // Must happen before any other thread exists: the tokio runtime and the
    // audio thread read the environment, and setting it while they run is unsound.
    label_audio_stream();
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(async_main())
}

/// Names the playback stream "Echo Music Daemon" when audio goes through ALSA
/// (no PipeWire, or a configured `audio.device`) instead of the sound server's
/// default ("ALSA Playback"). The PipeWire and PulseAudio ALSA plugins take
/// stream properties from these variables. Values the user already set win.
///
/// The native PipeWire output names itself and needs none of this.
fn label_audio_stream() {
    let name = player::OUTPUT_NAME;
    if std::env::var_os("PIPEWIRE_PROPS").is_none() {
        let props = format!(
            r#"{{ application.name = "{name}" node.description = "{name}" media.name = "{name}" node.name = "echo-music-daemon" media.role = "Music" application.icon-name = "audio-x-generic" }}"#
        );
        // SAFETY: called first thing in `main`, before any thread is spawned.
        unsafe { std::env::set_var("PIPEWIRE_PROPS", props) };
    }
    if std::env::var_os("PULSE_PROP").is_none() {
        let props = format!(r#"application.name="{name}" media.name="{name}" media.role="music""#);
        // SAFETY: as above.
        unsafe { std::env::set_var("PULSE_PROP", props) };
    }
}

/// Logs to stdout and, for the daemon, to a daily file in `log_dir` (the last
/// 7 kept). Keep the returned guard alive: it flushes the file on drop.
fn init_logging(log_dir: Option<&Path>) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use std::io::IsTerminal;
    use tracing_appender::rolling::{Builder, Rotation};
    use tracing_subscriber::prelude::*;

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("info,sqlx=warn,zbus=warn,symphonia=error,symphonia_bundle_mp3=error,lofty=error")
    });
    let stdout = tracing_subscriber::fmt::layer().with_ansi(std::io::stdout().is_terminal());
    let appender = log_dir.map(|dir| {
        std::fs::create_dir_all(dir)?;
        Builder::new()
            .rotation(Rotation::DAILY)
            .filename_prefix(process::LOG_PREFIX)
            .filename_suffix("log")
            .max_log_files(7)
            .build(dir)
            .map_err(std::io::Error::other)
    });
    let (file, guard, file_error) = match appender {
        Some(Ok(appender)) => {
            let (writer, guard) = tracing_appender::non_blocking(appender);
            (Some(tracing_subscriber::fmt::layer().with_ansi(false).with_writer(writer)), Some(guard), None)
        }
        Some(Err(e)) => (None, None, Some(e)),
        None => (None, None, None),
    };
    tracing_subscriber::registry().with(filter).with(stdout).with(file).init();
    if let (Some(e), Some(dir)) = (file_error, log_dir) {
        tracing::warn!("not writing a log file to {}: {e}", dir.display());
    }

    // A panicking background task otherwise dies with only a line on stderr.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        default_hook(info);
    }));
    guard
}

async fn async_main() -> Result<()> {
    let cli = Cli::parse();
    let config_path = cli.config.clone().unwrap_or_else(Config::default_path);
    let command = cli.command.unwrap_or(Command::Run);
    // The daemon's logging starts once its config (and log_dir) is known.
    if !matches!(command, Command::Run) {
        init_logging(None);
    }

    match command {
        Command::InitConfig => {
            Config::write_default(&config_path)?;
            println!("wrote {}", config_path.display());
            Ok(())
        }
        Command::Devices => {
            for d in player::list_devices() {
                println!("{d}");
            }
            Ok(())
        }
        Command::Tags { file } => {
            let mut t = library::tags::read(&file, true)?;
            let pic = t.picture.take().map(|p| p.len());
            println!("{t:#?}\npicture bytes: {pic:?}");
            if let Some(l) = &t.lyrics {
                println!("lyrics synced: {}", lyrics::looks_synced(l));
            }
            Ok(())
        }
        Command::Scan { full } => {
            let config = Config::load(&config_path)?;
            scan_command(config, full).await
        }
        Command::Logs { follow } => {
            let config = Config::load(&config_path)?;
            let Some(path) = process::latest_log(&config.log_dir) else {
                anyhow::bail!("no log files in {}", config.log_dir.display());
            };
            if follow {
                std::process::Command::new("tail").arg("-F").arg(&path).status().context("running tail")?;
            } else {
                println!("{}", path.display());
            }
            Ok(())
        }
        Command::Start => process::start(&config_path, &Config::load(&config_path)?).await,
        Command::Stop => process::stop(&config_path).await.map(|_| ()),
        Command::Restart => {
            let config = Config::load(&config_path)?;
            process::stop(&config_path).await?;
            process::start(&config_path, &config).await
        }
        Command::Status => {
            if !process::status(&config_path, &Config::load(&config_path)?) {
                // Like `systemctl status`: scripts can test for "not running".
                std::process::exit(3);
            }
            Ok(())
        }
        Command::Run => {
            // Start with every setting spelled out, ready to edit.
            let created = (!config_path.exists()).then(|| Config::write_default(&config_path));
            let config = Config::load(&config_path)?;
            let _log_guard = init_logging(Some(&config.log_dir));
            let _pid_file = process::PidFile::acquire(&process::pid_path(&config_path))
                .inspect_err(|e| tracing::error!("{e:#}"))?;
            match created {
                Some(Ok(())) => tracing::info!(
                    "created {} with the default settings; edit it (at least music_dir) and restart",
                    config_path.display()
                ),
                Some(Err(e)) => tracing::warn!("could not create {}: {e:#}; using the defaults", config_path.display()),
                None => {}
            }
            tracing::info!("logging to {}", config.log_dir.display());
            // In the background stderr goes nowhere: the log must say why it stopped.
            run(Arc::new(config)).await.inspect_err(|e| tracing::error!("{e:#}"))
        }
    }
}

struct Core {
    db: db::Db,
    events: EventBus,
    covers: Arc<CoverStore>,
    library: Library,
    scanner: Arc<Scanner>,
}

async fn open_core(config: &Config) -> Result<Core> {
    std::fs::create_dir_all(&config.data_dir)
        .with_context(|| format!("creating {}", config.data_dir.display()))?;
    std::fs::create_dir_all(config.covers_dir())?;
    let db = db::open(&config.data_dir.join("library.db")).await?;
    let events = EventBus::new();
    let covers = Arc::new(CoverStore::new(config.covers_dir()));
    let library = Library::new(db.clone());
    let scanner = Arc::new(Scanner::new(db.clone(), config.music_dir.clone(), covers.clone(), events.clone()));
    Ok(Core { db, events, covers, library, scanner })
}

async fn run(config: Arc<Config>) -> Result<()> {
    let Core { db, events, covers, library, scanner } = open_core(&config).await?;
    tracing::info!("music directory: {}", config.music_dir.display());
    tracing::info!("data directory: {}", config.data_dir.display());

    let scrobbler = scrobble::Scrobbler::new(db.clone(), config.clone(), events.clone());
    let (sessions_tx, sessions_rx) = mpsc::unbounded_channel();
    scrobbler.start(sessions_rx);

    let player = player::start(config.clone(), db.clone(), library.clone(), events.clone(), sessions_tx);

    // Refresh queued tracks after library updates.
    {
        let player = player.clone();
        let mut rx = events.subscribe();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(Event::Library) => player.library_changed().await,
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
        });
    }

    start_rule_playlists(playlists::Playlists::new(db.clone()), events.clone());

    if config.mpris.enabled {
        integrations::mpris::start(player.clone(), covers.clone(), config.name.clone());
    }
    if config.discord.enabled {
        integrations::discord::start(player.clone(), &config);
    }
    if config.scan_on_startup {
        scanner.start(false);
    }

    let state = api::AppState {
        config: config.clone(),
        db: db.clone(),
        library,
        playlists: playlists::Playlists::new(db.clone()),
        scanner,
        player: player.clone(),
        scrobbler,
        covers,
        events,
    };
    let app = api::router(state);
    let listener = tokio::net::TcpListener::bind(&config.bind)
        .await
        .with_context(|| format!("binding {}", config.bind))?;
    tracing::info!("listening on http://{}", config.bind);
    if config.auth_token.is_none() && !config.bind.starts_with("127.") && !config.bind.starts_with("localhost") {
        tracing::warn!("no auth_token set: anyone who can reach {} controls the daemon", config.bind);
    }

    axum::serve(listener, app).with_graceful_shutdown(shutdown_signal()).await?;
    tracing::info!("shutting down");
    player.shutdown().await;
    db.close().await;
    Ok(())
}

/// Keeps rule-based playlists up to date: after library updates, favourite
/// and play changes (for rules that use them), and hourly for rules like
/// "added in the last 30 days".
fn start_rule_playlists(playlists: playlists::Playlists, events: EventBus) {
    use playlists::Trigger;
    let mut rx = events.subscribe();
    tokio::spawn(async move {
        let refresh = async |trigger: Trigger| match playlists.refresh(trigger).await {
            Ok(true) => events.send(Event::Playlists),
            Ok(false) => {}
            Err(e) => tracing::warn!("updating rule-based playlists: {e:#}"),
        };
        // Catch up with whatever changed while the daemon was stopped.
        refresh(Trigger::Library).await;
        let mut clock = tokio::time::interval(std::time::Duration::from_secs(3600));
        clock.tick().await;
        loop {
            tokio::select! {
                ev = rx.recv() => match ev {
                    Ok(Event::Library) => refresh(Trigger::Library).await,
                    Ok(Event::Favorites) => refresh(Trigger::Favorites).await,
                    Ok(Event::Scrobbles) => refresh(Trigger::Plays).await,
                    Ok(_) => {}
                    // Missed events: start over.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => refresh(Trigger::Library).await,
                    Err(_) => break,
                },
                _ = clock.tick() => refresh(Trigger::Clock).await,
            }
        }
    });
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
}

/// `scan`: trigger the running daemon, or scan in-process if it is not running.
async fn scan_command(config: Config, full: bool) -> Result<()> {
    let port = config.bind.rsplit(':').next().unwrap_or("6681");
    let url = format!("http://127.0.0.1:{port}/api/library/scan");
    let client = reqwest::Client::new();
    let mut req = client.post(&url).json(&serde_json::json!({ "full": full }));
    if let Some(t) = &config.auth_token {
        req = req.bearer_auth(t);
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let body: serde_json::Value = resp.json().await.unwrap_or_default();
            if !status.is_success() {
                anyhow::bail!("daemon answered {status}: {body}");
            }
            if body["started"].as_bool() == Some(true) {
                println!("scan started by the running daemon");
            } else {
                println!("a scan is already running");
            }
            Ok(())
        }
        Err(e) if e.is_connect() => {
            println!("daemon not running, scanning directly");
            let core = open_core(&config).await?;
            let mut rx = core.events.subscribe();
            core.scanner.start(full);
            loop {
                match rx.recv().await {
                    Ok(Event::Scan(st)) if !st.running && st.finished_at.is_some() => {
                        println!(
                            "done: {} added, {} updated, {} moved, {} removed, {} errors",
                            st.added, st.updated, st.moved, st.removed, st.errors
                        );
                        if let Some(err) = st.error {
                            anyhow::bail!(err);
                        }
                        break;
                    }
                    Ok(Event::Scan(st)) => {
                        if st.total > 0 {
                            eprint!("\r{}/{}", st.processed, st.total);
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
            eprintln!();
            core.db.close().await;
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}
