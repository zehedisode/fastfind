#![allow(dead_code)]
#[cfg(unix)]
mod daemon;
mod edits;
mod engine;
mod fsutil;
mod install;
mod lsp;
mod mcp;
mod project;
mod symbols;
mod tools;

use anyhow::Result;
use std::env;
use std::path::PathBuf;

use crate::engine::Engine;

fn print_help() {
    println!(
        "FastFind (FF) {} - fast semantic code toolkit over LSP (MCP server)\n\nUSAGE:\n  fastfind [start-mcp-server] [--project <PATH>] [--project-from-cwd]\n  ff [start-mcp-server] [--project <PATH>] [--project-from-cwd]\n    (FF shortcut: identical to fastfind)\n  fastfind install\n    Install FastFind into global OpenCode config (~/.config/opencode)\n    as the mandatory MCP tool for all primary and subagents\n\nOPTIONS:\n  -p, --project <PATH>   Project directory to activate (default: current directory)\n      --project-from-cwd Use the current working directory as project\n  -V, --version          Print version\n  -h, --help             Print this help\n\nThe server speaks MCP over stdio (newline-delimited JSON-RPC).",
        env!("CARGO_PKG_VERSION")
    );
}

fn parse_args() -> Result<Option<PathBuf>> {
    let args: Vec<String> = env::args().skip(1).collect();
    let cwd = env::current_dir()?;
    let mut project: Option<PathBuf> = None;
    let mut from_cwd = false;
    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "-h" | "--help" => {
                print_help();
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("fastfind {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "start-mcp-server" | "mcp" | "serve" => {}
            "--project-from-cwd" => {
                from_cwd = true;
            }
            "-p" | "--project" => {
                i += 1;
                if i >= args.len() {
                    anyhow::bail!("Missing value for {a}");
                }
                project = Some(PathBuf::from(&args[i]));
            }
            s if s.starts_with("--project=") => {
                project = Some(PathBuf::from(s.trim_start_matches("--project=")));
            }
            // Accepted Serena CLI flags for drop-in compatibility.
            "--context" | "--mode" | "--add-mode" | "--language-backend" | "--agent-interface"
            | "--transport" | "--host" | "--port" | "--log-level" | "--tool-timeout" => {
                i += 1;
            }
            "--enable-web-dashboard"
            | "--open-web-dashboard"
            | "--headless"
            | "--trace-lsp-communication"
            | "--enable-gui-log-window" => {}
            other if other.starts_with('-') => {
                // Ignore unknown flags with a warning on stderr to keep stdout clean for MCP.
                eprintln!("fastfind: ignoring unknown option {other}");
            }
            _ => {}
        }
        i += 1;
    }
    if (project.is_none() || from_cwd) && project.is_none() {
        project = Some(cwd);
    }
    Ok(project)
}

#[tokio::main]
async fn main() {
    if std::env::args().nth(1).as_deref() == Some("install") {
        if let Err(e) = install::run() {
            eprintln!("fastfind: install failed: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    #[cfg(unix)]
    if std::env::args().nth(1).as_deref() == Some("__mcp-daemon") {
        if let Err(e) = daemon::run_daemon_from_args().await {
            eprintln!("fastfind: daemon error: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    let project = match parse_args() {
        Ok(Some(p)) => p,
        Ok(None) => {
            eprintln!("fastfind: no project directory given");
            std::process::exit(2);
        }
        Err(e) => {
            eprintln!("fastfind: {e}");
            std::process::exit(2);
        }
    };
    let cwd = match env::current_dir() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("fastfind: cannot determine current directory: {e}");
            std::process::exit(2);
        }
    };
    let abs_project = if project.is_absolute() {
        project.clone()
    } else {
        cwd.join(&project)
    };
    #[cfg(unix)]
    if let Some(stream) = daemon::connect_or_start(&abs_project).await {
        if let Err(e) = daemon::run_proxy(stream).await {
            eprintln!("fastfind: MCP proxy error: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    let _ = &abs_project;
    let engine = match Engine::new(&project, cwd) {
        Ok(en) => en,
        Err(e) => {
            eprintln!("fastfind: failed to initialize project: {e:#}");
            std::process::exit(1);
        }
    };
    let result = mcp::run_stdio(engine.clone()).await;
    engine.shutdown().await;
    if let Err(e) = result {
        eprintln!("fastfind: MCP server error: {e:#}");
        std::process::exit(1);
    }
}
