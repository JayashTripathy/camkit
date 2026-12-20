//! Faults that real cameras have, on a schedule, so that a test can check how players recover.
//! Only what the camera itself does wrong: loss, delay and jitter on the network are better made
//! with netem or Toxiproxy.

use std::time::Duration;
use tokio::time::Instant;

/// How long a fault without an end lasts: longer than anything is served.
const FOREVER: Duration = Duration::from_secs(10 * 365 * 24 * 3600);
const NANOSECOND: Duration = Duration::from_nanos(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// No video, though the connection stays open and requests are answered.
    Freeze,
    /// Players are dropped, and new connections refused, until it is over.
    Reboot,
    /// New players get 503 Service Unavailable; those watching go on.
    Busy,
    /// Every login is wrong, as after its password changed.
    Auth,
    /// The video goes on with a new SSRC, sequence numbers and timestamps, as after its encoder
    /// restarted. Over at once.
    Jump,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Freeze => "freeze",
            Kind::Reboot => "reboot",
            Kind::Busy => "busy",
            Kind::Auth => "auth",
            Kind::Jump => "jump",
        }
    }
}

/// One fault, as given on the command line.
#[derive(Clone, Debug, PartialEq)]
pub struct Fault {
    pub kind: Kind,
    /// The one camera it is for, starting with `/`; all of them without.
    pub path: Option<String>,
    /// After serving starts.
    pub start: Duration,
    /// `None` until camkit stops. Always zero for a jump.
    pub length: Option<Duration>,
    /// It happens again this long after each start; only once without.
    pub every: Option<Duration>,
}

impl Fault {
    /// `[PATH=]KIND@START[:SECONDS][/EVERY]`, in seconds, as in `live2=freeze@30:10/60`.
    pub fn parse(text: &str) -> Result<Fault, String> {
        let usage =
            || format!("--fault {text}: give KIND@START[:SECONDS][/EVERY], as in freeze@30:10/60");
        let (path, rest) = match text.split_once('=') {
            Some((path, rest)) => (Some(format!("/{}", path.trim_matches('/'))), rest),
            None => (None, text),
        };
        let (kind, time) = rest.split_once('@').ok_or_else(usage)?;
        let kind = match kind {
            "freeze" => Kind::Freeze,
            "reboot" => Kind::Reboot,
            "busy" => Kind::Busy,
            "auth" => Kind::Auth,
            "jump" => Kind::Jump,
            other => {
                return Err(format!(
                    "--fault {text}: there is no fault \"{other}\"; \
                     choose freeze, reboot, busy, auth or jump"
                ))
            }
        };
        let seconds = |text: &str| {
            let number: f64 = text.strip_suffix('s').unwrap_or(text).parse().ok()?;
            (0.0..4e9).contains(&number).then(|| Duration::from_secs_f64(number))
        };
        let (time, every) = match time.split_once('/') {
            Some((time, every)) => (time, Some(every)),
            None => (time, None),
        };
        let (start, length) = match time.split_once(':') {
            Some((start, length)) => (start, Some(length)),
            None => (time, None),
        };
        let start = seconds(start).ok_or_else(usage)?;
        let length = match (kind, length) {
            (Kind::Jump, Some(_)) => {
                return Err(format!("--fault {text}: a jump is over at once, so give no SECONDS"))
            }
            (Kind::Jump, None) => Some(Duration::ZERO),
            (_, None) => None,
            (_, Some(length)) => match seconds(length) {
                Some(length) if !length.is_zero() => Some(length),
                _ => return Err(usage()),
            },
        };
        let every = match every {
            None => None,
            Some(every) => {
                let every = seconds(every).filter(|every| !every.is_zero()).ok_or_else(usage)?;
                match length {
                    None => {
                        return Err(format!(
                            "--fault {text}: to repeat, it needs SECONDS, how long each time lasts"
                        ))
                    }
                    Some(length) if every <= length => {
                        return Err(format!(
                            "--fault {text}: it must repeat after more than the {} s it lasts",
                            length.as_secs_f64()
                        ))
                    }
                    Some(_) => Some(every),
                }
            }
        };
        Ok(Fault { kind, path, start, length, every })
    }

    pub fn is_for(&self, path: &str) -> bool {
        self.path.as_deref().is_none_or(|own| own == path)
    }

    fn lasts(&self) -> Duration {
        self.length.unwrap_or(FOREVER)
    }

    /// When it first starts at or after `time`. Times count from when serving started.
    fn start_from(&self, time: Duration) -> Option<Duration> {
        if time <= self.start {
            return Some(self.start);
        }
        let every = self.every?.as_nanos();
        let times = (time - self.start).as_nanos().div_ceil(every);
        Some(self.start + nanoseconds(times * every))
    }

    /// When it last started at or before `time`.
    fn start_before(&self, time: Duration) -> Option<Duration> {
        let since = time.checked_sub(self.start)?;
        let Some(every) = self.every else {
            return Some(self.start);
        };
        let times = since.as_nanos() / every.as_nanos();
        Some(self.start + nanoseconds(times * every.as_nanos()))
    }

    /// When it ends, if it is on at `time`.
    fn on_until(&self, time: Duration) -> Option<Duration> {
        let until = self.start_before(time)? + self.lasts();
        (time < until).then_some(until)
    }
}

fn nanoseconds(count: u128) -> Duration {
    Duration::from_nanos(u64::try_from(count).unwrap_or(u64::MAX))
}

/// Every fault, at the times they happen.
pub struct Schedule {
    faults: Vec<Fault>,
    /// When serving started, which fault times count from.
    start: Instant,
}

impl Schedule {
    pub fn new(faults: Vec<Fault>, start: Instant) -> Self {
        Self { faults, start }
    }

    fn since(&self, at: Instant) -> Duration {
        at.saturating_duration_since(self.start)
    }

    fn at(&self, time: Duration) -> Instant {
        self.start.checked_add(time).unwrap_or(self.start + FOREVER)
    }

    /// The faults of this kind for the camera at `path`; without a path, those for every camera.
    fn matching<'a>(
        &'a self,
        path: Option<&'a str>,
        kind: Kind,
    ) -> impl Iterator<Item = &'a Fault> {
        self.faults.iter().filter(move |fault| {
            fault.kind == kind && path.map_or(fault.path.is_none(), |path| fault.is_for(path))
        })
    }

    /// When the fault of this kind that is on at `at` ends, if one is.
    pub fn until(&self, path: &str, kind: Kind, at: Instant) -> Option<Instant> {
        let time = self.since(at);
        let until = self.matching(Some(path), kind).filter_map(|fault| fault.on_until(time)).max();
        until.map(|until| self.at(until))
    }

    pub fn is_on(&self, path: &str, kind: Kind, at: Instant) -> bool {
        self.until(path, kind, at).is_some()
    }

    /// The first time a fault of this kind starts, after `after`.
    pub fn next(&self, path: &str, kind: Kind, after: Instant) -> Option<Instant> {
        let time = self.since(after) + NANOSECOND;
        let next = self.matching(Some(path), kind).filter_map(|fault| fault.start_from(time)).min();
        next.map(|next| self.at(next))
    }

    /// Whether a fault of this kind starts in `(after, until]`.
    pub fn starts_between(&self, path: &str, kind: Kind, after: Instant, until: Instant) -> bool {
        self.next(path, kind, after).is_some_and(|next| next <= until)
    }

    /// The reboot of every camera at once that is on at `after`, or else the next: its start (no
    /// earlier than `after`) and end. One already on counts, so that it is never missed when it
    /// began a moment before, as one at 0 s always has.
    pub fn next_reboot_of_all(&self, after: Instant) -> Option<(Instant, Instant)> {
        let time = self.since(after);
        self.matching(None, Kind::Reboot)
            .filter_map(|fault| match fault.on_until(time) {
                Some(until) => Some((time, until)),
                None => {
                    let from = fault.start_from(time)?;
                    Some((from, from + fault.lasts()))
                }
            })
            .min()
            .map(|(from, until)| (self.at(from), self.at(until)))
    }

    /// The next moment after `after` (from the start, without) that faults start or end, and
    /// which: true for a start. Ends come first.
    pub fn next_moment(&self, after: Option<Instant>) -> Option<(Instant, Vec<(&Fault, bool)>)> {
        let time = after.map_or(Duration::ZERO, |after| self.since(after) + NANOSECOND);
        let mut found = Vec::new();
        for fault in &self.faults {
            let next = fault.start_from(time);
            found.extend(next.map(|start| (start, fault, true)));
            if let Some(length) = fault.length.filter(|length| !length.is_zero()) {
                // The end of the time that is on now, or else of the next.
                let on = fault.start_before(time).map(|start| start + length);
                let end = on.filter(|end| *end >= time).or(next.map(|start| start + length));
                found.extend(end.map(|end| (end, fault, false)));
            }
        }
        let first = found.iter().map(|moment| moment.0).min()?;
        let mut now: Vec<(&Fault, bool)> = found
            .into_iter()
            .filter(|moment| moment.0 == first)
            .map(|(_, fault, is_start)| (fault, is_start))
            .collect();
        now.sort_by_key(|moment| moment.1);
        Some((self.at(first), now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn faults_are_read() {
        let fault = Fault::parse("freeze@30:10").unwrap();
        assert_eq!(fault.kind, Kind::Freeze);
        assert_eq!(fault.path, None);
        assert_eq!(fault.start, Duration::from_secs(30));
        assert_eq!(fault.length, Some(Duration::from_secs(10)));

        let fault = Fault::parse("live2=reboot@1.5s").unwrap();
        assert_eq!(fault.path.as_deref(), Some("/live2"));
        assert_eq!(fault.start, Duration::from_millis(1500));
        assert_eq!(fault.length, None);
        assert_eq!(Fault::parse("/cam/1/=jump@0").unwrap().path.as_deref(), Some("/cam/1"));

        let fault = Fault::parse("cam/1=reboot@60:10/300").unwrap();
        assert_eq!(fault.path.as_deref(), Some("/cam/1"));
        assert_eq!(fault.every, Some(Duration::from_secs(300)));
        assert_eq!(Fault::parse("jump@0/2").unwrap().every, Some(Duration::from_secs(2)));
        assert_eq!(Fault::parse("busy@0:1").unwrap().every, None);

        let bad = ["freeze", "melt@3", "freeze@-1", "freeze@3:0", "jump@3:1", "busy@x", "auth@1:"];
        let repeats = ["freeze@1/5", "freeze@1:5/5", "freeze@1:5/3", "freeze@1:1/0", "jump@1/"];
        for bad in bad.iter().chain(&repeats) {
            assert!(Fault::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn schedules_say_what_is_on_when() {
        let start = Instant::now();
        let second = Duration::from_secs(1);
        let faults = ["freeze@2:3", "live2=busy@1", "reboot@10:1", "live1=reboot@20:1", "jump@4"];
        let faults = faults.iter().map(|text| Fault::parse(text).unwrap()).collect();
        let schedule = Schedule::new(faults, start);
        let at = |seconds: u64| start + second * seconds as u32;

        assert!(!schedule.is_on("/live1", Kind::Freeze, at(1)));
        assert_eq!(schedule.until("/live1", Kind::Freeze, at(2)), Some(at(5)));
        assert!(!schedule.is_on("/live1", Kind::Freeze, at(5)));
        assert!(schedule.is_on("/live2", Kind::Busy, at(1000)));
        assert!(!schedule.is_on("/live1", Kind::Busy, at(1000)));

        assert_eq!(schedule.next("/live1", Kind::Reboot, at(10)), Some(at(20)));
        assert_eq!(schedule.next("/live2", Kind::Reboot, at(10)), None);
        assert_eq!(schedule.next_reboot_of_all(at(0)), Some((at(10), at(11))));
        assert_eq!(schedule.next_reboot_of_all(at(11)), None);
        // One already on is still found, from now until it ends.
        assert_eq!(
            schedule.next_reboot_of_all(at(10) + second / 2),
            Some((at(10) + second / 2, at(11)))
        );

        assert!(schedule.starts_between("/live1", Kind::Jump, at(3), at(4)));
        assert!(!schedule.starts_between("/live1", Kind::Jump, at(4), at(5)));
    }

    #[test]
    fn repeated_faults_come_back() {
        let start = Instant::now();
        let at = |seconds: f64| start + Duration::from_secs_f64(seconds);
        let faults = ["freeze@2:1/5", "reboot@0:1/10", "jump@3/4"];
        let faults = faults.iter().map(|text| Fault::parse(text).unwrap()).collect();
        let schedule = Schedule::new(faults, start);

        // Freezes from 2 to 3, 7 to 8, 12 to 13…
        let frozen = |seconds| schedule.is_on("/live", Kind::Freeze, at(seconds));
        assert_eq!(
            [1.9, 2.0, 2.9, 3.0, 6.9, 7.5, 8.0, 502.5].map(frozen),
            [false, true, true, false, false, true, false, true]
        );
        assert_eq!(schedule.until("/live", Kind::Freeze, at(7.5)), Some(at(8.0)));
        assert_eq!(schedule.next("/live", Kind::Freeze, at(2.0)), Some(at(7.0)));
        assert_eq!(schedule.next_reboot_of_all(at(0.0)), Some((at(0.0), at(1.0))));
        assert_eq!(schedule.next_reboot_of_all(at(1.0)), Some((at(10.0), at(11.0))));
        assert!(schedule.starts_between("/live", Kind::Jump, at(10.0), at(11.0)));
        assert!(!schedule.starts_between("/live", Kind::Jump, at(11.0), at(14.9)));

        // Every start and end, in order, without end.
        let mut after = None;
        let mut said = Vec::new();
        while said.len() < 12 {
            let (moment, faults) = schedule.next_moment(after).unwrap();
            after = Some(moment);
            for (fault, is_start) in faults {
                let seconds = (moment - start).as_secs_f64();
                said.push((seconds, fault.kind.name(), is_start));
            }
        }
        assert_eq!(
            said[..12],
            [
                (0.0, "reboot", true),
                (1.0, "reboot", false),
                (2.0, "freeze", true),
                (3.0, "freeze", false),
                (3.0, "jump", true),
                (7.0, "freeze", true),
                (7.0, "jump", true),
                (8.0, "freeze", false),
                (10.0, "reboot", true),
                (11.0, "reboot", false),
                (11.0, "jump", true),
                (12.0, "freeze", true),
            ]
        );
    }
}
