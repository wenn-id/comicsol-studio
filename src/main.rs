//! Loopback launcher and built-in zero-Python tooling for Comic Sol Studio.

use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

use comicsol_studio::api::{CONSOLE_PATH, build_app};
use comicsol_studio::auth::Login;
use comicsol_studio::config::{DEFAULT_PORT, PORT_VAR, StudioConfig};
use comicsol_studio::engine;
use comicsol_studio::shutdown::shutdown_signal;
use comicsol_studio::tooling::{landing, pages_build, pages_record};

#[derive(Debug, Parser)]
#[command(
    name = "comicsol-studio",
    version,
    about = "Run Comic Sol Studio for one creator on a loopback address."
)]
struct Cli {
    /// Absolute directory for Studio data (defaults to $COMICSOL_STUDIO_DATA_ROOT)
    #[arg(long)]
    data_root: Option<PathBuf>,

    /// Loopback port (defaults to $COMICSOL_STUDIO_PORT or 8766)
    #[arg(long)]
    port: Option<u16>,

    /// Set or reset the owner login interactively, then exit
    #[arg(long)]
    set_login: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Record a real Studio session for the GitHub Pages preview
    PagesRecord {
        #[arg(long)]
        sample: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Assemble the GitHub Pages preview site from a recording
    PagesBuild {
        #[arg(long)]
        recording: PathBuf,
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value = "/comicsol-studio/")]
        base: String,
    },
    /// Build the public Cloudflare Pages landing surface (no Studio console)
    BuildLanding {
        #[arg(long, default_value = "public_site")]
        out: PathBuf,
        #[arg(long, default_value = "https://studio.comicsol.com")]
        studio_origin: String,
    },
    /// Native zero-Python HTTP health probe for Docker HEALTHCHECK
    Healthcheck {
        #[arg(long)]
        port: Option<u16>,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(io::stderr)
        .init();

    let cli = Cli::parse();

    if let Some(cmd) = cli.command {
        return run_subcommand(cmd).await;
    }

    let config = match StudioConfig::from_process_env(cli.data_root, cli.port) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };

    if cli.set_login {
        return run_set_login(&config);
    }

    // Fail closed at startup if the pinned native comic-sol gateway is missing or incompatible.
    if let Err(err) = engine::verify_engine_ready() {
        eprintln!("error: {err}");
        return ExitCode::from(2);
    }

    let (router, state) = match build_app(config.clone(), None) {
        Ok(parts) => parts,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };

    let bind_addr = format!("{}:{}", config.host, config.port);
    let listener = match TcpListener::bind(&bind_addr).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("error: could not bind {bind_addr}: {err}");
            state.studio.close();
            return ExitCode::FAILURE;
        }
    };
    let actual_addr: SocketAddr = listener
        .local_addr()
        .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], config.port)));
    eprintln!(
        "Comic Sol Studio: http://{}:{}/",
        config.host,
        actual_addr.port()
    );
    eprintln!(
        "Console:          http://{}:{}{CONSOLE_PATH}/",
        config.host,
        actual_addr.port()
    );

    let serve_result = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await;

    state.studio.close();
    engine::close_all_clients();

    if let Err(err) = serve_result {
        eprintln!("error: server terminated unexpectedly: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run_set_login(config: &StudioConfig) -> ExitCode {
    print!("Username: ");
    let _ = io::stdout().flush();
    let mut username = String::new();
    if io::stdin().read_line(&mut username).is_err() {
        eprintln!("error: could not read username");
        return ExitCode::from(2);
    }
    let username = username.trim();

    let password = match rpassword::prompt_password("Password (at least 12 characters): ") {
        Ok(p) => p,
        Err(err) => {
            eprintln!("error: could not read password: {err}");
            return ExitCode::from(2);
        }
    };
    let confirm = match rpassword::prompt_password("Confirm password: ") {
        Ok(p) => p,
        Err(err) => {
            eprintln!("error: could not confirm password: {err}");
            return ExitCode::from(2);
        }
    };
    if password != confirm {
        eprintln!("error: Passwords do not match.");
        return ExitCode::from(2);
    }
    let login = match Login::open(&config.data_root) {
        Ok(l) => l,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };
    if let Err(err) = login.set_credentials(username, &password) {
        eprintln!("error: {err}");
        return ExitCode::from(2);
    }
    println!("Studio login saved. Existing sessions have been signed out.");
    ExitCode::SUCCESS
}

async fn run_subcommand(cmd: Commands) -> ExitCode {
    match cmd {
        Commands::PagesRecord { sample, out } => {
            match pages_record::record_pages_session(&sample, &out).await {
                Ok((steps, files)) => {
                    println!(
                        "Recorded {steps} steps and {files} files in {}",
                        out.display()
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::PagesBuild {
            recording,
            out,
            base,
        } => match pages_build::build_pages(&recording, &out, &base, None, None) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::BuildLanding { out, studio_origin } => {
            match landing::build_landing(&out, &studio_origin, None) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::Healthcheck { port } => {
            let resolved_port = port.unwrap_or_else(|| {
                std::env::var(PORT_VAR)
                    .ok()
                    .and_then(|v| v.trim().parse::<u16>().ok())
                    .unwrap_or(DEFAULT_PORT)
            });
            let url = format!("http://127.0.0.1:{resolved_port}/healthz");
            let client = match reqwest::Client::builder()
                .timeout(Duration::from_secs(4))
                .build()
            {
                Ok(c) => c,
                Err(_) => return ExitCode::FAILURE,
            };
            match client.get(&url).send().await {
                Ok(resp) if resp.status().is_success() => ExitCode::SUCCESS,
                _ => ExitCode::FAILURE,
            }
        }
    }
}
