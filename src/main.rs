mod console;
mod daemon;
mod discover;
mod fetch;
mod log;
mod network;
mod pace;
mod power;
mod retry;
mod run_loop;
mod wake;

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use clap::{Args, Parser, Subcommand};

use crate::discover::Discovery;
use crate::fetch::{Fetcher, indent};
use crate::log::log;
use crate::pace::Pace;
use crate::retry::{Backoff, Outcome};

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
    /// Fetch all remotes of every repository periodically, more often the more often it's updated,
    /// and on waking, logging in, and unlocking, while on AC power and online
    Daemon {
        #[command(flatten)]
        fetch: FetchArgs,

        /// How long to wait, at least, after a repository's fetch completes before its next
        #[arg(long, default_value = "1m", value_parser = parse_duration)]
        min_interval: Duration,

        /// How long to wait, at most, after a repository's fetch completes before its next, however
        /// rarely it's updated
        #[arg(long, default_value = "6h", value_parser = parse_duration)]
        max_interval: Duration,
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

impl FetchArgs {
    /// Fetches every repository found, retrying each while that may help, and returns whether all
    /// succeeded.
    fn run(&self) -> bool {
        let started = Instant::now();
        let discovery = self.search.discover();
        let fetcher = self.fetcher();
        let fetched = thread::scope(|scope| {
            // Each has its own thread, so that none waits for another's retries.
            let fetches: Vec<_> = discovery
                .repos
                .iter()
                .map(|repo| scope.spawn(|| self.fetch_with_retries(&fetcher, &repo.workspace)))
                .collect();
            fetches
                .into_iter()
                .map(|fetch| fetch.join().unwrap())
                .filter(|outcome| *outcome == Outcome::Succeeded)
                .count()
        });
        log!(
            "fetched {} of {} repositories in {}s",
            fetched,
            discovery.repos.len(),
            started.elapsed().as_secs(),
        );
        discovery.errors.is_empty() && fetched == discovery.repos.len()
    }

    fn fetch_with_retries(&self, fetcher: &Fetcher, workspace: &Path) -> Outcome {
        let mut backoff = Backoff::new(self.retry_for);
        loop {
            let outcome = fetch(fetcher, workspace);
            if outcome == Outcome::Retryable
                && let Some(delay) = backoff.next_delay(workspace, SystemTime::now())
            {
                thread::sleep(delay);
            } else {
                return outcome;
            }
        }
    }

    fn fetcher(&self) -> Fetcher {
        Fetcher::new(self.jj.clone(), self.timeout, self.jobs)
    }
}

/// Fetches a repository, logging the result.
fn fetch(fetcher: &Fetcher, workspace: &Path) -> Outcome {
    match fetcher.fetch(workspace) {
        Ok(output) => {
            // Keep the log quiet when there's nothing new.
            if !output.trim_end().ends_with("\nNothing changed.") {
                log!("fetched {}{}", workspace.display(), indent(&output));
            }
            Outcome::Succeeded
        }
        Err(error) => {
            log!("couldn't fetch {}: {error}", workspace.display());
            if error.is_transient() {
                Outcome::Retryable
            } else {
                Outcome::Failed
            }
        }
    }
}

/// When a repository was last updated, latest first, or `None`, logging why, if that's unknown.
fn updates(fetcher: &Fetcher, workspace: &Path) -> Option<Vec<SystemTime>> {
    fetcher
        .updates(workspace)
        .inspect_err(|error| {
            log!(
                "couldn't tell when {} was updated: {error}",
                workspace.display()
            );
        })
        .ok()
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
        Command::Daemon {
            fetch: args,
            min_interval,
            max_interval,
        } => {
            let fetcher = args.fetcher();
            let error = daemon::run(
                Pace {
                    min_interval,
                    max_interval,
                },
                args.retry_for,
                move || {
                    let repos = args.search.discover().repos;
                    repos.into_iter().map(|repo| repo.workspace).collect()
                },
                move |workspace| (fetch(&fetcher, workspace), updates(&fetcher, workspace)),
            );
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
