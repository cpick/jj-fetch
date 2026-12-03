//! Running `jj git fetch` in repositories.

use std::fmt;
use std::io::{self, Read};
use std::num::NonZeroUsize;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// How often to check whether a fetch has finished.
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long a timed-out fetch gets to clean up after `SIGTERM` before it's killed.
const TERMINATION_GRACE: Duration = Duration::from_secs(5);
/// How long to wait for output after a fetch exits, in case it left a process holding the pipe.
const OUTPUT_GRACE: Duration = Duration::from_secs(2);

/// How many of a repository's latest updates to report.
const MAX_UPDATES: usize = 10;
/// Prints when each of a repository's operations, except the root, ended, and its description.
const OPERATION_TEMPLATE: &str =
    r#"if(!root, self.time().end().format("%s") ++ " " ++ description.first_line() ++ "\n")"#;
/// How the descriptions start of operations that fetched something. Fetches that change nothing
/// aren't recorded as operations.
const FETCH_DESCRIPTION: &str = "fetch from git remote";

/// What `git`, its HTTP library (curl), and `ssh` say, in lowercase, about failures that may pass.
///
/// They're specific enough not to match part of a URL or the name of a bookmark.
const TRANSIENT: &[&str] = &[
    // Finding and connecting to the server.
    "could not resolve host",
    "couldn't resolve host",
    "temporary failure in name resolution",
    "failed to connect to",
    "could not connect to server",
    "couldn't connect to server",
    "unable to connect to",
    "ssh: connect to host",
    "connection refused",
    "network is unreachable",
    "network is down",
    "no route to host",
    // Losing the connection.
    "connection timed out",
    "operation timed out",
    "operation too slow",
    "ssl connection timeout",
    "connection reset",
    "connection was reset",
    "connection closed by",
    "closed by remote host",
    "broken pipe",
    "recv failure",
    "send failure",
    "ssl_error_syscall",
    "unexpected eof while reading",
    "empty reply from server",
    "was not closed cleanly",
    "transfer closed with",
    "early eof",
    "unexpected disconnect",
    "the remote end hung up unexpectedly",
    // The server being overloaded or broken: HTTP 408, 429, and 5xx.
    "returned error: 408",
    "returned error: 429",
    "returned error: 5",
    // Another process, like the user's own fetch, using the repository.
    "another git process seems to be running",
    ".lock': file exists",
    // The system being short of processes or memory.
    "resource temporarily unavailable",
    "cannot allocate memory",
];

/// What they say, in lowercase, about failures that won't pass, but that can also make the server
/// hang up, which would otherwise look transient.
const PERMANENT: &[&str] = &[
    "permission denied",
    "access denied",
    "authentication failed",
    "too many authentication failures",
    "host key verification failed",
    "repository not found",
    "returned error: 401",
    "returned error: 403",
    "returned error: 404",
];

/// Runs `jj git fetch` for all remotes of repositories, a limited number at a time.
pub struct Fetcher {
    /// The `jj` executable.
    jj: PathBuf,
    /// How long a fetch may take before it's stopped.
    timeout: Duration,
    /// How many more fetches may run now.
    free_jobs: Mutex<usize>,
    job_freed: Condvar,
}

/// Why a fetch failed.
#[derive(Debug)]
pub enum FetchError {
    Spawn(io::Error),
    Wait(io::Error),
    Exit { status: ExitStatus, output: String },
    Timeout { output: String },
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FetchError::Spawn(error) => write!(f, "couldn't run jj: {error}"),
            FetchError::Wait(error) => write!(f, "couldn't wait for jj: {error}"),
            FetchError::Exit { status, output } => write!(f, "jj {status}{}", indent(output)),
            FetchError::Timeout { output } => write!(f, "timed out{}", indent(output)),
        }
    }
}

impl std::error::Error for FetchError {}

impl FetchError {
    /// Whether the fetch failed for a reason that may pass, so that it's worth retrying.
    ///
    /// Failures that aren't recognized are taken to be permanent.
    pub fn is_transient(&self) -> bool {
        match self {
            // The system is short of processes or memory.
            FetchError::Spawn(error) | FetchError::Wait(error) => matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::OutOfMemory
            ),
            FetchError::Exit { output, .. } => {
                let output = output.to_lowercase();
                let mentions = |messages: &[&str]| messages.iter().any(|m| output.contains(m));
                mentions(TRANSIENT) && !mentions(PERMANENT)
            }
            FetchError::Timeout { .. } => true,
        }
    }
}

/// Formats command output to follow a log message, one indented line per line of output.
pub fn indent(output: &str) -> String {
    output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| format!("\n    {line}"))
        .collect()
}

impl Fetcher {
    /// Runs `jj`, for up to `timeout` each time, in up to `jobs` repositories at once.
    pub fn new(jj: PathBuf, timeout: Duration, jobs: NonZeroUsize) -> Self {
        Fetcher {
            jj,
            timeout,
            free_jobs: Mutex::new(jobs.get()),
            job_freed: Condvar::new(),
        }
    }

    /// Fetches the bookmarks of all remotes of the repository with a workspace at `workspace`,
    /// returning jj's output. Waits first if too many other threads are fetching.
    ///
    /// The working copy is neither snapshotted nor updated, so the fetch can't interfere with
    /// edits in progress.
    pub fn fetch(&self, workspace: &Path) -> Result<String, FetchError> {
        let free_jobs = self.free_jobs.lock().unwrap();
        *self
            .job_freed
            .wait_while(free_jobs, |free| *free == 0)
            .unwrap() -= 1;
        let result = self.run_jj(workspace, &["git", "fetch", "--all-remotes"]);
        *self.free_jobs.lock().unwrap() += 1;
        self.job_freed.notify_one();
        result
    }

    /// When fetches of the repository with a workspace at `workspace`, whether by `jj-fetch` or the
    /// user, last found updates, latest first, according to its operation log.
    ///
    /// Its creation counts as one, since it may not have been fetched since.
    pub fn updates(&self, workspace: &Path) -> Result<Vec<SystemTime>, FetchError> {
        let args = ["op", "log", "--no-graph", "--template", OPERATION_TEMPLATE];
        Ok(parse_updates(&self.run_jj(workspace, &args)?))
    }

    /// Runs `jj` with `args`, returning its output.
    fn run_jj(&self, workspace: &Path, args: &[&str]) -> Result<String, FetchError> {
        let (reader, writer) = io::pipe().map_err(FetchError::Spawn)?;
        let mut command = Command::new(&self.jj);
        command
            .arg("--repository")
            .arg(workspace)
            .args(["--ignore-working-copy", "--no-pager", "--color=never"])
            .args(args)
            // Fail rather than wait for credentials that nobody is there to type.
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(writer.try_clone().map_err(FetchError::Spawn)?)
            .stderr(writer)
            // Its own process group, so a timeout can stop the `git` and `ssh` it runs, too.
            .process_group(0);
        let mut child = command.spawn().map_err(FetchError::Spawn)?;
        // Close our copies of the pipe's write end, so reading sees EOF once jj exits.
        drop(command);
        let output = read_in_background(reader);

        let deadline = Instant::now() + self.timeout;
        loop {
            if let Some(status) = child.try_wait().map_err(FetchError::Wait)? {
                let output = output_from(&output);
                return if status.success() {
                    Ok(output)
                } else {
                    Err(FetchError::Exit { status, output })
                };
            }
            if Instant::now() >= deadline {
                stop(&mut child).map_err(FetchError::Wait)?;
                return Err(FetchError::Timeout {
                    output: output_from(&output),
                });
            }
            thread::sleep(POLL_INTERVAL);
        }
    }
}

/// Finds updates in operations printed by `OPERATION_TEMPLATE`, skipping anything else, like warnings.
fn parse_updates(operations: &str) -> Vec<SystemTime> {
    let mut operations = operations
        .lines()
        .filter_map(|line| {
            let (time, description) = line.split_once(' ')?;
            let time = SystemTime::UNIX_EPOCH + Duration::from_secs(time.parse().ok()?);
            Some((time, description))
        })
        .peekable();
    let mut updates = Vec::new();
    while updates.len() < MAX_UPDATES
        && let Some((time, description)) = operations.next()
    {
        let is_creation = operations.peek().is_none();
        if is_creation || description.starts_with(FETCH_DESCRIPTION) {
            updates.push(time);
        }
    }
    updates
}

fn read_in_background(mut reader: io::PipeReader) -> Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut output = Vec::new();
        let _ = reader.read_to_end(&mut output);
        let _ = sender.send(output);
    });
    receiver
}

fn output_from(receiver: &Receiver<Vec<u8>>) -> String {
    receiver
        .recv_timeout(OUTPUT_GRACE)
        .map(|output| String::from_utf8_lossy(&output).into_owned())
        .unwrap_or_default()
}

/// Stops `child`'s process group: politely at first, so `git` can remove its lock files, and then
/// forcefully.
fn stop(child: &mut Child) -> io::Result<()> {
    signal_group(child, libc::SIGTERM);
    let deadline = Instant::now() + TERMINATION_GRACE;
    while Instant::now() < deadline {
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        thread::sleep(POLL_INTERVAL);
    }
    signal_group(child, libc::SIGKILL);
    child.wait().map(drop)
}

fn signal_group(child: &Child, signal: libc::c_int) {
    // The child leads its own process group, so the group's ID is the child's ID.
    let group = libc::pid_t::try_from(child.id()).expect("process IDs fit in pid_t");
    // SAFETY: `kill` has no memory-safety preconditions. The group can't have been reused, since
    // the child hasn't been reaped.
    unsafe {
        libc::kill(-group, signal);
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;

    use tempfile::TempDir;

    use super::*;

    fn run(cwd: &Path, program: &str, args: &[&str]) {
        let output = Command::new(program)
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{program} {args:?}: {output:?}");
    }

    #[test]
    fn finds_updates_in_the_operation_log() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let identity = ["-c", "user.name=Test", "-c", "user.email=test@example.com"];
        let commit = ["commit", "--quiet", "--allow-empty", "--message=test"];
        run(root, "git", &["init", "--quiet", "remote"]);
        run(
            &root.join("remote"),
            "git",
            &[&identity[..], &commit].concat(),
        );
        run(root, "jj", &["git", "init", "repo"]);
        let repo = root.join("repo");
        run(
            &repo,
            "jj",
            &["git", "remote", "add", "origin", "../remote"],
        );
        let fetcher = Fetcher::new("jj".into(), Duration::from_secs(60), NonZeroUsize::MIN);

        let created = fetcher.updates(&repo).unwrap();
        fetcher.fetch(&repo).unwrap();
        let fetched = fetcher.updates(&repo).unwrap();
        // There's nothing new to fetch.
        fetcher.fetch(&repo).unwrap();
        let unchanged = fetcher.updates(&repo).unwrap();

        assert_eq!(created.len(), 1, "{created:?}");
        assert_eq!(fetched.len(), 2, "{fetched:?}");
        assert_eq!(fetched[1], created[0]);
        assert!(fetched[0].elapsed().unwrap_or_default() < Duration::from_secs(60));
        assert_eq!(unchanged, fetched);
    }

    /// An error from a `jj` that exited unsuccessfully after printing `output`.
    fn exit(output: &str) -> FetchError {
        FetchError::Exit {
            status: ExitStatus::from_raw(1 << 8),
            output: format!("Fetching from Git remotes: origin\n{output}\n"),
        }
    }

    /// What `jj` prints when `ssh` fails, whatever the reason.
    fn ssh(reason: &str) -> String {
        format!(
            "git: {reason}        git: \n\
             Error: Git process failed: External git program failed:\n\
             fatal: Could not read from remote repository.\n\n\
             Please make sure you have the correct access rights\n\
             and the repository exists.\n"
        )
    }

    #[test]
    fn updates_are_fetches_and_the_creation_of_the_repository() {
        let updates = parse_updates(
            "Warning: something odd\n\
             500 snapshot working copy\n\
             400 fetch from git remote(s) origin\n\
             300 \n\
             200 fetch from git remote into empty repo\n\
             100 add workspace 'default'\n",
        );

        let at = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        assert_eq!(updates, [at(400), at(200), at(100)]);
    }

    #[test]
    fn only_the_latest_updates_are_reported() {
        let operations: String = (0..100)
            .rev()
            .map(|n| format!("{n} fetch from git remote(s) origin\n"))
            .collect();

        let updates = parse_updates(&operations);

        assert_eq!(updates.len(), MAX_UPDATES);
        assert_eq!(updates[0], SystemTime::UNIX_EPOCH + Duration::from_secs(99));
    }

    #[test]
    fn connection_and_server_failures_are_transient() {
        for output in [
            "fatal: unable to access 'https://example.com/x.git/': Failed to connect to \
             example.com:443 after 75008 ms: Could not connect to server",
            "fatal: unable to access 'https://example.com/x.git/': Could not resolve host: \
             example.com",
            "fatal: unable to access 'https://example.com/x.git/': The requested URL returned \
             error: 503",
            "fatal: unable to access 'https://example.com/x.git/': The requested URL returned \
             error: 429",
            "error: RPC failed; curl 56 Recv failure: Connection reset by peer\n\
             fatal: early EOF",
            "fatal: unable to connect to example.com:\n\
             example.com[0: 192.0.2.1]: errno=Connection refused",
            &ssh("ssh: connect to host example.com port 22: Network is unreachable"),
            &ssh("ssh: connect to host example.com port 22: Operation timed out"),
            &ssh(
                "ssh: Could not resolve hostname example.com: nodename nor servname provided, or \
                 not known",
            ),
            &ssh("kex_exchange_identification: Connection closed by remote host"),
        ] {
            assert!(exit(output).is_transient(), "{output}");
        }
    }

    #[test]
    fn contention_with_another_git_process_is_transient() {
        let error = exit(
            "fatal: Unable to create '/repo/.git/packed-refs.lock': File exists.\n\n\
             Another git process seems to be running in this repository",
        );

        assert!(error.is_transient());
    }

    #[test]
    fn timing_out_is_transient() {
        let error = FetchError::Timeout {
            output: String::new(),
        };

        assert!(error.is_transient());
    }

    #[test]
    fn authentication_permission_and_configuration_failures_are_not_transient() {
        for output in [
            "fatal: could not read Username for 'https://example.com': terminal prompts disabled",
            "fatal: Authentication failed for 'https://example.com/x.git/'",
            "fatal: unable to access 'https://example.com/x.git/': The requested URL returned \
             error: 403",
            "fatal: unable to access 'https://example.com/x.git/': SSL certificate problem: \
             certificate has expired",
            "remote: Repository not found.\n\
             fatal: repository 'https://example.com/x.git/' not found",
            "Error: Could not find repository at '/missing.git'",
            &ssh("git@example.com: Permission denied (publickey)."),
            &ssh("Host key verification failed."),
            // The server hangs up because of the failure to authenticate.
            &ssh(
                "Received disconnect from 192.0.2.1 port 22:2: Too many authentication failures\n\
                 Connection closed by 192.0.2.1 port 22",
            ),
            "Error: something never seen before",
        ] {
            assert!(!exit(output).is_transient(), "{output}");
        }
    }

    #[test]
    fn a_missing_jj_is_not_transient() {
        let error = FetchError::Spawn(io::Error::from(io::ErrorKind::NotFound));

        assert!(!error.is_transient());
    }
}
