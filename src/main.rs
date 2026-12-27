use anyhow::Result;
use clap::Parser;
use lazydb::cli::{Cli, Command, render_command};

fn main() -> Result<()> {
    let bridge = std::env::var("LAZYDB_DRAFT_BRIDGE").ok();
    if bridge.is_some() {
        // SAFETY: single-threaded process entry, before starting Tokio or any
        // other workers. Never pass the one-time credential to subprocesses.
        unsafe { std::env::remove_var("LAZYDB_DRAFT_BRIDGE") };
    }
    run(bridge)
}

#[tokio::main]
async fn run(bridge: Option<String>) -> Result<()> {
    lazydb::terminal::install_panic_hook();
    let cli = parse_cli();
    let Cli {
        config,
        profile,
        url,
        read_only,
        mouse,
        color,
        theme_file,
        icons,
        motion,
        confirm_execution,
        command,
    } = cli;

    if let Some(command) = command {
        match command {
            Command::SqlScope { dialect, cursor } => {
                use std::io::Read;
                let mut sql = String::new();
                std::io::stdin()
                    .take(8 * 1024 * 1024 + 1)
                    .read_to_string(&mut sql)?;
                let (start, end) = lazydb::cli::statement_range(&sql, cursor, &dialect)
                    .ok_or_else(|| anyhow::anyhow!("Select an explicit SQL range"))?;
                println!("[{start},{end}]");
            }
            Command::Agent { command } => {
                println!("{}", lazydb::agent::cli::run(command, config).await?);
            }
            Command::Connections { command, json } => {
                let command_name = command.name();
                match lazydb::connections::cli::run(config, url, profile, read_only, command, json)
                    .await
                {
                    Ok(output) => println!("{output}"),
                    Err(error) => {
                        let output =
                            lazydb::connections::cli::render_error(command_name, &error, json);
                        if json {
                            println!("{output}");
                        } else {
                            eprintln!("{output}");
                        }
                        std::process::exit(error.exit_code);
                    }
                }
            }
            Command::Data(args) => {
                let json = args.json;
                match lazydb::data_ops::cli::run(args, config, profile, read_only, url).await {
                    Ok(output) => {
                        println!("{}", output.text);
                        if output.exit_code != 0 {
                            std::process::exit(output.exit_code);
                        }
                    }
                    Err(error) => {
                        let output = lazydb::data_ops::cli::render_error(&error, json);
                        if json {
                            println!("{output}");
                        } else {
                            eprintln!("{output}");
                        }
                        std::process::exit(1);
                    }
                }
            }
            Command::Mcp { command } => match command {
                lazydb::cli::McpCommand::Serve {
                    transport,
                    listen,
                    project,
                    connection,
                    write_policy,
                    backup_dir,
                    restore_dir,
                    copy_dir,
                } => {
                    if transport == lazydb::cli::McpTransport::Http {
                        anyhow::ensure!(
                            config.is_none()
                                && profile.is_none()
                                && url.is_none()
                                && connection.is_none(),
                            "HTTP MCP uses only LAZYDB_DB_URL, without --config, --profile, --url or --connection"
                        );
                        anyhow::ensure!(
                            write_policy == lazydb::agent::policy::WritePolicy::Deny
                                && backup_dir.is_none()
                                && restore_dir.is_none()
                                && copy_dir.is_none(),
                            "HTTP MCP is read-only and does not support data operations"
                        );
                        let listen = listen.unwrap_or_else(|| ([127, 0, 0, 1], 8080).into());
                        return lazydb::agent::mcp::run_http(project.as_deref(), listen).await;
                    }
                    anyhow::ensure!(listen.is_none(), "--listen requires --transport http");
                    let dirs = lazydb::agent::mcp::DataOperationDirs {
                        backup: backup_dir,
                        restore: restore_dir,
                        copy: copy_dir,
                    };
                    let policy = if read_only {
                        lazydb::agent::policy::WritePolicy::Deny
                    } else {
                        write_policy
                    };
                    lazydb::agent::mcp::run_with_data_dirs(
                        project, connection, policy, config, dirs,
                    )
                    .await?;
                }
                lazydb::cli::McpCommand::Setup {
                    client,
                    scope,
                    client_config,
                    project,
                    dry_run,
                    yes,
                    json,
                    opencode_format,
                    opencode_bin,
                    server_bin,
                } => {
                    let output = lazydb::agent::setup::run_with_options(
                        lazydb::agent::setup::SetupOptions {
                            clients: client,
                            scope,
                            client_config,
                            project,
                            config,
                            dry_run,
                            yes,
                            json,
                            opencode_format: if opencode_format == "auto" {
                                None
                            } else {
                                Some(match opencode_format.as_str() {
                                    "v1" => lazydb::agent::OpenCodeFormat::V1,
                                    "v2" => lazydb::agent::OpenCodeFormat::V2,
                                    _ => anyhow::bail!("invalid OpenCode format"),
                                })
                            },
                            opencode_bin,
                            server_bin,
                        },
                    )?;
                    println!("{output}");
                }
                lazydb::cli::McpCommand::Doctor {
                    client,
                    client_config,
                    project,
                    probe,
                    json,
                    opencode_bin,
                } => {
                    let output = lazydb::agent::doctor::run_with_options(
                        client,
                        project,
                        client_config,
                        probe,
                        json,
                        opencode_bin,
                    )
                    .await?;
                    println!("{output}");
                }
            },
            Command::Lsp(args) => {
                if !args.stdio {
                    anyhow::bail!("the LSP server currently requires --stdio");
                }
                lazydb::lsp::run(args, config, profile).await?;
            }
            Command::Update(args) => println!("{}", lazydb::update::run(args, config).await?),
            Command::Uninstall(args) => {
                println!("{}", lazydb::uninstall::run(args, config).await?);
            }
            Command::MigrateHome(args) => println!("{}", lazydb::migration::run(args)?),
            command => println!("{}", render_command(&command)?),
        }
        return Ok(());
    }

    let cli = Cli {
        config,
        profile,
        url,
        read_only,
        command: None,
        mouse,
        color,
        theme_file,
        icons,
        motion,
        confirm_execution,
    };
    match lazydb::runtime::run_tui_with_drafts(cli, bridge).await? {
        lazydb::runtime::RunOutcome::Exit => Ok(()),
        lazydb::runtime::RunOutcome::Restart { executable } => {
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;

                let error = std::process::Command::new(executable)
                    .args(std::env::args_os().skip(1))
                    .exec();
                Err(error.into())
            }
            #[cfg(not(unix))]
            {
                let status = std::process::Command::new(executable)
                    .args(std::env::args_os().skip(1))
                    .status()?;
                if status.success() {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("restart process exited with {status}"))
                }
            }
        }
    }
}

fn parse_cli() -> Cli {
    let args = std::env::args_os().collect::<Vec<_>>();
    match Cli::try_parse_from(args.clone()) {
        Ok(cli) => cli,
        Err(parse_error) => {
            use clap::error::ErrorKind;
            if matches!(
                parse_error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                parse_error.exit();
            }
            if let Some(command) = connections_parse_command(&args) {
                let json = args.iter().any(|arg| arg == "--json");
                let error = lazydb::connections::cli::ConnectionCliError {
                    code: "invalid_arguments",
                    message: "Invalid connections command arguments.".to_owned(),
                    exit_code: 2,
                };
                let output = lazydb::connections::cli::render_error(command, &error, json);
                if json {
                    println!("{output}");
                } else {
                    eprintln!("{output}");
                }
                std::process::exit(2);
            }
            parse_error.exit()
        }
    }
}

fn connections_parse_command(args: &[std::ffi::OsString]) -> Option<&'static str> {
    let mut index = 1;
    while let Some(argument) = args.get(index).and_then(|argument| argument.to_str()) {
        if matches!(
            argument,
            "--config"
                | "--profile"
                | "--url"
                | "--mouse"
                | "--color"
                | "--theme-file"
                | "--icons"
                | "--motion"
                | "--confirm-execution"
        ) {
            index = index.saturating_add(2);
            continue;
        }
        if argument.starts_with('-') {
            index += 1;
            continue;
        }
        if argument != "connections" {
            return None;
        }
        let mut subcommand_index = index + 1;
        while args
            .get(subcommand_index)
            .and_then(|argument| argument.to_str())
            .is_some_and(|argument| argument.starts_with('-'))
        {
            subcommand_index += 1;
        }
        let Some(subcommand) = args.get(subcommand_index).and_then(|value| value.to_str()) else {
            return Some("connections");
        };
        return match subcommand {
            "add" => Some("connections.add"),
            "list" => Some("connections.list"),
            "show" => Some("connections.show"),
            "test" => Some("connections.test"),
            _ => Some("connections"),
        };
    }
    None
}
