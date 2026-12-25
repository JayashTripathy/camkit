//! Faults that real cameras have, on a schedule, so that a test can check how players recover.
//! Mostly what the camera itself does wrong. Packet loss is here too, per camera and without root,
//! but delay and jitter on the network are better made with netem or Toxiproxy.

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
    /// Gone without a word, as when its power or cable is cut: connections stay open but nothing
    /// comes, requests are not answered and new connections hear nothing, ONVIF too. When it is
    /// back it has forgotten them, and resets them as a rebooted computer would.
    Vanish,
    /// Some of the video packets are lost: `amount` percent of them.
    Loss,
    /// Its RTP timestamps step by `amount` seconds, backwards when negative, with the same SSRC
    /// and sequence numbers, as when its clock is set by NTP. Over at once.
    Clock,
}

/// Every kind, as they are written.
pub const KINDS: [Kind; 8] = [
    Kind::Freeze,
    Kind::Reboot,
    Kind::Busy,
    Kind::Auth,
    Kind::Jump,
    Kind::Vanish,
    Kind::Loss,
    Kind::Clock,
];

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Freeze => "freeze",
            Kind::Reboot => "reboot",
            Kind::Busy => "busy",
            Kind::Auth => "auth",
            Kind::Jump => "jump",
            Kind::Vanish => "vanish",
            Kind::Loss => "loss",
            Kind::Clock => "clock",
        }
    }

    /// Over the moment it starts.
    fn is_instant(self) -> bool {
        matches!(self, Kind::Jump | Kind::Clock)
    }
}

/// Most cameras one fault can name by a range, so that a typo cannot fill the memory.
const MAX_RANGE: u64 = 100_000;

/// One fault, as given on the command line.
#[derive(Clone, Debug, PartialEq)]
pub struct Fault {
    pub kind: Kind,
    /// The cameras it is for, sorted, each starting with `/`; all of them without.
    pub paths: Option<Vec<String>>,
    /// Those cameras as they were written, to read again once it is known which there are.
    names: Option<String>,
    /// The percent lost, or the seconds the clock steps; 0 for the other kinds.
    pub amount: f64,
    /// After serving starts.
    pub start: Duration,
    /// `None` until camkit stops. Always zero for a jump.
    pub length: Option<Duration>,
    /// It happens again this long after each start; only once without.
    pub every: Option<Duration>,
}

impl Fault {
    /// `[PATHS=]KIND[:AMOUNT]@START[:SECONDS][/EVERY]`, in seconds, as in `live2=freeze@30:10/60`,
    /// `live1-50=loss:10%@5:20` or `live1,live7=clock:-30@60`.
    pub fn parse(text: &str) -> Result<Fault, String> {
        let usage = || {
            format!("--fault {text}: give [PATHS=]KIND[:AMOUNT]@START[:SECONDS][/EVERY], as in freeze@30:10/60")
        };
        let (names, rest) = match text.split_once('=') {
            Some((names, rest)) => (Some(names), rest),
            None => (None, text),
        };
        let paths = names.map(|names| parse_paths(names, &[])).transpose();
        let paths = paths.map_err(|e| format!("--fault {text}: {e}"))?;
        let (kind, time) = rest.split_once('@').ok_or_else(usage)?;
        let (kind, amount) = match kind.split_once(':') {
            Some((kind, amount)) => (kind, Some(amount)),
            None => (kind, None),
        };
        let kinds = KINDS.map(Kind::name).join(", ");
        let kind = KINDS.into_iter().find(|known| known.name() == kind).ok_or_else(|| {
            format!("--fault {text}: there is no fault \"{kind}\"; choose one of {kinds}")
        })?;
        let amount = match (kind, amount) {
            (Kind::Loss, Some(amount)) => {
                let percent: f64 =
                    amount.strip_suffix('%').unwrap_or(amount).parse().unwrap_or(-1.0);
                if !(percent > 0.0 && percent <= 100.0) {
                    return Err(format!("--fault {text}: loss is a percent, more than 0 and up to 100, as in loss:10%"));
                }
                percent
            }
            (Kind::Clock, Some(amount)) => {
                let seconds: f64 =
                    amount.strip_suffix('s').unwrap_or(amount).parse().unwrap_or(0.0);
                // Within what a 32-bit timestamp at 90 kHz can step: about 6 hours each way.
                if seconds == 0.0 || !(-23_000.0..=23_000.0).contains(&seconds) {
                    return Err(format!("--fault {text}: give the seconds the clock steps, not 0 and less than 23000, as in clock:-30"));
                }
                seconds
            }
            (Kind::Loss, None) => {
                return Err(format!("--fault {text}: say how much is lost, as in loss:10%@{time}"))
            }
            (Kind::Clock, None) => {
                return Err(format!(
                    "--fault {text}: say how far the clock steps, as in clock:-30@{time}"
                ))
            }
            (_, Some(_)) => return Err(format!("--fault {text}: {} takes no amount", kind.name())),
            (_, None) => 0.0,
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
            (kind, Some(_)) if kind.is_instant() => {
                let name = kind.name();
                return Err(format!("--fault {text}: {name} is over at once, so give no SECONDS"));
            }
            (kind, None) if kind.is_instant() => Some(Duration::ZERO),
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
        Ok(Fault { kind, paths, names: names.map(String::from), amount, start, length, every })
    }

    /// The same fault, now that it is known which cameras there are: one whose own name looks like
    /// a range, as `cam1-2` does, is that camera.
    pub fn among(&self, cameras: &[String]) -> Result<Fault, String> {
        let names = self.names.as_deref();
        let paths = names.map(|names| parse_paths(names, cameras)).transpose()?;
        Ok(Fault { paths, ..self.clone() })
    }

    pub fn is_for(&self, path: &str) -> bool {
        self.paths
            .as_ref()
            .is_none_or(|paths| paths.binary_search_by(|own| own.as_str().cmp(path)).is_ok())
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

/// `live2`, `live1,live7` or `live1-50`, each part with or without `/`, as paths with one. What is
/// the name of one of `cameras` is never taken apart. What cannot be a range is a name, too.
fn parse_paths(text: &str, cameras: &[String]) -> Result<Vec<String>, String> {
    let whole = format!("/{}", text.trim().trim_matches('/'));
    if cameras.contains(&whole) {
        return Ok(vec![whole]);
    }
    let mut paths = Vec::new();
    for part in text.split(',') {
        let part = part.trim().trim_matches('/');
        if part.is_empty() {
            return Err("a camera is missing before the =".into());
        }
        let path = format!("/{part}");
        if cameras.contains(&path) {
            paths.push(path);
            continue;
        }
        // A range is a name ending in digits, a dash, and more digits: live1-50.
        let range = part.rsplit_once('-').and_then(|(from, to)| {
            let digits = from.len() - from.trim_end_matches(|c: char| c.is_ascii_digit()).len();
            let (name, first) = from.split_at(from.len() - digits);
            let first: u64 = first.parse().ok()?;
            let last: u64 = to.parse().ok().filter(|_| to.bytes().all(|b| b.is_ascii_digit()))?;
            Some((name, first, last))
        });
        match range {
            Some((name, first, last)) if first <= last && last - first < MAX_RANGE => {
                paths.extend((first..=last).map(|n| format!("/{name}{n}")));
            }
            _ => paths.push(path),
        }
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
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
            fault.kind == kind && path.map_or(fault.paths.is_none(), |path| fault.is_for(path))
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

    /// Whether a fault of this kind is on for every camera at once.
    pub fn is_on_for_all(&self, kind: Kind, at: Instant) -> bool {
        let time = self.since(at);
        self.matching(None, kind).any(|fault| fault.on_until(time).is_some())
    }

    /// The largest amount of the faults of this kind on at `at`, if one is.
    pub fn amount(&self, path: &str, kind: Kind, at: Instant) -> Option<f64> {
        let time = self.since(at);
        let on = self.matching(Some(path), kind).filter(|fault| fault.on_until(time).is_some());
        on.map(|fault| fault.amount).reduce(f64::max)
    }

    /// The sum of the amounts of the faults of this kind that start in `(after, until]`, each
    /// counted once however often it repeats there.
    pub fn amount_starting(&self, path: &str, kind: Kind, after: Instant, until: Instant) -> f64 {
        let time = self.since(after) + NANOSECOND;
        let until = self.since(until);
        let starting = self
            .matching(Some(path), kind)
            .filter(|fault| fault.start_from(time).is_some_and(|start| start <= until));
        starting.map(|fault| fault.amount).sum()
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
        assert_eq!(fault.paths, None);
        assert_eq!(fault.start, Duration::from_secs(30));
        assert_eq!(fault.length, Some(Duration::from_secs(10)));

        let fault = Fault::parse("live2=reboot@1.5s").unwrap();
        assert_eq!(fault.paths, Some(vec!["/live2".to_string()]));
        assert_eq!(fault.start, Duration::from_millis(1500));
        assert_eq!(fault.length, None);
        assert_eq!(Fault::parse("/cam/1/=jump@0").unwrap().paths, Some(vec!["/cam/1".into()]));

        let fault = Fault::parse("cam/1=reboot@60:10/300").unwrap();
        assert_eq!(fault.paths, Some(vec!["/cam/1".to_string()]));
        assert_eq!(fault.every, Some(Duration::from_secs(300)));
        assert_eq!(Fault::parse("jump@0/2").unwrap().every, Some(Duration::from_secs(2)));
        assert_eq!(Fault::parse("busy@0:1").unwrap().every, None);

        let bad = ["freeze", "melt@3", "freeze@-1", "freeze@3:0", "jump@3:1", "busy@x", "auth@1:"];
        let bad = bad.iter().chain(&[
            "loss@1",
            "loss:0@1",
            "loss:101%@1",
            "loss:x@1",
            "clock@1",
            "clock:0@1",
            "clock:-30@1:5",
            "freeze:5@1",
            "=freeze@1",
        ]);
        let repeats = ["freeze@1/5", "freeze@1:5/5", "freeze@1:5/3", "freeze@1:1/0", "jump@1/"];
        for bad in bad.chain(&repeats) {
            assert!(Fault::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn amounts_and_sets_of_cameras_are_read() {
        let fault = Fault::parse("live1-3,live7=loss:12.5%@5:20").unwrap();
        assert_eq!((fault.kind, fault.amount), (Kind::Loss, 12.5));
        let paths = ["/live1", "/live2", "/live3", "/live7"].map(String::from).to_vec();
        assert_eq!(fault.paths, Some(paths));
        assert!(fault.is_for("/live2") && !fault.is_for("/live4"));
        assert_eq!(Fault::parse("loss:10@0").unwrap().amount, 10.0);

        let fault = Fault::parse("clock:-30@60/3600").unwrap();
        assert_eq!((fault.kind, fault.amount), (Kind::Clock, -30.0));
        assert_eq!(fault.length, Some(Duration::ZERO));
        assert_eq!(
            Fault::parse("cam/1-2=vanish@1:4").unwrap().paths.unwrap(),
            ["/cam/1", "/cam/2"]
        );
        // A dash that is not a range of numbers is part of the name.
        assert_eq!(Fault::parse("front-door=busy@1").unwrap().paths.unwrap(), ["/front-door"]);
        assert_eq!(Fault::parse("cam-1=busy@1").unwrap().paths.unwrap(), ["/cam-1"]);
        // Nor is one that goes backwards or is far too long.
        for name in ["live9-2", "live1-999999"] {
            let fault = Fault::parse(&format!("{name}=busy@1")).unwrap();
            assert_eq!(fault.paths.unwrap(), [format!("/{name}")]);
        }
    }

    #[test]
    fn cameras_named_like_a_range_are_found() {
        let among = |names: &str, cameras: &[&str]| {
            let cameras: Vec<String> = cameras.iter().map(|c| c.to_string()).collect();
            Fault::parse(&format!("{names}=busy@1")).unwrap().among(&cameras).unwrap().paths
        };
        let paths = |paths: &[&str]| Some(paths.iter().map(|p| p.to_string()).collect());
        assert_eq!(among("cam1-2", &["/cam1-2"]), paths(&["/cam1-2"]));
        assert_eq!(among("cam9-2", &["/cam9-2"]), paths(&["/cam9-2"]));
        assert_eq!(among("a,b", &["/a,b"]), paths(&["/a,b"]));
        let sites = ["/site1-1", "/site1-2", "/site1-3"];
        assert_eq!(among("site1-2", &sites), paths(&["/site1-2"]));
        assert_eq!(among("site1-1,site1-3", &sites), paths(&["/site1-1", "/site1-3"]));
        assert_eq!(among("site1-1-3", &sites), paths(&sites));
        assert_eq!(among("live1-2", &["/live1", "/live2"]), paths(&["/live1", "/live2"]));
        assert_eq!(Fault::parse("busy@1").unwrap().among(&[]).unwrap().paths, None);
    }

    #[test]
    fn amounts_are_on_when_their_fault_is() {
        let start = Instant::now();
        let at = |seconds: f64| start + Duration::from_secs_f64(seconds);
        let faults = ["loss:10%@1:2", "live2=loss:50%@2:1", "clock:-5@3/10", "live2=clock:2@3"];
        let faults = faults.iter().map(|text| Fault::parse(text).unwrap()).collect();
        let schedule = Schedule::new(faults, start);
        assert_eq!(schedule.amount("/live1", Kind::Loss, at(0.5)), None);
        assert_eq!(schedule.amount("/live1", Kind::Loss, at(2.5)), Some(10.0));
        assert_eq!(schedule.amount("/live2", Kind::Loss, at(2.5)), Some(50.0));
        assert_eq!(schedule.amount("/live2", Kind::Loss, at(3.5)), None);
        assert_eq!(schedule.amount_starting("/live1", Kind::Clock, at(2.9), at(3.1)), -5.0);
        assert_eq!(schedule.amount_starting("/live2", Kind::Clock, at(2.9), at(3.1)), -3.0);
        assert_eq!(schedule.amount_starting("/live1", Kind::Clock, at(3.0), at(12.9)), 0.0);
        assert_eq!(schedule.amount_starting("/live1", Kind::Clock, at(3.0), at(13.0)), -5.0);
        assert!(schedule.is_on_for_all(Kind::Loss, at(1.5)));
        assert!(!schedule.is_on_for_all(Kind::Vanish, at(1.5)));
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
