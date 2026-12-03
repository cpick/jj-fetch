//! Fetching periodically, and when the user returns to the computer, while on AC power.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, SystemTime};

use crate::log::log;
use crate::pace::Pace;
use crate::power::{self, PowerSource};
use crate::retry::{Backoff, Outcome};
use crate::{console, network, run_loop, wake};

/// How recently a fetch must have started for waking, logging in, or unlocking not to cause
/// another: long enough that waking and then unlocking cause just one.
pub const RECENT: Duration = Duration::from_secs(60);

/// How often to look for new repositories.
const SEARCH_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Calls `fetch` for each repository that `search` finds, as often as `pace` says, and when the
/// computer wakes or the user logs in or unlocks it, while on AC power and online, forever. Retries
/// failures that may pass for up to `retry_for`.
///
/// `fetch` returns what came of it, and when the repository was last updated, latest first, if that's
/// known. Each call to `fetch` has its own thread, so that none holds up another repository's.
///
/// Rather than checking the power source and network periodically, it waits for macOS to say that
/// they changed. So off AC power or offline, it sets no timers. Returns only if it can't watch for
/// events.
pub fn run(
    pace: Pace,
    retry_for: Duration,
    search: impl FnMut() -> Vec<PathBuf> + Send + 'static,
    fetch: impl Fn(&Path) -> (Outcome, Option<Vec<SystemTime>>) + Send + Sync + 'static,
) -> String {
    log!(
        "fetching each repository {} to {} after its last fetch completes, depending on how often \
         it's updated, and on waking, logging in, and unlocking, while on AC power",
        humantime::format_duration(pace.min_interval),
        humantime::format_duration(pace.max_interval)
    );
    let (sender, receiver) = mpsc::channel();
    let fetch = Arc::new(fetch);
    let fetched_sender = sender.clone();
    let start_fetch = move |workspace: &Path| {
        let workspace = workspace.to_owned();
        let fetch = Arc::clone(&fetch);
        let sender = fetched_sender.clone();
        thread::spawn(move || {
            let (outcome, updates) = fetch(&workspace);
            let _ = sender.send(Event::Fetched {
                workspace,
                outcome,
                updates,
            });
        });
    };
    // Schedule on another thread, leaving this one to wait in its run loop for notifications.
    thread::spawn(move || {
        fetch_while_on_ac_power(
            pace,
            retry_for,
            &mut Notifications(receiver),
            search,
            start_fetch,
        );
    });
    let Err(error) = watch(sender);
    error
}

/// Sends events to `sender`, starting with the current power source, console, and network, forever.
///
/// Returns only if it can't subscribe to the notifications.
fn watch(sender: Sender<Event>) -> Result<Infallible, String> {
    // Sending only fails if the scheduling thread has gone, which only a panic (aborting) could
    // cause.
    let power_sender = sender.clone();
    power::subscribe(move |source| {
        let _ = power_sender.send(Event::Power(source));
    })?;
    let console_sender = sender.clone();
    console::subscribe(move |active| {
        let _ = console_sender.send(Event::Console(active));
    })?;
    let network_sender = sender.clone();
    network::subscribe(move |online| {
        let _ = network_sender.send(Event::Network(online));
    })?;
    wake::subscribe(move || {
        let _ = sender.send(Event::Woke);
    })?;
    run_loop::run()
}

/// Something that happened that may call for a fetch, or the end of one.
#[derive(Debug, PartialEq)]
pub enum Event {
    /// The power source changed, to this (or to something that couldn't be read).
    Power(Result<PowerSource, String>),
    /// The computer woke from sleep: not a "dark wake", like Power Nap's, that leaves the display
    /// off.
    Woke,
    /// The console changed: whether the user is now logged in to it, with its screen unlocked
    /// (or something that couldn't be read).
    Console(Result<bool, String>),
    /// The network changed: whether there's now a connection.
    Network(bool),
    /// The fetch of the repository with this workspace finished.
    Fetched {
        workspace: PathBuf,
        outcome: Outcome,
        /// When the repository was last updated, latest first, if that's known.
        updates: Option<Vec<SystemTime>>,
    },
}

/// What waiting for an event came to.
#[derive(Debug, PartialEq)]
pub enum Wait {
    /// This happened.
    Event(Event),
    /// The timeout passed first.
    TimedOut,
    /// Nothing more will be reported.
    Closed,
}

/// Reports events, and the time.
pub trait Events {
    /// Waits for an event, for up to `timeout`, or for as long as it takes if `None`.
    fn wait(&mut self, timeout: Option<Duration>) -> Wait;

    /// The current wall-clock time, which, unlike `Instant` on macOS, keeps counting while the
    /// computer sleeps.
    fn now(&self) -> SystemTime;
}

/// Events, as sent by `watch` to a channel.
pub struct Notifications(pub Receiver<Event>);

impl Events for Notifications {
    fn wait(&mut self, timeout: Option<Duration>) -> Wait {
        let received = match timeout {
            Some(timeout) => self.0.recv_timeout(timeout),
            None => self.0.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match received {
            Ok(event) => Wait::Event(event),
            Err(RecvTimeoutError::Timeout) => Wait::TimedOut,
            Err(RecvTimeoutError::Disconnected) => Wait::Closed,
        }
    }

    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Calls `start_fetch` for each repository that `search` finds, as often as `pace` says, and when the
/// computer wakes or the user logs in or unlocks it, while `events` last said the computer is on AC
/// power and online, until `events` closes.
///
/// `start_fetch` shouldn't wait for the fetch, whose end `events` reports. Each repository has its own
/// schedule, so a slow or failing fetch doesn't hold up the others. The search is repeated every
/// `SEARCH_INTERVAL`, and after a fetch fails, in case its repository has gone.
///
/// Failures that may pass are retried, with exponential backoff, for up to `retry_for`.
///
/// A fetch that comes due while offline starts as soon as there's a connection, as does another
/// try at one that failed, for a reason that may pass, before the connection was lost.
///
/// Off AC power or offline, it waits for an event without a timeout, so it doesn't wake the CPU
/// until something changes.
pub fn fetch_while_on_ac_power(
    pace: Pace,
    retry_for: Duration,
    events: &mut impl Events,
    mut search: impl FnMut() -> Vec<PathBuf>,
    mut start_fetch: impl FnMut(&Path),
) {
    let mut schedules: BTreeMap<PathBuf, Schedule> = BTreeMap::new();
    let mut last_search: Option<SystemTime> = None;
    let mut source = None;
    let mut console = None;
    let mut online = None;
    loop {
        let timeout = if source == Some(Ok(PowerSource::Ac)) && online == Some(true) {
            let now = events.now();
            if time_left(SEARCH_INTERVAL, last_search, now).is_zero() {
                let found = search();
                // Keep track of running fetches, so as not to start others in the same repositories.
                schedules.retain(|workspace, schedule| {
                    schedule.is_fetching() || found.contains(workspace)
                });
                for workspace in found {
                    schedules
                        .entry(workspace)
                        .or_insert_with(|| Schedule::new(pace, retry_for));
                }
                last_search = Some(now);
            }
            for (workspace, schedule) in &mut schedules {
                if schedule.is_due(now) {
                    schedule.start_fetch(now);
                    start_fetch(workspace);
                }
            }
            schedules
                .values()
                .filter_map(|schedule| schedule.until_due(now))
                .chain([time_left(SEARCH_INTERVAL, last_search, now)])
                .min()
        } else {
            None
        };

        // Why to fetch, and which repositories.
        let fetch_because: Option<(&str, WantsFetch)> = match events.wait(timeout) {
            Wait::Event(Event::Power(new_source)) => {
                if source.as_ref() != Some(&new_source) {
                    match &new_source {
                        Ok(PowerSource::Ac) => log!("on AC power: fetching"),
                        Ok(source) => log!("on {source}: not fetching"),
                        Err(error) => {
                            log!("couldn't read the power source, so not fetching: {error}")
                        }
                    }
                }
                if new_source != Ok(PowerSource::Ac) {
                    schedules.values_mut().for_each(Schedule::cancel_request);
                }
                source = Some(new_source);
                None
            }
            Wait::Event(Event::Woke) => Some(("woke from sleep", Schedule::is_stale)),
            Wait::Event(Event::Console(new_console)) => {
                // Only a change known to be from inactive to active counts.
                let returned = console == Some(Ok(false)) && new_console == Ok(true);
                if let Err(error) = &new_console
                    && console.as_ref() != Some(&new_console)
                {
                    log!("couldn't read the console's users: {error}");
                }
                console = Some(new_console);
                returned.then_some(("logged in or unlocked", Schedule::is_stale))
            }
            Wait::Event(Event::Network(new_online)) => {
                let reconnected = online == Some(false) && new_online;
                if reconnected {
                    log!("online");
                } else if !new_online && online != Some(false) {
                    log!("offline: not fetching until online");
                }
                online = Some(new_online);
                // The fetch may have failed for want of the connection, as when it started on
                // waking, before macOS noticed that the connection had gone.
                reconnected.then_some(("the last fetch failed", |schedule, _| {
                    schedule.last_outcome() == Some(Outcome::Retryable)
                }))
            }
            Wait::Event(Event::Fetched {
                workspace,
                outcome,
                updates,
            }) => {
                if let Some(schedule) = schedules.get_mut(&workspace) {
                    schedule.finish_fetch(&workspace, events.now(), outcome, updates);
                }
                if outcome == Outcome::Failed {
                    last_search = None;
                }
                None
            }
            Wait::TimedOut => None,
            Wait::Closed => return,
        };
        if let Some((reason, wants_fetch)) = fetch_because
            && source == Some(Ok(PowerSource::Ac))
        {
            let now = events.now();
            let mut requested = false;
            for schedule in schedules.values_mut() {
                requested |= wants_fetch(schedule, now) && schedule.request_fetch();
            }
            if requested {
                // Look for new repositories, too.
                last_search = None;
                let when = if online == Some(true) {
                    ""
                } else {
                    " once online"
                };
                log!("{reason}: fetching{when}");
            }
        }
    }
}

/// Whether something that happened calls for a fetch of the repository with this schedule, at a time.
type WantsFetch = fn(&Schedule, SystemTime) -> bool;

/// How much of `interval` is left at `now`, if it started at `since`.
///
/// That's none of it if it never started, or if the clock went backwards, making the time since
/// unknowable.
fn time_left(interval: Duration, since: Option<SystemTime>, now: SystemTime) -> Duration {
    since
        .and_then(|since| now.duration_since(since).ok())
        .map_or(Duration::ZERO, |elapsed| interval.saturating_sub(elapsed))
}

/// Tracks when a repository's fetches are due.
pub struct Schedule {
    pace: Pace,
    /// When the repository was last updated, latest first, as far as is known.
    updates: Vec<SystemTime>,
    retry_for: Duration,
    /// When the fetch that's running started, if one is.
    fetching_since: Option<SystemTime>,
    last_fetch: Option<LastFetch>,
    backoff: Backoff,
    /// Whether a fetch was asked for since the last one started.
    requested: bool,
}

/// The last fetch, or retry of one, to complete.
struct LastFetch {
    started: SystemTime,
    finished: SystemTime,
    outcome: Outcome,
    /// How long after it finished the next one is due.
    next_after: Duration,
    /// Whether the next one is a retry of it.
    retrying: bool,
}

impl Schedule {
    pub fn new(pace: Pace, retry_for: Duration) -> Self {
        Schedule {
            pace,
            updates: Vec::new(),
            retry_for,
            fetching_since: None,
            last_fetch: None,
            backoff: Backoff::new(retry_for),
            requested: false,
        }
    }

    /// Whether a fetch or a retry is due at `now`.
    pub fn is_due(&self, now: SystemTime) -> bool {
        self.until_due(now).is_some_and(|left| left.is_zero())
    }

    /// How long until a fetch or a retry is due, from `now`, or `None` while one is running.
    pub fn until_due(&self, now: SystemTime) -> Option<Duration> {
        if self.is_fetching() {
            return None;
        }
        Some(match &self.last_fetch {
            Some(last) if !self.requested => time_left(last.next_after, Some(last.finished), now),
            _ => Duration::ZERO,
        })
    }

    /// Whether a fetch is running.
    pub fn is_fetching(&self) -> bool {
        self.fetching_since.is_some()
    }

    /// Whether no fetch that succeeded started within `RECENT` of `now`.
    pub fn is_stale(&self, now: SystemTime) -> bool {
        !self.last_fetch.as_ref().is_some_and(|last| {
            last.outcome == Outcome::Succeeded
                && !time_left(RECENT, Some(last.started), now).is_zero()
        })
    }

    /// What came of the last fetch to complete, if there was one.
    pub fn last_outcome(&self) -> Option<Outcome> {
        self.last_fetch.as_ref().map(|last| last.outcome)
    }

    /// Records that a fetch, or a retry if that's all that's due, started at `now`.
    ///
    /// It satisfies any request.
    pub fn start_fetch(&mut self, now: SystemTime) {
        let retrying = self.last_fetch.as_ref().is_some_and(|last| last.retrying);
        if self.requested || !retrying {
            self.backoff = Backoff::new(self.retry_for);
        }
        self.requested = false;
        self.fetching_since = Some(now);
    }

    /// Records that the running fetch, of `workspace`, finished at `now`, and schedules a retry if
    /// that may help, or otherwise the next fetch, depending on when the repository was updated.
    pub fn finish_fetch(
        &mut self,
        workspace: &Path,
        now: SystemTime,
        outcome: Outcome,
        updates: Option<Vec<SystemTime>>,
    ) {
        if let Some(updates) = updates {
            self.updates = updates;
        }
        let retry_after = if outcome == Outcome::Retryable {
            self.backoff.next_delay(workspace, now)
        } else {
            None
        };
        self.last_fetch = Some(LastFetch {
            started: self.fetching_since.take().unwrap_or(now),
            finished: now,
            outcome,
            next_after: retry_after.unwrap_or_else(|| self.pace.interval(&self.updates, now)),
            retrying: retry_after.is_some(),
        });
        // Anything asked for while it was running may not need another.
        self.requested &= self.is_stale(now);
    }

    /// Asks for a fetch right away, or once the running one finishes, unless one is already asked
    /// for. Returns whether it wasn't.
    pub fn request_fetch(&mut self) -> bool {
        !std::mem::replace(&mut self.requested, true)
    }

    /// Forgets any fetch asked for.
    pub fn cancel_request(&mut self) {
        self.requested = false;
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::rc::Rc;

    use super::*;

    const INTERVAL: Duration = Duration::from_secs(15 * 60);
    /// Fetches every `INTERVAL`, regardless of updates.
    const STEADY: Pace = Pace {
        min_interval: INTERVAL,
        max_interval: INTERVAL,
    };
    const ADAPTIVE: Pace = Pace {
        min_interval: Duration::from_secs(60),
        max_interval: Duration::from_secs(6 * 60 * 60),
    };
    const RETRY_FOR: Duration = Duration::from_secs(5 * 60);

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + secs)
    }

    fn minutes(minutes: u64) -> Duration {
        Duration::from_secs(minutes * 60)
    }

    /// Records a fetch that succeeded.
    fn fetch(schedule: &mut Schedule, started: SystemTime, finished: SystemTime) {
        schedule.start_fetch(started);
        schedule.finish_fetch(Path::new("repo"), finished, Outcome::Succeeded, None);
    }

    #[test]
    fn is_due_before_the_first_fetch() {
        assert!(Schedule::new(STEADY, RETRY_FOR).is_due(at(0)));
    }

    #[test]
    fn is_due_once_the_interval_has_passed() {
        let mut schedule = Schedule::new(STEADY, RETRY_FOR);
        fetch(&mut schedule, at(0), at(0));

        assert!(!schedule.is_due(at(0)));
        assert!(!schedule.is_due(at(INTERVAL.as_secs() - 1)));
        assert!(schedule.is_due(at(INTERVAL.as_secs())));
        assert!(schedule.is_due(at(10 * INTERVAL.as_secs())));
    }

    #[test]
    fn counts_the_interval_from_when_the_last_fetch_completed() {
        let mut schedule = Schedule::new(STEADY, RETRY_FOR);
        fetch(&mut schedule, at(0), at(60));

        assert_eq!(schedule.until_due(at(60)), Some(INTERVAL));
        assert!(!schedule.is_due(at(INTERVAL.as_secs())));
        assert!(schedule.is_due(at(60 + INTERVAL.as_secs())));
    }

    #[test]
    fn is_due_after_the_clock_goes_backwards() {
        let mut schedule = Schedule::new(STEADY, RETRY_FOR);
        fetch(&mut schedule, at(100), at(100));

        assert!(schedule.is_due(at(99)));
    }

    #[test]
    fn is_not_due_while_fetching() {
        let mut schedule = Schedule::new(STEADY, RETRY_FOR);
        schedule.start_fetch(at(0));
        schedule.request_fetch();

        assert_eq!(schedule.until_due(at(10 * INTERVAL.as_secs())), None);
    }

    #[test]
    fn counts_down_until_due() {
        let mut schedule = Schedule::new(STEADY, RETRY_FOR);
        assert_eq!(schedule.until_due(at(0)), Some(Duration::ZERO));

        fetch(&mut schedule, at(100), at(100));

        assert_eq!(schedule.until_due(at(100)), Some(INTERVAL));
        assert_eq!(schedule.until_due(at(160)), Some(INTERVAL - minutes(1)));
        assert_eq!(
            schedule.until_due(at(100 + INTERVAL.as_secs())),
            Some(Duration::ZERO)
        );
        assert_eq!(schedule.until_due(at(100_000)), Some(Duration::ZERO));
        assert_eq!(schedule.until_due(at(99)), Some(Duration::ZERO));
    }

    /// Plays back scripted events in virtual time, recording how the daemon waits.
    struct FakeEvents {
        clock: Rc<Cell<SystemTime>>,
        /// When each event happens, relative to the start.
        events: Rc<RefCell<VecDeque<(Duration, Event)>>>,
        /// When to close, if not already waiting for an event that'll never come.
        end: Duration,
        /// How long each fetch of the repository takes.
        fetch_time: Duration,
        /// What comes of each fetch of the repository. Any more succeed.
        outcomes: VecDeque<Outcome>,
        pace: Pace,
        /// When the repository's remote is updated.
        updates: Vec<Duration>,
        /// When the daemon fetched another repository, whose fetches succeed instantly, and whose
        /// remote is never updated.
        other_fetches: Vec<Duration>,
        /// When the daemon waited, and for how long.
        waits: Vec<(Duration, Option<Duration>)>,
    }

    impl FakeEvents {
        /// Starts online, before `events`.
        fn new(events: Vec<(Duration, Event)>, end: Duration) -> Self {
            let mut events = VecDeque::from(events);
            events.push_front((minutes(0), Event::Network(true)));
            FakeEvents {
                clock: Rc::new(Cell::new(at(0))),
                events: Rc::new(RefCell::new(events)),
                end,
                fetch_time: Duration::ZERO,
                outcomes: VecDeque::new(),
                pace: STEADY,
                updates: Vec::new(),
                other_fetches: Vec::new(),
                waits: Vec::new(),
            }
        }

        fn elapsed(&self) -> Duration {
            self.clock.get().duration_since(at(0)).unwrap()
        }

        /// Runs the daemon until the script ends, returning when it fetched the repository.
        fn run(&mut self) -> Vec<Duration> {
            let clock = Rc::clone(&self.clock);
            let fetch_time = self.fetch_time;
            let pace = self.pace;
            let mut outcomes = std::mem::take(&mut self.outcomes);
            let mut remote_updates = VecDeque::from(self.updates.clone());
            // The repository has just been created, but the other one is years old.
            let mut updates = vec![at(0)];
            let other_updates = vec![at(0) - minutes(3 * 365 * 24 * 60)];
            let mut fetches = Vec::new();
            let mut other_fetches = Vec::new();
            let events = Rc::clone(&self.events);
            let search = || vec![PathBuf::from("repo"), PathBuf::from("other")];
            fetch_while_on_ac_power(pace, RETRY_FOR, self, search, |workspace| {
                let elapsed = clock.get().duration_since(at(0)).unwrap();
                let (finished, outcome, updates) = if workspace == Path::new("repo") {
                    fetches.push(elapsed);
                    let outcome = outcomes.pop_front().unwrap_or(Outcome::Succeeded);
                    let finished = elapsed + fetch_time;
                    let fetched = remote_updates.partition_point(|update| *update <= elapsed);
                    if outcome == Outcome::Succeeded && fetched > 0 {
                        remote_updates.drain(..fetched);
                        updates.insert(0, at(0) + finished);
                    }
                    (finished, outcome, updates.clone())
                } else {
                    other_fetches.push(elapsed);
                    (elapsed, Outcome::Succeeded, other_updates.clone())
                };
                let mut events = events.borrow_mut();
                let index = events.partition_point(|(event_at, _)| *event_at < finished);
                let event = Event::Fetched {
                    workspace: workspace.to_owned(),
                    outcome,
                    updates: Some(updates),
                };
                events.insert(index, (finished, event));
            });
            self.other_fetches = other_fetches;
            fetches
        }

        /// How long each update waited for the first of `fetches` to follow it.
        fn delays(&self, fetches: &[Duration]) -> Vec<Duration> {
            self.updates
                .iter()
                .map(|update| {
                    let fetch = fetches.iter().find(|fetch| *fetch >= update);
                    *fetch.unwrap_or(&self.end) - *update
                })
                .collect()
        }

        /// The timeouts of the waits that started within `range`.
        fn timeouts_within(&self, range: std::ops::Range<Duration>) -> Vec<Option<Duration>> {
            self.waits
                .iter()
                .filter(|(started, _)| range.contains(started))
                .map(|(_, timeout)| *timeout)
                .collect()
        }
    }

    impl Events for FakeEvents {
        fn wait(&mut self, timeout: Option<Duration>) -> Wait {
            let now = self.elapsed();
            self.waits.push((now, timeout));
            let deadline = timeout.map(|timeout| now + timeout);
            let mut events = self.events.borrow_mut();
            match events.front() {
                Some((event_at, _))
                    if *event_at <= self.end
                        && deadline.is_none_or(|deadline| *event_at <= deadline) =>
                {
                    let (event_at, event) = events.pop_front().unwrap();
                    self.clock.set(at(0) + event_at.max(now));
                    Wait::Event(event)
                }
                _ => match deadline {
                    Some(deadline) if deadline <= self.end => {
                        self.clock.set(at(0) + deadline);
                        Wait::TimedOut
                    }
                    _ => Wait::Closed,
                },
            }
        }

        fn now(&self) -> SystemTime {
            self.clock.get()
        }
    }

    fn power(source: PowerSource) -> Event {
        Event::Power(Ok(source))
    }

    fn console(active: bool) -> Event {
        Event::Console(Ok(active))
    }

    #[test]
    fn fetches_immediately_and_then_every_interval_on_ac_power() {
        let mut events = FakeEvents::new(vec![(minutes(0), power(PowerSource::Ac))], minutes(50));

        let fetches = events.run();

        assert_eq!(fetches, [minutes(0), minutes(15), minutes(30), minutes(45)]);
    }

    #[test]
    fn waits_out_the_interval_after_each_slow_fetch_completes() {
        let mut events = FakeEvents::new(vec![(minutes(0), power(PowerSource::Ac))], minutes(50));
        events.fetch_time = minutes(5);

        let fetches = events.run();

        assert_eq!(fetches, [minutes(0), minutes(20), minutes(40)]);
    }

    #[test]
    fn fetches_updates_to_a_repository_that_is_often_updated_soon() {
        let mut events = FakeEvents::new(vec![(minutes(0), power(PowerSource::Ac))], minutes(120));
        events.pace = ADAPTIVE;
        events.updates = (1..12).map(|n| minutes(10 * n)).collect();

        let fetches = events.run();

        let delays = events.delays(&fetches);
        assert!(
            delays.iter().all(|delay| *delay <= minutes(5)),
            "{delays:?}"
        );
    }

    #[test]
    fn fetches_a_repository_that_is_rarely_updated_less_often() {
        let mut events = FakeEvents::new(vec![(minutes(0), power(PowerSource::Ac))], minutes(120));
        events.pace = ADAPTIVE;
        events.updates = (1..12).map(|n| minutes(10 * n)).collect();

        let fetches = events.run();

        assert!(
            events.other_fetches.len() * 5 < fetches.len(),
            "{:?} and {fetches:?}",
            events.other_fetches
        );
    }

    #[test]
    fn fetches_less_and_less_often_without_updates() {
        let mut events = FakeEvents::new(vec![(minutes(0), power(PowerSource::Ac))], minutes(1200));
        events.pace = ADAPTIVE;

        let fetches = events.run();

        let gaps: Vec<_> = fetches.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert!(gaps.is_sorted(), "{gaps:?}");
        assert!(gaps[0] < minutes(5), "{gaps:?}");
        assert!(*gaps.last().unwrap() > minutes(25), "{gaps:?}");
    }

    #[test]
    fn a_slow_fetch_does_not_hold_up_other_repositories() {
        let mut events = FakeEvents::new(vec![(minutes(0), power(PowerSource::Ac))], minutes(39));
        events.fetch_time = minutes(5);

        let fetches = events.run();

        assert_eq!(fetches, [minutes(0), minutes(20)]);
        assert_eq!(events.other_fetches, [minutes(0), minutes(15), minutes(30)]);
    }

    #[test]
    fn a_slow_fetch_does_not_hold_up_fetching_other_repositories_on_waking() {
        let mut events = FakeEvents::new(
            vec![
                (minutes(0), power(PowerSource::Ac)),
                (minutes(2), Event::Woke),
            ],
            minutes(9),
        );
        events.fetch_time = minutes(5);

        let fetches = events.run();

        // The slow repository is fetched again once its fetch from before the wake completes.
        assert_eq!(fetches, [minutes(0), minutes(5)]);
        assert_eq!(events.other_fetches, [minutes(0), minutes(2)]);
    }

    #[test]
    fn a_failing_fetch_does_not_hold_up_other_repositories() {
        let mut events = FakeEvents::new(vec![(minutes(0), power(PowerSource::Ac))], minutes(39));
        events.outcomes = [Outcome::Retryable; 7].into();

        events.run();

        assert_eq!(events.other_fetches, [minutes(0), minutes(15), minutes(30)]);
    }

    #[test]
    fn never_sets_a_timer_off_ac_power() {
        let mut events = FakeEvents::new(
            vec![
                (minutes(0), power(PowerSource::Battery)),
                (minutes(20), power(PowerSource::Ups)),
                (minutes(40), Event::Power(Err("no idea".to_owned()))),
            ],
            minutes(120),
        );

        let fetches = events.run();

        assert_eq!(fetches, []);
        assert_eq!(events.waits.len(), 5, "{:?}", events.waits);
        assert_eq!(events.timeouts_within(minutes(0)..minutes(120)), [None; 5]);
    }

    #[test]
    fn stops_when_unplugged_and_resumes_when_plugged_in() {
        let mut events = FakeEvents::new(
            vec![
                (minutes(0), power(PowerSource::Ac)),
                (minutes(5), power(PowerSource::Battery)),
                // Overdue by now, so it fetches as soon as it's plugged in.
                (minutes(40), power(PowerSource::Ac)),
                (minutes(50), power(PowerSource::Battery)),
            ],
            minutes(120),
        );

        let fetches = events.run();

        assert_eq!(fetches, [minutes(0), minutes(40)]);
        let unplugged = [minutes(5)..minutes(40), minutes(50)..minutes(120)];
        for range in unplugged {
            let timeouts = events.timeouts_within(range.clone());
            assert!(!timeouts.is_empty(), "{range:?}");
            assert!(
                timeouts.iter().all(Option::is_none),
                "{range:?}: {timeouts:?}"
            );
        }
    }

    #[test]
    fn waits_out_the_interval_when_plugged_back_in_soon() {
        let mut events = FakeEvents::new(
            vec![
                (minutes(0), power(PowerSource::Ac)),
                (minutes(5), power(PowerSource::Battery)),
                (minutes(6), power(PowerSource::Ac)),
            ],
            minutes(40),
        );

        let fetches = events.run();

        assert_eq!(fetches, [minutes(0), minutes(15), minutes(30)]);
    }

    #[test]
    fn fetches_on_waking() {
        let mut events = FakeEvents::new(
            vec![
                (minutes(0), power(PowerSource::Ac)),
                (minutes(5), Event::Woke),
            ],
            minutes(25),
        );

        let fetches = events.run();

        // The next periodic fetch is an interval after the wake's.
        assert_eq!(fetches, [minutes(0), minutes(5), minutes(20)]);
    }

    #[test]
    fn fetches_on_logging_in_or_unlocking() {
        let mut events = FakeEvents::new(
            vec![
                (minutes(0), power(PowerSource::Ac)),
                (minutes(0), console(false)),
                // Logging in.
                (minutes(3), console(true)),
                // Locking the screen.
                (minutes(5), console(false)),
                // Unlocking it.
                (minutes(7), console(true)),
            ],
            minutes(10),
        );

        let fetches = events.run();

        assert_eq!(fetches, [minutes(0), minutes(3), minutes(7)]);
    }

    #[test]
    fn does_not_fetch_for_the_console_staying_active() {
        let mut events = FakeEvents::new(
            vec![
                (minutes(0), power(PowerSource::Ac)),
                // Already logged in when the daemon starts.
                (minutes(0), console(true)),
                // Some other change to the console, like an app asking for secure input.
                (minutes(3), console(true)),
                // Couldn't tell, and then could again.
                (minutes(5), Event::Console(Err("no idea".to_owned()))),
                (minutes(6), console(true)),
            ],
            minutes(10),
        );

        let fetches = events.run();

        assert_eq!(fetches, [minutes(0)]);
    }

    #[test]
    fn fetches_once_for_waking_and_then_unlocking() {
        let mut events = FakeEvents::new(
            vec![
                (minutes(0), power(PowerSource::Ac)),
                (minutes(0), console(true)),
                // Locked when going to sleep.
                (minutes(4), console(false)),
                (minutes(5), Event::Woke),
                (minutes(5) + Duration::from_secs(3), console(true)),
            ],
            minutes(10),
        );

        let fetches = events.run();

        assert_eq!(fetches, [minutes(0), minutes(5)]);
    }

    #[test]
    fn does_not_fetch_on_waking_soon_after_a_periodic_fetch() {
        let mut events = FakeEvents::new(
            vec![
                (minutes(0), power(PowerSource::Ac)),
                (minutes(15) + Duration::from_secs(5), Event::Woke),
            ],
            minutes(20),
        );

        let fetches = events.run();

        assert_eq!(fetches, [minutes(0), minutes(15)]);
    }

    #[test]
    fn waits_without_a_timer_to_fetch_until_online() {
        let mut events = FakeEvents::new(
            vec![
                (minutes(0), Event::Network(false)),
                (minutes(0), power(PowerSource::Ac)),
                (minutes(40), Event::Network(true)),
            ],
            minutes(50),
        );

        let fetches = events.run();

        assert_eq!(fetches, [minutes(40)]);
        assert_eq!(events.timeouts_within(minutes(0)..minutes(40)), [None; 4]);
    }

    #[test]
    fn fetches_as_soon_as_online_after_waking() {
        let online_at = minutes(5) + Duration::from_millis(1500);
        let mut events = FakeEvents::new(
            vec![
                (minutes(0), power(PowerSource::Ac)),
                (minutes(4), Event::Network(false)),
                (minutes(5), Event::Woke),
                (online_at, Event::Network(true)),
            ],
            minutes(10),
        );

        let fetches = events.run();

        assert_eq!(fetches, [minutes(0), online_at]);
    }

    #[test]
    fn retries_a_failed_fetch_on_reconnecting() {
        let secs = Duration::from_secs;
        let mut events = FakeEvents::new(
            vec![
                (minutes(0), power(PowerSource::Ac)),
                // The connection has gone, but that's only reported after the fetch fails.
                (minutes(5), Event::Woke),
                (minutes(5) + secs(1), Event::Network(false)),
                (minutes(5) + secs(3), Event::Network(true)),
            ],
            minutes(10),
        );
        events.outcomes = [Outcome::Succeeded, Outcome::Retryable].into();

        let fetches = events.run();

        assert_eq!(fetches, [minutes(0), minutes(5), minutes(5) + secs(3)]);
    }

    #[test]
    fn retries_with_exponential_backoff_until_giving_up() {
        let mut events = FakeEvents::new(vec![(minutes(0), power(PowerSource::Ac))], minutes(20));
        events.outcomes = [Outcome::Retryable; 7].into();

        let fetches = events.run();

        // The next periodic fetch is an interval after the last retry.
        assert_eq!(
            fetches,
            [0, 5, 15, 35, 75, 155, 300, 20 * 60].map(Duration::from_secs)
        );
    }

    #[test]
    fn retries_less_and_less_often_even_if_updated_often() {
        let mut events = FakeEvents::new(vec![(minutes(0), power(PowerSource::Ac))], minutes(5));
        events.pace = ADAPTIVE;
        events.outcomes = [Outcome::Retryable; 7].into();

        let fetches = events.run();

        assert_eq!(
            fetches,
            [0, 5, 15, 35, 75, 155, 300].map(Duration::from_secs)
        );
    }

    #[test]
    fn stops_fetching_a_repository_that_has_gone() {
        let mut events = FakeEvents::new(vec![(minutes(0), power(PowerSource::Ac))], minutes(10));
        let script = Rc::clone(&events.events);
        let mut searches = 0;
        let mut fetches = 0;
        fetch_while_on_ac_power(
            ADAPTIVE,
            RETRY_FOR,
            &mut events,
            || {
                searches += 1;
                // It's deleted after the first search.
                Vec::from_iter((searches == 1).then(|| PathBuf::from("repo")))
            },
            |workspace| {
                fetches += 1;
                script.borrow_mut().push_front((
                    minutes(0),
                    Event::Fetched {
                        workspace: workspace.to_owned(),
                        outcome: Outcome::Failed,
                        updates: None,
                    },
                ));
            },
        );

        assert_eq!(fetches, 1);
        assert_eq!(searches, 2);
    }

    #[test]
    fn stops_retrying_after_succeeding() {
        let mut events = FakeEvents::new(vec![(minutes(0), power(PowerSource::Ac))], minutes(10));
        events.outcomes = [Outcome::Retryable, Outcome::Retryable].into();

        let fetches = events.run();

        assert_eq!(fetches, [0, 5, 15].map(Duration::from_secs));
    }

    #[test]
    fn does_not_retry_failures_that_will_not_pass() {
        let mut events = FakeEvents::new(
            vec![
                (minutes(0), power(PowerSource::Ac)),
                (minutes(5), Event::Network(false)),
                (minutes(6), Event::Network(true)),
            ],
            minutes(20),
        );
        events.outcomes = [Outcome::Failed].into();

        let fetches = events.run();

        assert_eq!(fetches, [minutes(0), minutes(15)]);
    }

    #[test]
    fn fetches_on_unlocking_soon_after_a_failure_that_will_not_pass() {
        let secs = Duration::from_secs;
        let mut events = FakeEvents::new(
            vec![
                (minutes(0), power(PowerSource::Ac)),
                (minutes(0), console(false)),
                (minutes(5), Event::Woke),
                // Unlocks the keychain, too, which may have the missing credentials.
                (minutes(5) + secs(3), console(true)),
            ],
            minutes(10),
        );
        events.outcomes = [Outcome::Succeeded, Outcome::Failed].into();

        let fetches = events.run();

        assert_eq!(fetches, [minutes(0), minutes(5), minutes(5) + secs(3)]);
    }

    #[test]
    fn does_not_retry_or_set_a_timer_off_ac_power() {
        let secs = Duration::from_secs;
        let mut events = FakeEvents::new(
            vec![
                (minutes(0), power(PowerSource::Ac)),
                (secs(2), power(PowerSource::Battery)),
                (minutes(2), power(PowerSource::Ac)),
            ],
            minutes(10),
        );
        events.outcomes = [Outcome::Retryable].into();

        let fetches = events.run();

        assert_eq!(fetches, [minutes(0), minutes(2)]);
        assert_eq!(events.timeouts_within(secs(2)..minutes(2)), [None]);
    }

    #[test]
    fn does_not_fetch_for_reconnecting_when_nothing_is_due() {
        let mut events = FakeEvents::new(
            vec![
                (minutes(0), power(PowerSource::Ac)),
                (minutes(5), Event::Network(false)),
                (minutes(6), Event::Network(true)),
                // Some other change to the connection.
                (minutes(7), Event::Network(true)),
            ],
            minutes(10),
        );

        let fetches = events.run();

        assert_eq!(fetches, [minutes(0)]);
    }

    #[test]
    fn does_not_fetch_after_waking_logging_in_or_unlocking_off_ac_power() {
        let mut events = FakeEvents::new(
            vec![
                (minutes(0), power(PowerSource::Battery)),
                (minutes(0), console(false)),
                (minutes(5), Event::Woke),
                (minutes(6), console(true)),
                (minutes(7), console(false)),
                (minutes(8), console(true)),
            ],
            minutes(30),
        );

        let fetches = events.run();

        assert_eq!(fetches, []);
        assert_eq!(events.timeouts_within(minutes(0)..minutes(30)), [None; 8]);
    }

    #[test]
    fn unplugging_while_offline_after_waking_cancels_its_fetch() {
        let mut events = FakeEvents::new(
            vec![
                (minutes(0), power(PowerSource::Ac)),
                (minutes(4), Event::Network(false)),
                (minutes(5), Event::Woke),
                (minutes(6), power(PowerSource::Battery)),
                (minutes(7), Event::Network(true)),
                // Not yet due.
                (minutes(8), power(PowerSource::Ac)),
            ],
            minutes(20),
        );

        let fetches = events.run();

        assert_eq!(fetches, [minutes(0), minutes(15)]);
    }

    #[test]
    fn notifications_come_from_a_channel() {
        let (sender, receiver) = mpsc::channel();
        let mut notifications = Notifications(receiver);

        sender.send(power(PowerSource::Battery)).unwrap();
        assert_eq!(
            notifications.wait(None),
            Wait::Event(power(PowerSource::Battery))
        );
        sender.send(Event::Woke).unwrap();
        assert_eq!(
            notifications.wait(Some(Duration::ZERO)),
            Wait::Event(Event::Woke)
        );
        assert_eq!(
            notifications.wait(Some(Duration::from_millis(1))),
            Wait::TimedOut
        );
        drop(sender);
        assert_eq!(notifications.wait(None), Wait::Closed);
        assert_eq!(notifications.wait(Some(Duration::ZERO)), Wait::Closed);
    }
}
