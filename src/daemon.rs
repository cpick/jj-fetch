//! Fetching periodically, and when the user returns to the computer, while on AC power.

use std::convert::Infallible;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, SystemTime};

use crate::log::log;
use crate::power::{self, PowerSource};
use crate::retry::{Backoff, Outcome, Scope};
use crate::{console, network, run_loop, wake};

/// How recently a fetch must have started for waking, logging in, or unlocking not to cause
/// another: long enough that waking and then unlocking cause just one.
pub const RECENT: Duration = Duration::from_secs(60);

/// Calls `fetch` `interval` after the last fetch completed, and when the computer wakes or the user
/// logs in or unlocks it, while on AC power and online, forever. Retries failures that may pass for
/// up to `retry_for`.
///
/// Rather than checking the power source and network periodically, it waits for macOS to say that
/// they changed. So off AC power or offline, it sets no timers. Returns only if it can't watch for
/// events.
pub fn run(
    interval: Duration,
    retry_for: Duration,
    mut fetch: impl FnMut(Scope) -> Outcome + Send + 'static,
) -> String {
    log!(
        "fetching {} after each fetch completes, and on waking, logging in, and unlocking, while on \
         AC power",
        humantime::format_duration(interval)
    );
    let (sender, receiver) = mpsc::channel();
    // Fetch on another thread, leaving this one to wait in its run loop for notifications.
    thread::spawn(move || {
        fetch_while_on_ac_power(
            interval,
            retry_for,
            &mut Notifications(receiver),
            &mut fetch,
        );
    });
    let Err(error) = watch(sender);
    error
}

/// Sends events to `sender`, starting with the current power source, console, and network, forever.
///
/// Returns only if it can't subscribe to the notifications.
fn watch(sender: Sender<Event>) -> Result<Infallible, String> {
    // Sending only fails if the fetching thread has gone, which only a panic (aborting) could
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

/// Something that happened that may call for a fetch.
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

/// Calls `fetch` `interval` after the last fetch completed, and when the computer wakes or the user
/// logs in or unlocks it, while `events` last said the computer is on AC power and online, until
/// `events` closes.
///
/// Failures that may pass are retried, with exponential backoff, for up to `retry_for`.
///
/// A fetch that comes due while offline starts as soon as there's a connection, as does another
/// try at one that failed, for a reason that may pass, before the connection was lost.
///
/// Off AC power or offline, it waits for an event without a timeout, so it doesn't wake the CPU
/// until something changes.
pub fn fetch_while_on_ac_power(
    interval: Duration,
    retry_for: Duration,
    events: &mut impl Events,
    mut fetch: impl FnMut(Scope) -> Outcome,
) {
    let mut schedule = Schedule::new(interval, retry_for);
    let mut source = None;
    let mut console = None;
    let mut online = None;
    loop {
        let timeout = if source == Some(Ok(PowerSource::Ac)) && online == Some(true) {
            let now = events.now();
            if let Some(scope) = schedule.due(now) {
                let outcome = fetch(scope);
                schedule.record_fetch(scope, now, events.now(), outcome);
                continue;
            }
            Some(schedule.until_due(now))
        } else {
            None
        };

        let fetch_because = match events.wait(timeout) {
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
                    schedule.cancel_request();
                }
                source = Some(new_source);
                None
            }
            Wait::Event(Event::Woke) => {
                (!schedule.fetched_recently(events.now())).then_some("woke from sleep")
            }
            Wait::Event(Event::Console(new_console)) => {
                // Only a change known to be from inactive to active counts.
                let returned = console == Some(Ok(false)) && new_console == Ok(true);
                if let Err(error) = &new_console
                    && console.as_ref() != Some(&new_console)
                {
                    log!("couldn't read the console's users: {error}");
                }
                console = Some(new_console);
                (returned && !schedule.fetched_recently(events.now()))
                    .then_some("logged in or unlocked")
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
                (reconnected && schedule.last_outcome() == Some(Outcome::Retryable))
                    .then_some("the last fetch failed")
            }
            Wait::TimedOut => None,
            Wait::Closed => return,
        };
        if let Some(reason) = fetch_because
            && source == Some(Ok(PowerSource::Ac))
            && schedule.request_fetch()
        {
            let when = if online == Some(true) {
                ""
            } else {
                " once online"
            };
            log!("{reason}: fetching{when}");
        }
    }
}

/// Tracks when fetches are due.
pub struct Schedule {
    interval: Duration,
    retry_for: Duration,
    last_fetch: Option<LastFetch>,
    /// Whether a fetch was asked for since the last one.
    requested: bool,
}

/// The last fetch of every repository, and any retries since.
struct LastFetch {
    started: SystemTime,
    /// When it, or its last retry so far, completed.
    finished: SystemTime,
    outcome: Outcome,
    backoff: Backoff,
    retry_at: Option<SystemTime>,
}

impl Schedule {
    pub fn new(interval: Duration, retry_for: Duration) -> Self {
        Schedule {
            interval,
            retry_for,
            last_fetch: None,
            requested: false,
        }
    }

    /// What's due to be fetched at `now`, if anything.
    pub fn due(&self, now: SystemTime) -> Option<Scope> {
        if self.until_fetch(now).is_zero() {
            Some(Scope::All)
        } else if self.until_due(now).is_zero() {
            Some(Scope::Retryable)
        } else {
            None
        }
    }

    /// How long until a fetch or a retry is due, from `now`.
    pub fn until_due(&self, now: SystemTime) -> Duration {
        let until_fetch = self.until_fetch(now);
        match self.last_fetch.as_ref().and_then(|last| last.retry_at) {
            // An error means that the time to retry has passed.
            Some(retry_at) => until_fetch.min(retry_at.duration_since(now).unwrap_or_default()),
            None => until_fetch,
        }
    }

    /// How long until a fetch of every repository is due, from `now`.
    fn until_fetch(&self, now: SystemTime) -> Duration {
        if self.requested {
            return Duration::ZERO;
        }
        let Some(last) = &self.last_fetch else {
            return Duration::ZERO;
        };
        // An error means the clock went backwards, making the time since unknowable.
        now.duration_since(last.finished)
            .map_or(Duration::ZERO, |elapsed| {
                self.interval.saturating_sub(elapsed)
            })
    }

    /// Whether a fetch that succeeded started within `RECENT` of `now`.
    pub fn fetched_recently(&self, now: SystemTime) -> bool {
        self.last_fetch.as_ref().is_some_and(|last| {
            last.outcome == Outcome::Succeeded
                // An error means the clock went backwards, making the time since unknowable.
                && now
                    .duration_since(last.started)
                    .is_ok_and(|elapsed| elapsed < RECENT)
        })
    }

    /// What came of the last fetch, if there was one.
    pub fn last_outcome(&self) -> Option<Outcome> {
        self.last_fetch.as_ref().map(|last| last.outcome)
    }

    /// Records a fetch, and schedules a retry if that may help.
    ///
    /// A fetch of every repository satisfies any request.
    pub fn record_fetch(
        &mut self,
        scope: Scope,
        started: SystemTime,
        finished: SystemTime,
        outcome: Outcome,
    ) {
        let last = match (scope, self.last_fetch.take()) {
            (Scope::Retryable, Some(last)) => last,
            _ => {
                self.requested = false;
                LastFetch {
                    started,
                    finished,
                    outcome,
                    backoff: Backoff::new(self.retry_for),
                    retry_at: None,
                }
            }
        };
        let last = self.last_fetch.insert(last);
        last.finished = finished;
        last.outcome = outcome;
        last.retry_at = if outcome == Outcome::Retryable {
            last.backoff.next_delay(finished).map(|d| finished + d)
        } else {
            None
        };
    }

    /// Asks for a fetch right away, unless one is already asked for. Returns whether it wasn't.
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
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    use super::*;

    const INTERVAL: Duration = Duration::from_secs(15 * 60);
    const RETRY_FOR: Duration = Duration::from_secs(5 * 60);

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + secs)
    }

    fn minutes(minutes: u64) -> Duration {
        Duration::from_secs(minutes * 60)
    }

    #[test]
    fn is_due_before_the_first_fetch() {
        assert_eq!(
            Schedule::new(INTERVAL, RETRY_FOR).due(at(0)),
            Some(Scope::All)
        );
    }

    #[test]
    fn is_due_once_the_interval_has_passed() {
        let mut schedule = Schedule::new(INTERVAL, RETRY_FOR);
        schedule.record_fetch(Scope::All, at(0), at(0), Outcome::Succeeded);

        assert_eq!(schedule.due(at(0)), None);
        assert_eq!(schedule.due(at(INTERVAL.as_secs() - 1)), None);
        assert_eq!(schedule.due(at(INTERVAL.as_secs())), Some(Scope::All));
        assert_eq!(schedule.due(at(10 * INTERVAL.as_secs())), Some(Scope::All));
    }

    #[test]
    fn counts_the_interval_from_when_the_last_fetch_completed() {
        let mut schedule = Schedule::new(INTERVAL, RETRY_FOR);
        schedule.record_fetch(Scope::All, at(0), at(60), Outcome::Succeeded);

        assert_eq!(schedule.until_due(at(60)), INTERVAL);
        assert_eq!(schedule.due(at(INTERVAL.as_secs())), None);
        assert_eq!(schedule.due(at(60 + INTERVAL.as_secs())), Some(Scope::All));
    }

    #[test]
    fn is_due_after_the_clock_goes_backwards() {
        let mut schedule = Schedule::new(INTERVAL, RETRY_FOR);
        schedule.record_fetch(Scope::All, at(100), at(100), Outcome::Succeeded);

        assert_eq!(schedule.due(at(99)), Some(Scope::All));
    }

    #[test]
    fn counts_down_until_due() {
        let mut schedule = Schedule::new(INTERVAL, RETRY_FOR);
        assert_eq!(schedule.until_due(at(0)), Duration::ZERO);

        schedule.record_fetch(Scope::All, at(100), at(100), Outcome::Succeeded);

        assert_eq!(schedule.until_due(at(100)), INTERVAL);
        assert_eq!(schedule.until_due(at(160)), INTERVAL - minutes(1));
        assert_eq!(
            schedule.until_due(at(100 + INTERVAL.as_secs())),
            Duration::ZERO
        );
        assert_eq!(schedule.until_due(at(100_000)), Duration::ZERO);
        assert_eq!(schedule.until_due(at(99)), Duration::ZERO);
    }

    /// Plays back scripted events in virtual time, recording how the daemon waits.
    struct FakeEvents {
        clock: Rc<Cell<SystemTime>>,
        /// When each event happens, relative to the start.
        events: VecDeque<(Duration, Event)>,
        /// When to close, if not already waiting for an event that'll never come.
        end: Duration,
        /// How long each fetch of the repository takes.
        fetch_time: Duration,
        /// What comes of each fetch of the repository. Any more succeed.
        outcomes: VecDeque<Outcome>,
        /// When the daemon fetched another repository, whose fetches succeed instantly.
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
                events,
                end,
                fetch_time: Duration::ZERO,
                outcomes: VecDeque::new(),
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
            let mut outcomes = std::mem::take(&mut self.outcomes);
            let mut fetches = Vec::new();
            let mut other_fetches = Vec::new();
            fetch_while_on_ac_power(INTERVAL, RETRY_FOR, self, |scope| {
                let elapsed = clock.get().duration_since(at(0)).unwrap();
                fetches.push(elapsed);
                if scope == Scope::All {
                    other_fetches.push(elapsed);
                }
                clock.set(clock.get() + fetch_time);
                outcomes.pop_front().unwrap_or(Outcome::Succeeded)
            });
            self.other_fetches = other_fetches;
            fetches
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
            match self.events.front() {
                Some((event_at, _)) if deadline.is_none_or(|deadline| *event_at <= deadline) => {
                    let (event_at, event) = self.events.pop_front().unwrap();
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
