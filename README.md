# jj-fetch

Fetches the bookmarks of all remotes of every [Jujutsu](https://jj-vcs.dev) repository in some
directories, once or periodically, and whenever you get back to your Mac, while it's plugged in.

## Usage

```sh
jj-fetch list ~/src            # the repositories that would be fetched
jj-fetch fetch ~/src           # fetch them all once
jj-fetch power                 # the current power source, according to IOKit
jj-fetch daemon ~/src          # fetch each periodically, more often the more often it's updated,
                               # and on waking, logging in, and unlocking, while on AC power
```

For each repository, `jj-fetch` runs:

```sh
jj --repository <workspace> --ignore-working-copy git fetch --all-remotes
```

- **Which repositories:** each directory, and its subdirectories up to `--max-depth` (default 3)
  levels below it, are searched for jj workspaces. The search doesn't descend into workspaces or
  follow symlinks. A repository with several workspaces is fetched once.
- **Which bookmarks:** all bookmarks of every remote, unless `remotes.<name>.fetch-bookmarks` in
  your jj configuration (or the remote's Git refspecs) say otherwise.
- **The working copy** is neither snapshotted nor updated, so a background fetch never touches
  files you're editing. If a fetch abandons commits your working-copy commit was based on, jj will
  ask you to run `jj workspace update-stale`.
- **Concurrency and timeouts:** up to `--jobs` (default 4) repositories are fetched at once, and a
  fetch running longer than `--timeout` (default 5m) is stopped. Each repository is fetched, and
  retried, independently, so a slow or failing one doesn't hold up the others, unless `--jobs` of them
  are slow at once. Git won't prompt for credentials.
- **Retries:** repositories whose fetches fail for reasons that may pass, like network problems,
  timeouts, server errors, or another Git process using the repository, are retried after 5 seconds,
  then 10, 20, and so on, until `--retry-for` (default 5m) has passed since the first failure. Other
  failures, like missing credentials or permissions, aren't retried, and nor are any that `jj-fetch`
  doesn't recognize. The daemon tries them again at their next fetch regardless.
- **How often:** the daemon fetches repositories with recent or frequent updates more often, and those
  that are rarely updated less often, so that updates are fetched as soon as possible for the number
  of fetches made. The time from when a repository's fetch, including any retries, completes to its
  next is proportional to the square root of the time between its updates, within `--min-interval`
  (default 1m) and `--max-interval` (default 6h). With the defaults, that's about 8 minutes for a
  repository updated an hour ago, 40 minutes for one updated a day ago, and 3½ hours for one updated
  a month ago, or less if it had several updates before that. Updates are found in jj's operation
  log, so they include those you fetched yourself.
- **The daemon** only fetches while on AC power, not on battery or UPS power. It looks for new
  repositories every 15 minutes. Instead of checking the power source periodically, it's
  notified by IOKit (`IOPSCreateLimitedPowerNotification`) when the Mac switches between AC power and
  battery or UPS power. So, while unplugged, it sets no timers and doesn't wake the CPU at all. When
  plugged back in, it fetches right away if a fetch is overdue. Fetches already started when the Mac
  is unplugged are allowed to finish. Fetches that changed nothing aren't logged.
- **Waking, logging in, and unlocking:** while on AC power, the daemon also fetches when the Mac
  wakes from sleep, or when you log in at its console, switch back to your account, or unlock its
  screen, except repositories it successfully fetched within the last minute. So waking and then unlocking cause
  a single fetch.
  IOKit reports all of these, even to a daemon that isn't running in your login session: waking
  through `IORegisterForSystemPower`, which ignores the "dark wakes" of Power Nap, and logging in
  and unlocking through changes to the console's login sessions (`IOConsoleUsers`).
- **The network:** while the Mac is offline, the daemon sets no timers and fetches nothing. The
  Network framework (`nw_path_monitor`) notifies it as soon as there's a usable route, like when
  Wi-Fi reconnects after waking, and it then fetches right away if a fetch came due in the meantime,
  or if the last one failed for a reason that may pass. A usable route doesn't guarantee that a remote can be reached.

Run `jj-fetch help <command>` for all options.

## nix-darwin

The flake's `darwinModules.default` runs the daemon for each configured user as a launchd daemon
(in `/Library/LaunchDaemons`), so it starts at boot and runs whether or not the user is logged in:

```nix
{
  inputs.jj-fetch.url = "<this flake>";

  outputs = { nix-darwin, jj-fetch, ... }: {
    darwinConfigurations.my-mac = nix-darwin.lib.darwinSystem {
      modules = [
        jj-fetch.darwinModules.default
        {
          services.jj-fetch = {
            enable = true;
            users.alice.directories = [ "/Users/alice/src" ];
            users.bob = {
              directories = [ "/Users/bob/code" ];
              minInterval = "10m";
            };
          };
        }
      ];
    };
  };
}
```

Each user's daemon runs as that user, with `HOME` set to their home directory, Nix's `git` and then
the system's `ssh` on `PATH`, and logs to `~/Library/Logs/jj-fetch.log`. See
[the module](nix/darwin-module.nix) for all options, including `minInterval`, `maxInterval`, `maxDepth`, `extraArgs`,
`logFile`, `jujutsuPackage` and `gitPackage`.

Since the daemon may run while nobody is logged in, it can't use an SSH agent or prompt for a key's
passphrase. Fetching over SSH needs a key without a passphrase, and over HTTPS a credential helper
that works non-interactively. (A passphrase saved in the macOS keychain, via `UseKeychain` in
`~/.ssh/config`, only works while the user is logged in and their keychain is unlocked.)
Directories protected by macOS privacy controls, like `~/Documents`, can't be searched.

## Development

```sh
nix develop          # a shell with Rust, jj, and git
cargo test           # unit tests, and end-to-end tests with real jj and git repositories
nix flake check      # the tests, clippy, rustfmt, and a nix-darwin evaluation of the module
```
