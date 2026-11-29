#![warn(clippy::all, clippy::nursery, clippy::pedantic)]

mod auth;
mod auth_vault;
mod batch;
mod cli;
mod config;
mod config_cli;
mod estimate;
mod grammar;
mod hints;
mod history;
mod input;
mod locked_file;
mod metadata;
mod navigation;
mod output;
mod prompt;
mod safe_read;
mod scan;
mod secret;
mod session;
mod shell_completion;
mod terminal;
mod transport;
mod worker;

#[cfg(test)]
mod integration_tests;

use std::io::{self, IsTerminal};
use std::time::Duration;

use clap::{CommandFactory, FromArgMatches, parser::ValueSource};
use cli::Options;
use session::Session;

fn main() {
    // CompleteEnv changes the environment before any runtime threads exist.
    clap_complete::CompleteEnv::with_factory(Options::command).complete();
    async_main();
}

#[tokio::main(flavor = "multi_thread", worker_threads = 1)]
async fn async_main() {
    let matches = Options::command().get_matches();
    let options = Options::from_arg_matches(&matches)
        .unwrap_or_else(|error| error.exit());
    let explicit_credentials = matches.value_source("password")
        == Some(ValueSource::CommandLine)
        || (matches.value_source("uri") == Some(ValueSource::CommandLine)
            && options.uri.as_ref().is_some_and(|uri| uri.contains('@')));
    if let Err(error) = run(&options, explicit_credentials).await {
        let message = error
            .downcast_ref::<redis::RedisError>()
            .map_or_else(|| error.to_string(), output::error_message);
        eprintln!("rmycli: {message}");
        std::process::exit(1);
    }
}

async fn run(
    options: &Options,
    explicit_credentials: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if options.batch.eval.is_none()
        && options
            .command
            .first()
            .is_some_and(|command| command == "config")
    {
        return config_cli::run(
            &options.command,
            options.settings.config.as_deref(),
            options.settings.no_config,
        );
    }
    let settings = config::Settings::load(
        options.settings.config.as_deref(),
        options.settings.no_config,
    )?;
    if options.batch.eval.is_none()
        && options
            .command
            .first()
            .is_some_and(|command| command == "auth")
    {
        return auth::run(
            &options.command,
            options.settings.no_config,
            options.settings.config.as_deref(),
        );
    }
    let mut config = options.config(&settings)?;
    if let Some(user) = &options.set_default_user {
        let store =
            auth::Store::discover(settings.save_auth, settings.encrypt_auth)?
                .ok_or("cannot locate the user config directory")?;
        store.set_default_user(config.info.addr(), user)?;
        println!("Default user set to '{}'", user.escape_default());
        return Ok(());
    }
    let args = batch::stdin_command(options)?;
    if !options.settings.no_config {
        config.auth_store =
            auth::Store::discover(settings.save_auth, settings.encrypt_auth)?;
        if let Some(store) = &config.auth_store {
            store.apply(&mut config.info).map_err(|error| {
                format!(
                    "cannot load auth file {}: {error}",
                    store.path.display()
                )
            })?;
        }
    }
    if explicit_credentials && !options.no_auth_warning && !options.askpass {
        eprintln!(
            "Warning: command-line passwords may be visible to other users. Prefer REDISCLI_AUTH or --askpass."
        );
    }
    let mut session = Session::open(config).await?;
    for notice in session.notices.drain(..) {
        eprintln!("{notice}");
    }
    if options.verbose {
        eprintln!(
            "Connected to {} (database {}, {:?})",
            session.config.info.addr(),
            session.config.info.redis_settings().db(),
            session.config.info.redis_settings().protocol()
        );
    }
    if options.batch.scan {
        batch::scan(&mut session, options).await?;
    } else if !args.is_empty() {
        batch::execute(&mut session, &args, options).await?;
    } else if io::stdin().is_terminal() && io::stdout().is_terminal() {
        terminal::run(session, terminal_options(options, settings))?;
    } else {
        loop {
            let mut line = String::new();
            if io::stdin().read_line(&mut line)? == 0 {
                break;
            }
            let line = line.strip_suffix('\n').map_or(line.as_str(), |line| {
                line.strip_suffix('\r').unwrap_or(line)
            });
            let parsed = input::parse(line);
            if let Some(error) = parsed.error {
                return Err(error.into());
            }
            let args = parsed
                .words
                .into_iter()
                .map(|word| word.bytes)
                .collect::<Vec<_>>();
            if !args.is_empty() {
                batch::execute(&mut session, &args, options).await?;
            }
        }
    }
    Ok(())
}

fn terminal_options(
    options: &Options,
    settings: config::Settings,
) -> terminal::Options {
    terminal::Options {
        limits: scan::Limits {
            threshold: options.completion_threshold,
            keys: options.scan_max_keys,
            bytes: options.scan_max_bytes,
            batches: options.scan_max_batches,
            time: Duration::from_millis(options.scan_ms),
        },
        reply_threshold: options.reply_threshold,
        yes: options.yes,
        history_per_server: settings.history_per_server,
        alternate_prefix: settings.alternate_prefix,
        safe_reads: settings.safe_reads,
        size_hints: settings.size_hints,
        size_hint_threshold: settings.size_hint_threshold,
        keys_hints: settings.keys_hints,
        tick_ms: settings.tick_ms,
        size_refresh: config::refresh_interval(settings.size_hint_refresh_ms),
        scan_refresh: config::refresh_interval(settings.scan_hint_refresh_ms),
        prompt: settings.prompt,
        theme: settings.theme,
        navigation: std::sync::Arc::new(navigation::Navigation {
            settings: settings.navigation,
            instances: settings.instances,
            resp: settings.resp,
        }),
    }
}
