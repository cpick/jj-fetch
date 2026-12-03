//! End-to-end tests of `jj-fetch fetch`, using real `jj` and `git` binaries from `PATH`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

/// A scratch directory with `jj` and `git` isolated from the user's configuration.
struct Env {
    _dir: TempDir,
    root: PathBuf,
}

impl Env {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("home")).unwrap();
        fs::write(
            root.join("jj-config.toml"),
            "user.name = \"Test\"\nuser.email = \"test@example.com\"\n",
        )
        .unwrap();
        Env { _dir: dir, root }
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>, cwd: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(cwd)
            .env("HOME", self.root.join("home"))
            .env("JJ_CONFIG", self.root.join("jj-config.toml"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com");
        command
    }

    fn run(&self, program: &str, cwd: &Path, args: &[&str]) -> String {
        let output = self.command(program, cwd).args(args).output().unwrap();
        assert_success(&output, &format!("{program} {args:?}"));
        String::from_utf8(output.stdout).unwrap()
    }

    /// Creates a bare Git repository with a commit on each of `branches`.
    fn remote(&self, name: &str, branches: &[&str]) -> PathBuf {
        let remote = self.root.join(name);
        let source = self.root.join(format!("{name}-source"));
        self.run("git", &self.root, &["init", "--quiet", "--bare", name]);
        self.run(
            "git",
            &self.root,
            &["init", "--quiet", source.to_str().unwrap()],
        );
        for branch in branches {
            fs::write(source.join("file"), branch).unwrap();
            self.run("git", &source, &["add", "file"]);
            self.run("git", &source, &["commit", "--quiet", "--message", branch]);
            let refspec = format!("HEAD:refs/heads/{branch}");
            self.run(
                "git",
                &source,
                &["push", "--quiet", remote.to_str().unwrap(), &refspec],
            );
        }
        remote
    }

    /// Creates a jj repository at `path` with the given remotes.
    fn repo(&self, path: &Path, remotes: &[(&str, &Path)]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        self.run("jj", &self.root, &["git", "init", path.to_str().unwrap()]);
        for (name, url) in remotes {
            self.run(
                "jj",
                path,
                &["git", "remote", "add", name, url.to_str().unwrap()],
            );
        }
    }

    fn remote_bookmarks(&self, repo: &Path) -> Vec<String> {
        let template = r#"if(remote, name ++ "@" ++ remote ++ "\n")"#;
        let output = self.run(
            "jj",
            repo,
            &[
                "--ignore-working-copy",
                "bookmark",
                "list",
                "--all-remotes",
                "--template",
                template,
            ],
        );
        let mut bookmarks: Vec<String> = output
            .lines()
            .filter(|line| !line.ends_with("@git"))
            .map(str::to_owned)
            .collect();
        bookmarks.sort();
        bookmarks
    }

    /// Creates a script to stand in for `jj`, which logs its calls for `fake_jj_calls`.
    fn fake_jj(&self, script: &str) -> PathBuf {
        let path = self.root.join("fake-jj");
        let calls = self.root.join("fake-jj-calls");
        let script = format!(
            "#!/bin/sh\necho \"$2\" >> '{}'\n{script}\n",
            calls.display()
        );
        fs::write(&path, script).unwrap();
        self.run("chmod", &self.root, &["+x", path.to_str().unwrap()]);
        path
    }

    /// The repository of each call to `fake_jj`'s script, in order.
    fn fake_jj_calls(&self) -> Vec<PathBuf> {
        let calls = fs::read_to_string(self.root.join("fake-jj-calls")).unwrap();
        calls.lines().map(PathBuf::from).collect()
    }

    fn jj_fetch(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_jj-fetch"), &self.root)
            .args(args)
            .output()
            .unwrap()
    }
}

fn assert_success(output: &Output, what: &str) {
    assert!(
        output.status.success(),
        "{what} failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn fetches_bookmarks_from_all_remotes_of_every_repository() {
    let env = Env::new();
    let origin = env.remote("origin.git", &["main", "release"]);
    let upstream = env.remote("upstream.git", &["feature"]);
    let search = env.root.join("search");
    let one = search.join("one");
    let two = search.join("group/two");
    env.repo(&one, &[("origin", &origin), ("upstream", &upstream)]);
    env.repo(&two, &[("upstream", &upstream)]);
    // A second workspace of `two` shouldn't cause a second fetch, or any harm.
    env.run(
        "jj",
        &two,
        &["workspace", "add", "--quiet", "../two-workspace"],
    );

    let output = env.jj_fetch(&["fetch", search.to_str().unwrap()]);

    assert_success(&output, "jj-fetch fetch");
    assert_eq!(
        env.remote_bookmarks(&one),
        ["feature@upstream", "main@origin", "release@origin"]
    );
    assert_eq!(env.remote_bookmarks(&two), ["feature@upstream"]);
}

#[test]
fn leaves_the_working_copy_alone() {
    let env = Env::new();
    let origin = env.remote("origin.git", &["main"]);
    let repo = env.root.join("search/repo");
    env.repo(&repo, &[("origin", &origin)]);
    fs::write(repo.join("unsnapshotted"), "edit in progress").unwrap();

    let output = env.jj_fetch(&["fetch", repo.to_str().unwrap()]);

    assert_success(&output, "jj-fetch fetch");
    assert_eq!(env.remote_bookmarks(&repo), ["main@origin"]);
    let diff = env.run("jj", &repo, &["--ignore-working-copy", "diff", "--summary"]);
    assert_eq!(diff, "", "the working copy was snapshotted");
}

#[test]
fn reports_failures_but_fetches_other_repositories() {
    let env = Env::new();
    let origin = env.remote("origin.git", &["main"]);
    let search = env.root.join("search");
    let broken = search.join("a-broken");
    let good = search.join("b-good");
    env.repo(&broken, &[("origin", &env.root.join("missing.git"))]);
    env.repo(&good, &[("origin", &origin)]);

    let output = env.jj_fetch(&["fetch", search.to_str().unwrap()]);

    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(broken.to_str().unwrap()),
        "the failure wasn't reported:\n{stderr}"
    );
    assert_eq!(env.remote_bookmarks(&good), ["main@origin"]);
}

#[test]
fn gives_up_on_fetches_that_take_too_long() {
    let env = Env::new();
    let repo = env.root.join("search/repo");
    env.repo(&repo, &[]);
    // Hangs as a fetch might on an unresponsive network.
    let slow_jj = env.fake_jj("exec sleep 60");

    let started = std::time::Instant::now();
    let output = env.jj_fetch(&[
        "fetch",
        "--jj",
        slow_jj.to_str().unwrap(),
        "--timeout",
        "1s",
        "--retry-for",
        "0s",
        repo.to_str().unwrap(),
    ]);

    assert!(!output.status.success(), "{output:?}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "took {:?}",
        started.elapsed()
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("timed out"), "{stderr}");
}

#[test]
fn retries_only_the_repositories_that_failed_transiently() {
    let env = Env::new();
    let search = env.root.join("search");
    let good = search.join("a-good");
    let flaky = search.join("b-flaky");
    env.repo(&good, &[]);
    env.repo(&flaky, &[]);
    // Fails to fetch the flaky repository the first time.
    let jj = env.fake_jj(
        r#"case "$2" in *flaky) ;; *) exit 0 ;; esac
[ -e "$0-failed" ] && exit 0
touch "$0-failed"
echo "fatal: unable to access 'https://example.com/': Could not resolve host: example.com"
exit 1"#,
    );

    let output = env.jj_fetch(&[
        "fetch",
        "--jj",
        jj.to_str().unwrap(),
        "--jobs",
        "1",
        "--retry-for",
        "1s",
        search.to_str().unwrap(),
    ]);

    assert_success(&output, "jj-fetch fetch");
    let mut calls = env.fake_jj_calls();
    calls.sort();
    assert_eq!(calls, [good, flaky.clone(), flaky]);
}

#[test]
fn retries_without_waiting_for_slower_fetches() {
    let env = Env::new();
    let search = env.root.join("search");
    env.repo(&search.join("flaky"), &[]);
    env.repo(&search.join("slow"), &[]);
    // Fails to fetch the flaky repository the first time, and doesn't finish fetching the slow one
    // until the flaky one's retry succeeds, or that's taken too long.
    let jj = env.fake_jj(
        r#"case "$2" in
*flaky)
    [ -e "$0-failed" ] && { touch "$0-retried"; exit 0; }
    touch "$0-failed"
    echo "fatal: unable to access 'https://example.com/': Could not resolve host: example.com"
    exit 1
    ;;
*slow)
    for _ in $(seq 100); do
        [ -e "$0-retried" ] && exit 0
        sleep 0.1
    done
    echo "the flaky repository wasn't retried"
    exit 1
    ;;
esac"#,
    );

    let output = env.jj_fetch(&[
        "fetch",
        "--jj",
        jj.to_str().unwrap(),
        "--retry-for",
        "1s",
        search.to_str().unwrap(),
    ]);

    assert_success(&output, "jj-fetch fetch");
}

#[test]
fn gives_up_retrying_eventually() {
    let env = Env::new();
    let repo = env.root.join("search/repo");
    env.repo(&repo, &[]);
    let jj =
        env.fake_jj("echo 'ssh: connect to host example.com port 22: Operation timed out'; exit 1");

    let output = env.jj_fetch(&[
        "fetch",
        "--jj",
        jj.to_str().unwrap(),
        "--retry-for",
        "1s",
        repo.to_str().unwrap(),
    ]);

    assert!(!output.status.success(), "{output:?}");
    assert!(env.fake_jj_calls().len() > 1, "{output:?}");
}

#[test]
fn fails_fast_without_permission() {
    let env = Env::new();
    let repo = env.root.join("search/repo");
    env.repo(&repo, &[]);
    let jj = env.fake_jj("echo 'git@example.com: Permission denied (publickey).'; exit 1");

    let output = env.jj_fetch(&[
        "fetch",
        "--jj",
        jj.to_str().unwrap(),
        repo.to_str().unwrap(),
    ]);

    assert!(!output.status.success(), "{output:?}");
    assert_eq!(env.fake_jj_calls(), [repo]);
}
