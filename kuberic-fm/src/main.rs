use std::{
    io::{BufRead, Read, Write},
    path::PathBuf,
    process::ExitCode,
};

use anyhow::{ensure, Context, Result};
use clap::Parser;
use kuberic_fm::{Config, PairTermination, Status};
use tokio::signal::unix::{signal, SignalKind};

#[derive(Parser)]
#[command(
    version,
    about = "Process-only external FM for fube's fresh volatile 3/2 profile"
)]
struct Arguments {
    #[arg(long)]
    config: PathBuf,
    /// Read termination attestations from the trusted local supervisor's private pipe.
    #[arg(long)]
    pair_events_stdin: bool,
}

async fn shutdown() -> Result<()> {
    let mut term = signal(SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result.context("waiting for SIGINT"),
        result = term.recv() => result.context("SIGTERM stream closed"),
    }
}

fn report(status: &Status) -> Result<()> {
    let mut output = std::io::stdout().lock();
    serde_json::to_writer(
        &mut output,
        &serde_json::json!({
            "event": "status",
            "status": status,
        }),
    )?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}

fn read_termination(input: &mut impl BufRead) -> Result<Option<PairTermination>> {
    let mut bytes = Vec::new();
    if input.take(4097).read_until(b'\n', &mut bytes)? == 0 {
        return Ok(None);
    }
    ensure!(
        bytes.len() <= 4096 && bytes.ends_with(b"\n"),
        "invalid termination frame"
    );
    Ok(Some(serde_json::from_slice(&bytes)?))
}

async fn execute() -> Result<()> {
    let arguments = Arguments::parse();
    let config = Config::read(&arguments.config)?;
    let listener = tokio::net::TcpListener::bind(config.fm.address)
        .await
        .context("binding FM listener")?;
    if arguments.pair_events_stdin {
        let (sender, events) = tokio::sync::mpsc::channel(1);
        std::thread::Builder::new()
            .name("pair-events".into())
            .spawn(move || {
                let mut input = std::io::stdin().lock();
                while let Some(event) = read_termination(&mut input).transpose() {
                    if sender.blocking_send(event).is_err() {
                        break;
                    }
                }
            })?;
        kuberic_fm::run_with_pair_events(config, listener, shutdown(), events, report).await
    } else {
        kuberic_fm::run(config, listener, shutdown(), report).await
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match execute().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!(
                "{}",
                serde_json::json!({"event": "error", "error": format!("{error:#}")})
            );
            ExitCode::FAILURE
        }
    }
}
