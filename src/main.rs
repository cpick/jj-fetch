mod console;
mod daemon;
mod discover;
mod fetch;
mod log;
mod network;
mod power;
mod retry;
mod run_loop;
mod wake;

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use clap::{Args, Parser, Subcommand};

use crate::discover::Discovery;
use crate::fetch::{Fetcher, indent};
use crate::log::log;
use crate::retry::{Backoff, Outcome, Scope};

/// Fetch all remotes of every Jujutsu repository in a directory.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Fetch all remotes of every repository once
    Fetch(FetchArgs),
    /// Fetch all remotes of every repository periodically, and on waking, logging in, and
    /// unlocking, while on AC power and online
    Daemon {
        #[command(flatten)]
        fetch: FetchArgs,

        /// How long to wait after a fetch completes before the next
        #[arg(long, default_value = "15m", value_parser = parse_duration)]
        interval: Duration,
    },
    /// Print the current power source
    Power,
    /// List the repositories that would be fetched
    List(SearchArgs),
}

#[derive(Args)]
struct SearchArgs {
    /// Directories to search for Jujutsu repositories
    #[arg(required = true)]
    dirs: Vec<PathBuf>,

    /// How many levels of subdirectories to search below each directory
    #[arg(long, default_value_t = 3)]
    max_depth: usize,
}

#[derive(Args)]
struct FetchArgs {
    #[command(flatten)]
    search: SearchArgs,

    /// The `jj` executable to run
    #[arg(long, default_value = "jj")]
    jj: PathBuf,

    /// How many repositories to fetch at once
    #[arg(long, short, default_value = "4")]
    jobs: NonZeroUsize,

    /// How long to let a repository's fetch run before stopping it
    #[arg(long, default_value = "5m", value_parser = parse_duration)]
    timeout: Duration,

    /// How long to keep retrying repositories whose fetches fail for reasons that may pass, like
    /// network problems, or `0s` not to
    #[arg(long, default_value = "5m", value_parser = humantime::parse_duration)]
    retry_for: Duration,
}

/// Parses a positive, human-friendly duration, like `90s` or `1h 30m`.
fn parse_duration(s: &str) -> Result<Duration, String> {
    match humantime::parse_duration(s) {
        Ok(Duration::ZERO) => Err("must be longer than zero".to_owned()),
        Ok(duration) => Ok(duration),
        Err(error) => Err(error.to_string()),
    }
}

/// What's left of a fetch of every repository, after any retries so far.
#[derive(Default)]
struct Failures {
    /// Whether anything failed for a reason that retrying won't help.
    permanent: bool,
    /// The workspaces of the repositories that are worth retrying.
    retryable: Vec<PathBuf>,
}

impl FetchArgs {
    /// Fetches every repository found, retrying while that may help, and returns whether all
    /// succeeded.
    fn run(&self) -> bool {
        let mut failures = Failures::default();
        let mut backoff = Backoff::new(self.retry_for);
        let mut outcome = self.fetch(Scope::All, &mut failures);
        while outcome == Outcome::Retryable
            && let Some(delay) = backoff.next_delay(SystemTime::now())
        {
            thread::sleep(delay);
            outcome = self.fetch(Scope::Retryable, &mut failures);
        }
        outcome == Outcome::Succeeded
    }

    /// Fetches every repository found, or only those that `failures` says are worth retrying,
    /// logging the results and updating `failures`.
    fn fetch(&self, scope: Scope, failures: &mut Failures) -> Outcome {
        let started = Instant::now();
        let workspaces: Vec<PathBuf> = match scope {
            Scope::All => {
                let discovery = self.search.discover();
                failures.permanent = !discovery.errors.is_empty();
                discovery.repos.into_iter().map(|r| r.workspace).collect()
            }
            Scope::Retryable => std::mem::take(&mut failures.retryable),
        };
        let fetcher = Fetcher {
            jj: self.jj.clone(),
            timeout: self.timeout,
        };
        let failed = AtomicUsize::new(0);
        let retryable = Mutex::new(Vec::new());
        fetcher.fetch_all(&workspaces, self.jobs.get(), |workspace, result| {
            match result {
                // Keep the log quiet when there's nothing new.
                Ok(output) if output.trim_end().ends_with("\nNothing changed.") => {}
                Ok(output) => log!("fetched {}{}", workspace.display(), indent(&output)),
                Err(error) => {
                    failed.fetch_add(1, Ordering::Relaxed);
                    if error.is_transient() {
                        retryable.lock().unwrap().push(workspace.to_owned());
                    }
                    log!("couldn't fetch {}: {error}", workspace.display());
                }
            }
        });
        let failed = failed.into_inner();
        failures.retryable = retryable.into_inner().unwrap();
        failures.permanent |= failed > failures.retryable.len();
        log!(
            "fetched {} of {} repositories in {}s",
            workspaces.len() - failed,
            workspaces.len(),
            started.elapsed().as_secs(),
        );
        if !failures.retryable.is_empty() {
            Outcome::Retryable
        } else if failures.permanent {
            Outcome::Failed
        } else {
            Outcome::Succeeded
        }
    }
}

impl SearchArgs {
    /// Finds the repositories to fetch, logging any paths that couldn't be searched.
    fn discover(&self) -> Discovery {
        let discovery = discover::discover(&self.dirs, self.max_depth);
        for (path, error) in &discovery.errors {
            log!("couldn't search {}: {error}", path.display());
        }
        discovery
    }
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Fetch(fetch) => exit_code(fetch.run()),
        Command::Daemon { fetch, interval } => {
            let mut failures = Failures::default();
            let error = daemon::run(interval, fetch.retry_for, move |scope| {
                fetch.fetch(scope, &mut failures)
            });
            log!("couldn't watch for events: {error}");
            ExitCode::FAILURE
        }
        Command::Power => match power::current() {
            Ok(source) => {
                println!("{source}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                log!("{error}");
                ExitCode::FAILURE
            }
        },
        Command::List(search) => {
            let discovery = search.discover();
            for repo in &discovery.repos {
                println!("{}", repo.workspace.display());
            }
            exit_code(discovery.errors.is_empty())
        }
    }
}

fn exit_code(success: bool) -> ExitCode {
    if success {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn cli_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_positive_durations() {
        assert_eq!(parse_duration("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_duration("1h 30m"), Ok(Duration::from_secs(90 * 60)));
        assert!(parse_duration("0s").is_err());
        assert!(parse_duration("soon").is_err());
    }
}
