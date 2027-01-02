#![allow(unused_assignments)]

mod ai;
mod audio;
mod config;
mod context;
mod corrections;
mod daemon;
mod dbus;
mod dictionary;
mod history;
mod hotkey;
mod input;
mod ipc;
mod meeting;
mod memory;
#[cfg(feature = "gui")]
mod models;
mod portal;
mod portal_token;
mod recognition;
mod sound;
mod timefmt;
#[cfg(feature = "gui")]
mod ui;
mod vad;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "koe", about = "Ubuntu voice input system", version)]
struct Cli {
    /// Disable context awareness (don't send window title/app name to AI)
    #[arg(long)]
    no_context: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Open the settings window
    Settings,
    /// Manage meeting transcription sessions and saved Markdown transcripts
    Meeting {
        #[command(subcommand)]
        action: MeetingCommands,
    },
}

#[derive(Subcommand)]
enum MeetingCommands {
    /// Start recording and transcribing a meeting via the running daemon
    Start {
        /// Optional meeting title
        #[arg(long)]
        title: Option<String>,
        /// Optional source application name (e.g. google-chrome, zoom)
        #[arg(long)]
        app: Option<String>,
    },
    /// Stop the active meeting session and save the final Markdown transcript
    Stop {
        /// Print only the saved Markdown file path
        #[arg(long)]
        path: bool,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Show the current meeting recording status
    Status {
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// List saved meeting Markdown transcripts (works even when daemon is stopped)
    List {
        /// Maximum number of meetings to list
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
    /// Show the most recent saved meeting transcript
    Latest {
        /// Print only the Markdown file path (for piping into coding agents)
        #[arg(long)]
        path: bool,
        /// Output metadata JSON
        #[arg(long)]
        json: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    // Initialize logging
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    match cli.command {
        None => {
            // Default: run daemon
            tracing::info!("koe - Ubuntu Voice Input System starting...");
            let mut config = config::Config::load().context("loading config")?;
            #[cfg(feature = "gui")]
            if models::needs_setup(&config) && ui::has_display() {
                tracing::info!("No speech model yet; opening the setup window");
                if ui::run_setup() {
                    return Err(restart());
                }
                return Ok(());
            }
            // CLI --no-context overrides config
            if cli.no_context {
                config.ai.context_enabled = false;
            }
            tracing::info!(
                "Config loaded: recognition={:?}, ai={:?}",
                config.recognition.engine,
                config.ai.engine
            );
            daemon::run_daemon(config, cli.no_context).await?;
        }
        Some(Commands::Settings) => {
            #[cfg(feature = "gui")]
            {
                ui::run_settings();
            }
            #[cfg(not(feature = "gui"))]
            {
                anyhow::bail!("GUI support not compiled. Rebuild with: cargo build --features gui");
            }
        }
        Some(Commands::Meeting { action }) => {
            run_meeting_command(action)?;
        }
    }

    Ok(())
}

/// Replace the setup process with a fresh daemon. GTK is bound to the thread
/// that ran the setup window, and the daemon starts it on another one. Keeping
/// the PID also keeps systemd and the desktop portals attached to Koe.
///
/// Only returns when the restart failed.
#[cfg(feature = "gui")]
fn restart() -> anyhow::Error {
    use std::os::unix::process::CommandExt;
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => return anyhow::Error::new(e).context("finding the koe executable"),
    };
    let error = std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .exec();
    anyhow::Error::new(error).context("starting koe after the setup")
}

fn run_meeting_command(action: MeetingCommands) -> Result<()> {
    match action {
        MeetingCommands::Start { title, app } => {
            let resp = ipc::client::send_request(&ipc::IpcRequest::MeetingStart {
                title,
                source_app: app,
            })?;
            match resp {
                ipc::IpcResponse::MeetingStarted { id, title } => {
                    println!("Meeting started: {} ({})", title, id);
                }
                ipc::IpcResponse::Error { message } => {
                    anyhow::bail!("failed to start meeting: {}", message);
                }
                other => anyhow::bail!("unexpected daemon response: {:?}", other),
            }
        }
        MeetingCommands::Stop { path, json } => {
            let resp = ipc::client::send_request(&ipc::IpcRequest::MeetingStop)?;
            match resp {
                ipc::IpcResponse::MeetingStopped {
                    id,
                    markdown_path,
                    segment_count,
                    duration_sec,
                    incomplete,
                } => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "id": id,
                                "markdown_path": markdown_path,
                                "segment_count": segment_count,
                                "duration_sec": duration_sec,
                                "incomplete": incomplete,
                            }))?
                        );
                    } else if path {
                        println!("{}", markdown_path);
                    } else if incomplete {
                        println!(
                            "Saved partial meeting ({} segments, {}s; incomplete): {}",
                            segment_count, duration_sec, markdown_path
                        );
                    } else {
                        println!(
                            "Saved meeting ({} segments, {}s): {}",
                            segment_count, duration_sec, markdown_path
                        );
                    }
                }
                ipc::IpcResponse::Error { message } => {
                    anyhow::bail!("failed to stop meeting: {}", message);
                }
                other => anyhow::bail!("unexpected daemon response: {:?}", other),
            }
        }
        MeetingCommands::Status { json } => {
            let resp = ipc::client::send_request(&ipc::IpcRequest::MeetingStatus)?;
            match resp {
                ipc::IpcResponse::MeetingStatus {
                    active,
                    id,
                    title,
                    source_app,
                    elapsed_sec,
                    segment_count,
                } => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "active": active,
                                "id": id,
                                "title": title,
                                "source_app": source_app,
                                "elapsed_sec": elapsed_sec,
                                "segment_count": segment_count,
                            }))?
                        );
                    } else if active {
                        println!(
                            "Recording meeting: {} [{}] ({}s, {} segments)",
                            title.unwrap_or_default(),
                            source_app.unwrap_or_default(),
                            elapsed_sec,
                            segment_count
                        );
                    } else {
                        println!("No active meeting recording.");
                    }
                }
                ipc::IpcResponse::Error { message } => {
                    anyhow::bail!("daemon error: {}", message);
                }
                other => anyhow::bail!("unexpected daemon response: {:?}", other),
            }
        }
        MeetingCommands::List { limit, json } => {
            let config = config::Config::load().context("loading config")?;
            let meetings = meeting::list_meetings(&config.meeting_output_dir(), Some(limit))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&meetings)?);
            } else if meetings.is_empty() {
                println!(
                    "No saved meetings in {}",
                    config.meeting_output_dir().display()
                );
            } else {
                for m in meetings {
                    println!(
                        "{}\t{}\t{}s\t{} segs\t{}",
                        m.started_at,
                        m.title,
                        m.duration_sec,
                        m.segment_count,
                        m.path.display()
                    );
                }
            }
        }
        MeetingCommands::Latest { path, json } => {
            let config = config::Config::load().context("loading config")?;
            let Some(m) = meeting::latest_meeting(&config.meeting_output_dir())? else {
                anyhow::bail!(
                    "no saved meetings found in {}",
                    config.meeting_output_dir().display()
                );
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&m)?);
            } else if path {
                println!("{}", m.path.display());
            } else {
                let content = std::fs::read_to_string(&m.path)
                    .with_context(|| format!("reading {}", m.path.display()))?;
                print!("{}", content);
            }
        }
    }
    Ok(())
}
