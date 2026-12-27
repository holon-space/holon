//! Drawn calendars, their iCalendar text and an oracle that counts day by day.
//!
//! The oracle reads the drawn [`Calendar`], never the text, and uses neither
//! the `rrule` crate nor a function of `holon_mcp_client::ics`.
//!
//! What [`Entry::is_drawn`] and [`calendar`] leave out, and the step that adds
//! it:
//! - an all-day series whose written end lies across a clock change, and a day
//!   whose midnight the clock change skips or repeats (ranking-8);
//! - an entry that lies over a border of the range: drawn, but its row is open
//!   either way, see [`Place::Open`] (ranking-7);
//! - `RDATE` (ranking-6) and entries that the decoder refuses (ranking-5);
//! - a timed series with an entry at a skipped local time, or at a repeated one
//!   on a day whose midnight is repeated too: the `rrule` crate does not follow
//!   RFC 5545, 3.3.10 there.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use chrono::DateTime;
use chrono::Datelike;
use chrono::Days;
use chrono::Duration;
use chrono::Local;
use chrono::LocalResult;
use chrono::NaiveDate;
use chrono::NaiveDateTime;
use chrono::NaiveTime;
use chrono::Offset;
use chrono::SecondsFormat;
use chrono::TimeZone;
use chrono::Utc;
use chrono::Weekday;
use chrono_tz::Tz;
use holon_mcp_client::ics::IcsWindow;
use holon_mcp_client::ics::decode;
use proptest::prelude::*;
use proptest::sample::select;
use proptest::strategy::ValueTree;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

const ZONES: [Tz; 6] = [
    Tz::UTC,
    Tz::Europe__Berlin,
    Tz::America__New_York,
    Tz::America__Havana,
    Tz::Pacific__Kiritimati,
    Tz::Australia__Lord_Howe,
];

#[derive(Debug, Clone)]
struct Calendar {
    zone: Option<Tz>,
    now: DateTime<Utc>,
    entries: Vec<Entry>,
}

#[derive(Debug, Clone)]
struct Entry {
    first: First,
    /// Days of an all-day entry, hours of a timed one.
    length: Option<i64>,
    rule: Option<Rule>,
    excluded: Option<NaiveDate>,
    changed: Option<Change>,
}

#[derive(Debug, Clone, Copy)]
enum First {
    Day(NaiveDate),
    Time(NaiveDateTime, Written),
}

/// How a timed value says its zone.
#[derive(Debug, Clone, Copy)]
enum Written {
    Utc,
    Floating,
    Own(Tz),
}

#[derive(Debug, Clone)]
struct Rule {
    names: Names,
    interval: u32,
    end: End,
}

#[derive(Debug, Clone, PartialEq)]
enum Names {
    Daily,
    Weekly(BTreeSet<u8>),
    Monthly,
    Yearly,
}

#[derive(Debug, Clone, Copy)]
enum End {
    Never,
    Count(usize),
    Until(Form, NaiveDateTime),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Form {
    Date,
    Local,
    Utc,
    LateUtc,
}

const FORMS: [Form; 4] = [Form::Date, Form::Local, Form::Utc, Form::LateUtc];

/// The entry of day `of` is moved by `days`.
#[derive(Debug, Clone, Copy)]
struct Change {
    of: NaiveDate,
    days: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Row {
    id: String,
    start: String,
    end: Option<String>,
    all_day: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Place {
    In,
    Out,
    /// Over a border of the range: a row and no row are both accepted.
    Open,
}

fn instant(local: NaiveDateTime, zone: Tz) -> Option<DateTime<Utc>> {
    zone.from_local_datetime(&local)
        .earliest()
        .map(|at| at.with_timezone(&Utc))
}

/// The moment of an entry. A skipped time has the offset from before the clock
/// change (RFC 5545, 3.3.5).
fn moment(local: NaiveDateTime, zone: Tz) -> DateTime<Utc> {
    let day = Duration::days(1);
    instant(local, zone)
        .unwrap_or_else(|| instant(local - day, zone).expect("the day before has this time") + day)
}

fn midnight(day: NaiveDate) -> NaiveDateTime {
    day.and_time(NaiveTime::MIN)
}

fn is_single(local: NaiveDateTime, zone: Tz) -> bool {
    matches!(zone.from_local_datetime(&local), LocalResult::Single(_))
}

fn rfc3339(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn offset(at: DateTime<Utc>, zone: Tz) -> i32 {
    zone.offset_from_utc_datetime(&at.naive_utc())
        .fix()
        .local_minus_utc()
}

impl Entry {
    fn is_all_day(&self) -> bool {
        matches!(self.first, First::Day(_))
    }

    fn first_day(&self) -> NaiveDate {
        match self.first {
            First::Day(day) => day,
            First::Time(at, _) => at.date(),
        }
    }

    fn local(&self, day: NaiveDate) -> NaiveDateTime {
        match self.first {
            First::Day(_) => midnight(day),
            First::Time(at, _) => day.and_time(at.time()),
        }
    }

    fn zone(&self, calendar: Option<Tz>) -> Tz {
        match self.first {
            First::Day(_) => calendar.unwrap_or(Tz::UTC),
            First::Time(_, Written::Utc) => Tz::UTC,
            First::Time(_, Written::Floating) => calendar.expect("floating needs a calendar zone"),
            First::Time(_, Written::Own(zone)) => zone,
        }
    }

    fn at(&self, day: NaiveDate, zone: Tz) -> DateTime<Utc> {
        instant(self.local(day), zone).expect("is_drawn leaves skipped times out")
    }

    /// The days that the rule names, without its end.
    fn named(&self) -> impl Iterator<Item = NaiveDate> + '_ {
        let first = self.first_day();
        let rule = self.rule.as_ref().expect("only a series names days");
        let every = i64::from(rule.interval);
        first.iter_days().filter(move |day| match &rule.names {
            Names::Daily => (*day - first).num_days() % every == 0,
            Names::Weekly(days) => {
                let monday = first - Days::new(first.weekday().num_days_from_monday().into());
                let week = (*day - monday).num_days() / 7;
                week % every == 0 && days.contains(&(day.weekday().num_days_from_monday() as u8))
            }
            Names::Monthly => {
                let months = i64::from(day.year() - first.year()) * 12 + i64::from(day.month())
                    - i64::from(first.month());
                day.day() == first.day() && months % every == 0
            }
            Names::Yearly => {
                (day.month(), day.day()) == (first.month(), first.day())
                    && i64::from(day.year() - first.year()) % every == 0
            }
        })
    }

    fn is_before_end(&self, day: NaiveDate, zone: Tz) -> bool {
        match self.rule.as_ref().expect("only a series ends").end {
            End::Never | End::Count(_) => true,
            End::Until(_, end) if self.is_all_day() => day <= end.date(),
            End::Until(Form::Date, end) => day <= end.date(),
            End::Until(Form::Local, end) => self.local(day) <= end,
            End::Until(Form::Utc | Form::LateUtc, end) => {
                moment(self.local(day), zone) <= end.and_utc()
            }
        }
    }

    /// The days of the series up to `last`; `EXDATE` and changes not applied.
    fn days(&self, zone: Tz, last: NaiveDate) -> Vec<NaiveDate> {
        let Some(rule) = &self.rule else {
            return vec![self.first_day()];
        };
        let count = match rule.end {
            End::Count(n) => n,
            End::Never | End::Until(..) => usize::MAX,
        };
        self.named()
            .take_while(|day| *day <= last && self.is_before_end(*day, zone))
            .take(count)
            .collect()
    }

    fn row(&self, id: String, day: NaiveDate, zone: Tz) -> Row {
        let text = |day: NaiveDate| day.format("%Y-%m-%d").to_string();
        let (start, end) = match self.first {
            First::Day(_) => (
                text(day),
                self.length.map(|n| text(day + Duration::days(n))),
            ),
            First::Time(..) => {
                let at = self.at(day, zone);
                (
                    rfc3339(at),
                    self.length.map(|n| rfc3339(at + Duration::hours(n))),
                )
            }
        };
        Row {
            id,
            start,
            end,
            all_day: self.is_all_day(),
        }
    }

    /// Without `length`, only the start is looked at.
    fn place(&self, day: NaiveDate, zone: Tz, now: DateTime<Utc>, length: Option<i64>) -> Place {
        let (from, to) = range(now);
        let (starts_in, starts_before, reaches_in) = match self.first {
            First::Day(_) => {
                let from = from.with_timezone(&zone).date_naive();
                let to = to.with_timezone(&zone).date_naive();
                let end = day + Duration::days(length.unwrap_or(1));
                (day >= from && day <= to, day < from, end > from)
            }
            First::Time(..) => {
                let at = self.at(day, zone);
                let end = at + Duration::hours(length.unwrap_or(0));
                (at >= from && at <= to, at < from, end > from)
            }
        };
        match (starts_in, starts_before && reaches_in) {
            (true, _) => Place::In,
            (false, true) => Place::Open,
            (false, false) => Place::Out,
        }
    }

    fn is_over_clock_change(&self, day: NaiveDate, zone: Tz) -> bool {
        let start = self.at(day, zone);
        let end = match self.first {
            First::Day(_) => instant(
                midnight(day + Duration::days(self.length.unwrap_or(1))),
                zone,
            )
            .expect("is_drawn leaves skipped midnights out"),
            First::Time(..) => start + Duration::hours(self.length.unwrap_or(0)),
        };
        offset(start, zone) != offset(end, zone)
    }

    /// Every day whose local time the text or the decoder turns into a moment.
    fn is_drawn(&self, zone: Tz, last: NaiveDate) -> bool {
        let mut days = self.days(zone, last);
        days.push(self.first_day());
        days.extend(self.excluded);
        if let Some(change) = self.changed {
            days.extend([change.of, change.of + Duration::days(change.days)]);
        }
        days.iter().all(|day| match self.first {
            First::Day(_) => {
                is_single(midnight(*day), zone)
                    && is_single(
                        midnight(*day + Duration::days(self.length.unwrap_or(1))),
                        zone,
                    )
            }
            First::Time(..) => {
                let local = self.local(*day);
                instant(local, zone).is_some()
                    && (is_single(local, zone) || is_single(midnight(*day), zone))
            }
        }) && !(self.is_all_day()
            && self.rule.is_some()
            && self.length.is_some()
            && days.iter().any(|day| self.is_over_clock_change(*day, zone)))
    }

    fn write(&self, uid: &str, calendar: Option<Tz>, out: &mut Vec<String>) {
        let zone_text = |name: &str, day: NaiveDate| match self.first {
            First::Day(_) => format!("{name};VALUE=DATE:{}", day.format("%Y%m%d")),
            First::Time(_, written) => {
                let local = self.local(day).format("%Y%m%dT%H%M%S");
                match written {
                    Written::Utc => format!("{name}:{local}Z"),
                    Written::Floating => format!("{name}:{local}"),
                    Written::Own(zone) => format!("{name};TZID={zone}:{local}"),
                }
            }
        };
        let end = |day: NaiveDate, zone: Tz| {
            self.length.map(|n| match self.first {
                First::Day(_) => zone_text("DTEND", day + Duration::days(n)),
                First::Time(..) => {
                    let at = self.at(day, zone) + Duration::hours(n);
                    format!("DTEND:{}", at.format("%Y%m%dT%H%M%SZ"))
                }
            })
        };
        let zone = self.zone(calendar);

        out.extend(["BEGIN:VEVENT".into(), format!("UID:{uid}")]);
        out.push(zone_text("DTSTART", self.first_day()));
        out.extend(end(self.first_day(), zone));
        if let Some(rule) = &self.rule {
            out.push(rule.text(self.first_day()));
        }
        out.extend(self.excluded.map(|day| zone_text("EXDATE", day)));
        out.push("END:VEVENT".into());

        if let Some(change) = self.changed {
            let day = change.of + Duration::days(change.days);
            out.extend(["BEGIN:VEVENT".into(), format!("UID:{uid}")]);
            out.push(zone_text("RECURRENCE-ID", change.of));
            out.push(zone_text("DTSTART", day));
            out.extend(end(day, zone));
            out.push("END:VEVENT".into());
        }
    }
}

impl Rule {
    fn text(&self, first: NaiveDate) -> String {
        let freq = match self.names {
            Names::Daily => "DAILY",
            Names::Weekly(_) => "WEEKLY",
            Names::Monthly => "MONTHLY",
            Names::Yearly => "YEARLY",
        };
        let end = match self.end {
            End::Never => String::new(),
            End::Count(n) => format!(";COUNT={n}"),
            End::Until(Form::Date, at) => format!(";UNTIL={}", at.format("%Y%m%d")),
            End::Until(Form::Local, at) => format!(";UNTIL={}", at.format("%Y%m%dT%H%M%S")),
            End::Until(Form::Utc | Form::LateUtc, at) => {
                format!(";UNTIL={}", at.format("%Y%m%dT%H%M%SZ"))
            }
        };
        let by = match &self.names {
            Names::Weekly(days) => {
                let names = ["MO", "TU", "WE", "TH", "FR", "SA", "SU"];
                let days: Vec<&str> = days.iter().map(|day| names[usize::from(*day)]).collect();
                format!(";BYDAY={}", days.join(","))
            }
            Names::Monthly => format!(";BYMONTHDAY={}", first.day()),
            Names::Daily | Names::Yearly => String::new(),
        };
        format!("RRULE:FREQ={freq}{end};INTERVAL={}{by}", self.interval)
    }
}

fn range(now: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>) {
    (now - Duration::days(30), now + Duration::days(365))
}

/// The last day that an entry in the range can start on, in any zone.
fn last_day(now: DateTime<Utc>) -> NaiveDate {
    range(now).1.date_naive() + Days::new(2)
}

struct Expected {
    rows: Vec<Row>,
    open: BTreeSet<String>,
}

impl Calendar {
    fn uid(index: usize) -> String {
        format!("entry-{index}@example.com")
    }

    fn text(&self) -> String {
        let mut out = vec!["BEGIN:VCALENDAR".to_string(), "VERSION:2.0".to_string()];
        out.extend(self.zone.map(|zone| format!("X-WR-TIMEZONE:{zone}")));
        for (index, entry) in self.entries.iter().enumerate() {
            entry.write(&Self::uid(index), self.zone, &mut out);
        }
        out.push("END:VCALENDAR\r\n".into());
        out.join("\r\n")
    }

    fn expected(&self) -> Expected {
        let mut rows = Vec::new();
        let mut open = BTreeSet::new();
        for (index, entry) in self.entries.iter().enumerate() {
            let uid = Self::uid(index);
            let zone = entry.zone(self.zone);
            let id = |day| match entry.rule {
                Some(_) => format!("{uid}@{}", rfc3339(entry.at(day, zone))),
                None => uid.clone(),
            };
            let mut put = |id: String, day: NaiveDate, place: Place| match place {
                Place::In => rows.push(entry.row(id, day, zone)),
                Place::Open => drop(open.insert(id)),
                Place::Out => {}
            };
            for day in entry.days(zone, last_day(self.now)) {
                let replaced = entry.changed.is_some_and(|change| change.of == day);
                if !replaced && entry.excluded != Some(day) {
                    put(id(day), day, entry.place(day, zone, self.now, entry.length));
                }
            }
            if let Some(change) = entry.changed {
                let day = change.of + Duration::days(change.days);
                let old = entry.place(change.of, zone, self.now, None);
                let new = entry.place(day, zone, self.now, entry.length);
                put(
                    id(change.of),
                    day,
                    if old == new { new } else { Place::Open },
                );
            }
        }
        rows.sort();
        Expected { rows, open }
    }

    fn check(&self, decoded: Result<Vec<Row>, String>) -> Result<(), String> {
        let expected = self.expected();
        let mut rows = decoded.map_err(|why| {
            format!(
                "the whole calendar is refused, {} rows are missing: {why}",
                expected.rows.len()
            )
        })?;
        rows.retain(|row| !expected.open.contains(&row.id));
        rows.sort();
        if rows == expected.rows {
            return Ok(());
        }
        let missing: Vec<_> = expected.rows.iter().filter(|r| !rows.contains(r)).collect();
        let extra: Vec<_> = rows.iter().filter(|r| !expected.rows.contains(r)).collect();
        Err(format!(
            "{} rows, expected {}; missing {:?}; not expected {:?}",
            rows.len(),
            expected.rows.len(),
            &missing[..missing.len().min(3)],
            &extra[..extra.len().min(3)]
        ))
    }
}

fn decode_rows(text: &str, now: DateTime<Utc>) -> Result<Vec<Row>, String> {
    let rows = decode(text, IcsWindow::default(), now).map_err(|why| format!("{why:#}"))?;
    Ok(rows.iter().map(row_of).collect())
}

fn row_of(row: &serde_json::Value) -> Row {
    let text = |key: &str| row[key].as_str().map(str::to_string);
    Row {
        id: text("id").expect("each row has an id"),
        start: text("start").expect("each row has a start"),
        end: text("end"),
        all_day: row["all_day"] == 1,
    }
}

// --- drawing ---------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum DrawnEnd {
    Never,
    Count(usize),
    BeforeStart(Form, i64),
    /// Near the entry with this number: moved by days, then by minutes.
    Near(Form, usize, i64, i64),
}

/// The written end that `drawn` stands for, `time` being the time of an
/// all-day series that ends with a time.
fn end_of(entry: &Entry, zone: Tz, drawn: DrawnEnd, time: NaiveTime) -> End {
    let (form, day, minutes) = match drawn {
        DrawnEnd::Never => return End::Never,
        DrawnEnd::Count(n) => return End::Count(n),
        DrawnEnd::BeforeStart(form, days) => (form, entry.first_day() - Duration::days(days), 0),
        DrawnEnd::Near(form, number, days, minutes) => {
            let near = entry
                .named()
                .nth(number)
                .expect("a rule names days for ever");
            (form, near + Duration::days(days), minutes)
        }
    };
    let local = match entry.first {
        First::Day(_) => day.and_time(time),
        First::Time(..) => entry.local(day) + Duration::minutes(minutes),
    };
    let written = match form {
        Form::Date => midnight(day),
        Form::LateUtc => day.and_hms_opt(23, 59, 59).expect("a time of each day"),
        Form::Utc if !entry.is_all_day() => moment(local, zone).naive_utc(),
        Form::Utc | Form::Local => local,
    };
    End::Until(form, written)
}

fn drawn_end() -> impl Strategy<Value = DrawnEnd> {
    let form = || select(&FORMS[..]);
    prop_oneof![
        1 => Just(DrawnEnd::Never),
        1 => (1usize..40).prop_map(DrawnEnd::Count),
        2 => (form(), 1i64..60).prop_map(|(form, days)| DrawnEnd::BeforeStart(form, days)),
        6 => (form(), 0usize..30, -1i64..=1, -1i64..=1)
            .prop_map(|(form, number, days, minutes)| DrawnEnd::Near(form, number, days, minutes)),
    ]
}

fn drawn_names() -> impl Strategy<Value = Names> {
    prop_oneof![
        Just(Names::Daily),
        prop::collection::btree_set(0u8..7, 0..4).prop_map(Names::Weekly),
        Just(Names::Monthly),
        Just(Names::Yearly),
    ]
}

fn entry(calendar: Option<Tz>, now: DateTime<Utc>) -> impl Strategy<Value = Entry> {
    let first_day = prop_oneof![3 => -60i64..300, 1 => -900i64..-60];
    let written = prop_oneof![
        Just(Written::Utc),
        Just(calendar.map_or(Written::Utc, |_| Written::Floating)),
        select(&ZONES[..]).prop_map(Written::Own),
    ];
    let rule = proptest::option::weighted(0.85, (drawn_names(), 1u32..4, drawn_end()));
    (
        any::<bool>(),
        first_day,
        (0u32..24, select(vec![0u32, 15, 30])),
        written,
        proptest::option::weighted(0.7, (1i64..=60, 0i64..=72)),
        rule,
        proptest::option::weighted(0.3, 0usize..30),
        proptest::option::weighted(0.3, (0usize..30, -40i64..40)),
    )
        .prop_map(
            move |(all_day, first, (hour, minute), written, length, rule, excluded, changed)| {
                let time = NaiveTime::from_hms_opt(hour, minute, 0).expect("a time of each day");
                let first = now.date_naive() + Duration::days(first);
                let mut entry = Entry {
                    first: match all_day {
                        true => First::Day(first),
                        false => First::Time(first.and_time(time), written),
                    },
                    length: length.map(|(days, hours)| if all_day { days } else { hours }),
                    rule: None,
                    excluded: None,
                    changed: None,
                };
                if let Some((mut names, interval, end)) = rule {
                    if let Names::Weekly(days) = &mut names {
                        days.insert(first.weekday().num_days_from_monday() as u8);
                    }
                    entry.rule = Some(Rule {
                        names,
                        interval,
                        end: End::Never,
                    });
                    entry.finish(calendar, now, end, time, excluded, changed);
                }
                entry
            },
        )
        .prop_filter("a restriction in the head of this file", move |entry| {
            entry.is_drawn(entry.zone(calendar), last_day(now))
        })
}

impl Entry {
    fn finish(
        &mut self,
        calendar: Option<Tz>,
        now: DateTime<Utc>,
        end: DrawnEnd,
        time: NaiveTime,
        excluded: Option<usize>,
        changed: Option<(usize, i64)>,
    ) {
        let zone = self.zone(calendar);
        let end = end_of(self, zone, end, time);
        self.rule.as_mut().expect("a series").end = end;
        self.changed = changed.map(|(number, days)| Change {
            of: self
                .named()
                .nth(number)
                .expect("a rule names days for ever"),
            days,
        });
        // An `EXDATE` that names no entry is refused, except in a series that
        // has none.
        let days = self.days(zone, last_day(now));
        self.excluded = excluded
            .map(|number| match days.len() {
                0 => self.first_day(),
                n => days[number % n],
            })
            .filter(|day| self.changed.is_none_or(|change| change.of != *day));
        if self.is_all_day() && !self.is_drawn(zone, last_day(now)) {
            self.length = None;
        }
    }
}

fn calendar() -> impl Strategy<Value = Calendar> {
    let zone = prop_oneof![1 => Just(None), 6 => select(&ZONES[..]).prop_map(Some)];
    let now = (0i64..3 * 365 * 24 * 60).prop_map(|minutes| {
        Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap() + Duration::minutes(minutes)
    });
    (zone, now).prop_flat_map(|(zone, now)| {
        prop::collection::vec(entry(zone, now), 1..4).prop_map(move |entries| Calendar {
            zone,
            now,
            entries,
        })
    })
}

fn runner(cases: u32) -> TestRunner {
    let default = ProptestConfig::default();
    TestRunner::new(ProptestConfig {
        cases: default.cases.max(cases),
        // A red case is kept in `fixed_cases`, as its state.
        failure_persistence: None,
        ..default
    })
}

// --- fixed cases -----------------------------------------------------------

fn day(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).expect("a real day")
}

fn series(first: First, names: Names, interval: u32) -> Entry {
    Entry {
        first,
        length: None,
        rule: Some(Rule {
            names,
            interval,
            end: End::Never,
        }),
        excluded: None,
        changed: None,
    }
}

fn single(first: NaiveDate) -> Entry {
    Entry {
        first: First::Day(first),
        length: Some(1),
        rule: None,
        excluded: None,
        changed: None,
    }
}

impl Entry {
    fn ending(mut self, form: Form, at: NaiveDateTime) -> Self {
        self.rule.as_mut().expect("a series").end = End::Until(form, at);
        self
    }

    fn lasting(mut self, length: i64) -> Self {
        self.length = Some(length);
        self
    }
}

fn fixed_cases() -> Vec<(String, Calendar)> {
    let berlin = Some(Tz::Europe__Berlin);
    let autumn = Utc.with_ymd_and_hms(2026, 9, 16, 12, 0, 0).unwrap();
    let spring = Utc.with_ymd_and_hms(2026, 3, 10, 12, 0, 0).unwrap();
    let late = |day: NaiveDate| day.and_hms_opt(23, 59, 59).expect("a time of each day");
    let ten = |day: NaiveDate| day.and_hms_opt(10, 0, 0).expect("a time of each day");
    let monday = day(2026, 11, 2);
    let weekly =
        |weekday: Weekday| Names::Weekly(BTreeSet::from([weekday.num_days_from_monday() as u8]));
    let mut cases = Vec::new();
    let mut add = |name: String, zone, now, entries| {
        cases.push((name, Calendar { zone, now, entries }));
    };

    // The three forms that public feeds hold, each beside another entry.
    let other = || single(day(2026, 10, 3));
    add(
        "feed: an all-day series that ends with a date".into(),
        berlin,
        autumn,
        vec![
            other(),
            series(First::Day(monday), Names::Daily, 3)
                .lasting(1)
                .ending(Form::Date, midnight(day(2026, 12, 5))),
        ],
    );
    add(
        "feed: an all-day series that ends with 235959Z".into(),
        berlin,
        autumn,
        vec![
            other(),
            series(First::Day(monday), Names::Daily, 1)
                .lasting(1)
                .ending(Form::LateUtc, late(day(2026, 12, 31))),
        ],
    );
    let mut ended = series(First::Day(monday), Names::Yearly, 1)
        .lasting(1)
        .ending(Form::Date, midnight(day(2026, 10, 30)));
    add(
        "feed: two series that end before their start".into(),
        berlin,
        autumn,
        vec![other(), ended.clone(), ended.clone()],
    );
    ended.excluded = Some(monday);
    ended.changed = Some(Change {
        of: day(2027, 11, 2),
        days: -200,
    });
    add(
        "a changed entry of a series that ends before its start".into(),
        berlin,
        Utc.with_ymd_and_hms(2026, 11, 20, 12, 0, 0).unwrap(),
        vec![ended],
    );

    for form in FORMS {
        for (kind, first) in [
            ("all-day", First::Day(monday)),
            (
                "timed",
                First::Time(ten(monday), Written::Own(Tz::Europe__Berlin)),
            ),
        ] {
            for (place, drawn) in [
                ("before the start", DrawnEnd::BeforeStart(form, 1)),
                ("on the first entry", DrawnEnd::Near(form, 0, 0, 0)),
                ("on an entry", DrawnEnd::Near(form, 4, 0, 0)),
                ("after an entry", DrawnEnd::Near(form, 4, 1, 0)),
            ] {
                let mut entry = series(first, Names::Daily, 3);
                entry.finish(berlin, autumn, drawn, NaiveTime::MIN, None, None);
                add(
                    format!("{form:?} end, {kind}, {place}"),
                    berlin,
                    autumn,
                    vec![entry],
                );
            }
        }
    }

    for zone in ZONES.map(Some).into_iter().chain([None]) {
        let first = Written::Own(zone.unwrap_or(Tz::UTC));
        add(
            format!("calendar zone {zone:?}"),
            zone,
            autumn,
            vec![
                series(First::Day(monday), weekly(Weekday::Mon), 1)
                    .ending(Form::Date, midnight(day(2026, 12, 7))),
                series(First::Time(ten(monday), first), Names::Daily, 1)
                    .ending(Form::Local, ten(day(2026, 12, 7))),
            ],
        );
    }

    for names in [
        Names::Daily,
        weekly(Weekday::Mon),
        Names::Monthly,
        Names::Yearly,
    ] {
        add(
            format!("rule {names:?}"),
            berlin,
            autumn,
            vec![
                series(First::Day(monday), names, 1).ending(Form::Date, midnight(day(2027, 11, 2))),
            ],
        );
    }

    for (now, change) in [(autumn, day(2026, 10, 25)), (spring, day(2026, 3, 29))] {
        for (name, first, last) in [
            ("ends on", change - Days::new(5), change),
            ("ends after", change - Days::new(5), change + Days::new(1)),
            ("starts on", change, change + Days::new(5)),
        ] {
            add(
                format!("Berlin, an all-day series {name} the clock change {change}"),
                berlin,
                now,
                vec![series(First::Day(first), Names::Daily, 1).ending(Form::Date, midnight(last))],
            );
        }
    }

    // In Nuuk the last hour of 28 March 2026 does not exist.
    add(
        "the end of the last day is a skipped hour".into(),
        berlin,
        spring,
        vec![
            series(
                First::Time(ten(day(2026, 3, 20)), Written::Own(Tz::America__Nuuk)),
                Names::Daily,
                1,
            )
            .ending(Form::Date, midnight(day(2026, 3, 28))),
        ],
    );
    add(
        "a local end in a skipped hour".into(),
        berlin,
        spring,
        vec![
            series(
                First::Time(ten(day(2026, 3, 20)), Written::Floating),
                Names::Daily,
                1,
            )
            .ending(
                Form::Local,
                day(2026, 3, 29).and_hms_opt(2, 30, 0).expect("a time"),
            ),
        ],
    );
    cases
}

fn check_all(
    cases: &[(String, Calendar)],
    decoded: Vec<Result<Vec<Row>, String>>,
    what: &str,
) -> Result<(), String> {
    assert_eq!(
        cases.len(),
        decoded.len(),
        "{what}: one answer for each case"
    );
    let red: Vec<String> = cases
        .iter()
        .zip(decoded)
        .filter_map(|((name, calendar), rows)| {
            let why = calendar.check(rows).err()?;
            Some(format!("{name}: {why}"))
        })
        .collect();
    println!("{what}: {} cases, {} red", cases.len(), red.len());
    match red.is_empty() {
        true => Ok(()),
        false => Err(format!("{what}:\n{}", red.join("\n"))),
    }
}

// --- counts ----------------------------------------------------------------

#[derive(Default)]
struct Counts(BTreeMap<String, usize>);

impl Counts {
    fn new() -> Self {
        let mut keys: Vec<String> = Vec::new();
        for form in FORMS {
            for kind in ["all-day", "timed"] {
                for place in ["before the start", "on an entry", "after an entry"] {
                    keys.push(format!("{form:?} end, {kind}, {place}"));
                }
            }
        }
        for form in [Form::Local, Form::Utc] {
            keys.push(format!("{form:?} end, timed, at the very moment"));
        }
        for zone in ZONES.map(Some).into_iter().chain([None]) {
            keys.push(format!("calendar zone {zone:?}, all-day series"));
        }
        for key in ["in March", "in October"] {
            keys.push(format!("shown entry over a clock change {key}"));
        }
        for key in [
            "count",
            "no end",
            "excluded entry",
            "changed entry",
            "changed entry of a series without entries",
            "open row at a border",
        ] {
            keys.push(key.into());
        }
        Self(keys.into_iter().map(|key| (key, 0)).collect())
    }

    fn add(&mut self, key: &str) {
        *self
            .0
            .get_mut(key)
            .unwrap_or_else(|| panic!("no count {key}")) += 1;
    }

    fn see(&mut self, calendar: &Calendar) {
        for _ in calendar.expected().open {
            self.add("open row at a border");
        }
        for entry in &calendar.entries {
            let zone = entry.zone(calendar.zone);
            let days = entry.days(zone, last_day(calendar.now));
            for day in &days {
                if entry.place(*day, zone, calendar.now, None) == Place::In
                    && entry.is_over_clock_change(*day, zone)
                {
                    match day.month() {
                        3 => self.add("shown entry over a clock change in March"),
                        10 => self.add("shown entry over a clock change in October"),
                        _ => {}
                    }
                }
            }
            let Some(rule) = &entry.rule else { continue };
            let kind = if entry.is_all_day() {
                "all-day"
            } else {
                "timed"
            };
            if entry.is_all_day() {
                self.add(&format!(
                    "calendar zone {:?}, all-day series",
                    calendar.zone
                ));
            }
            match rule.end {
                End::Never => self.add("no end"),
                End::Count(_) => self.add("count"),
                End::Until(form, at) => {
                    let place = match days.last() {
                        None => "before the start",
                        Some(last) if *last == at.date() => "on an entry",
                        Some(_) => "after an entry",
                    };
                    self.add(&format!("{form:?} end, {kind}, {place}"));
                    let exact = days.last().is_some_and(|last| match form {
                        Form::Local => entry.local(*last) == at,
                        Form::Utc => entry.at(*last, zone) == at.and_utc(),
                        Form::Date | Form::LateUtc => false,
                    });
                    if exact && !entry.is_all_day() {
                        self.add(&format!("{form:?} end, timed, at the very moment"));
                    }
                }
            }
            if entry.excluded.is_some() {
                self.add("excluded entry");
            }
            if entry.changed.is_some() {
                self.add("changed entry");
                if days.is_empty() {
                    self.add("changed entry of a series without entries");
                }
            }
        }
    }

    fn print(&self) {
        for (key, count) in &self.0 {
            println!("count {count:6}  {key}");
        }
        let zero: Vec<_> = self.0.iter().filter(|(_, n)| **n == 0).collect();
        assert!(zero.is_empty(), "never drawn: {zero:?}");
    }
}

// --- properties ------------------------------------------------------------

/// A series is left out from the end on that includes its entry at a skipped
/// time, and with no earlier end. Each end near an entry is tried, so nothing
/// is drawn.
#[test]
fn a_skipped_time_leaves_a_series_out_only_when_it_is_an_entry() {
    let sunday = || Names::Weekly(BTreeSet::from([6]));
    let mut wrong = Vec::new();
    for (zone, first, hour, names, interval, skipped) in [
        (Tz::America__Havana, day(2026, 1, 4), 0, sunday(), 1, 9),
        (Tz::Europe__Berlin, day(2026, 2, 3), 2, Names::Daily, 3, 18),
        (
            Tz::Australia__Lord_Howe,
            day(2026, 8, 20),
            2,
            Names::Daily,
            3,
            15,
        ),
    ] {
        let at = first.and_hms_opt(hour, 0, 0).expect("a time of each day");
        let last = first + Days::new(365);
        for (form, number) in FORMS
            .into_iter()
            .flat_map(|form| (0..30).map(move |number| (form, number)))
        {
            let mut entry = series(First::Time(at, Written::Own(zone)), names.clone(), interval);
            let end = end_of(&entry, zone, DrawnEnd::Near(form, number, 0, 0), at.time());
            entry.rule.as_mut().expect("a series").end = end;
            if entry.is_drawn(zone, last) != (number < skipped) {
                wrong.push(format!("{zone}, entry {number}, {end:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Each entry has its row on each of its days up to and with the last one, and
/// no other row exists.
#[test]
fn each_series_is_shown_until_its_last_day() {
    let fixed = fixed_cases();
    let decoded = fixed
        .iter()
        .map(|(_, calendar)| decode_rows(&calendar.text(), calendar.now))
        .collect();
    let fixed = check_all(&fixed, decoded, "fixed cases");

    let check = |calendar: Calendar| {
        calendar
            .check(decode_rows(&calendar.text(), calendar.now))
            .map_err(|why| TestCaseError::fail(format!("{why}\n{}", calendar.text())))
    };
    let mut counts = Counts::new();
    let mut runner = runner(2048);
    let (cases, mut red, mut first_red) = (runner.config().cases, 0, None);
    for _ in 0..cases {
        let drawn = calendar().new_tree(&mut runner).expect("a drawn calendar");
        counts.see(&drawn.current());
        if check(drawn.current()).is_err() {
            red += 1;
            first_red.get_or_insert(drawn);
        }
    }
    println!("drawn cases: {cases} cases, {red} red");
    let smallest = first_red.map(|drawn| {
        runner
            .run_one(drawn, check)
            .expect_err("a red case stays red")
    });
    assert!(
        fixed.is_ok() && smallest.is_none(),
        "{}\n{}",
        fixed.err().unwrap_or_default(),
        smallest.map(|why| why.to_string()).unwrap_or_default()
    );
    counts.print();
}

/// A row id is `uid`, or `uid@` and the UTC moment of the entry: another id is
/// a deleted and a new row. This property draws only series that never end, or
/// end with a count or with a moment in UTC, so it judges the ids without the
/// other forms of `UNTIL`.
#[test]
fn a_row_id_is_the_uid_and_the_utc_moment() {
    let plain = calendar()
        .prop_map(|mut calendar| {
            for entry in &mut calendar.entries {
                let has_entries = entry.rule.is_some()
                    && !entry
                        .days(entry.zone(calendar.zone), last_day(calendar.now))
                        .is_empty();
                let all_day = entry.is_all_day();
                let Some(rule) = &mut entry.rule else {
                    continue;
                };
                if let End::Until(form, _) = rule.end
                    && (all_day || !has_entries || matches!(form, Form::Date | Form::Local))
                {
                    rule.end = End::Never;
                }
            }
            calendar
        })
        .prop_filter("a restriction in the head of this file", |calendar| {
            calendar
                .entries
                .iter()
                .all(|entry| entry.is_drawn(entry.zone(calendar.zone), last_day(calendar.now)))
        });
    let ids = RefCell::new((0usize, 0usize));
    runner(512)
        .run(&plain, |calendar| {
            let expected = calendar.expected();
            let mut got: Vec<String> = decode_rows(&calendar.text(), calendar.now)
                .map_err(|why| TestCaseError::fail(format!("{why}\n{}", calendar.text())))?
                .into_iter()
                .map(|row| row.id)
                .filter(|id| !expected.open.contains(id))
                .collect();
            got.sort();
            let all_day = expected.rows.iter().filter(|row| row.all_day).count();
            ids.borrow_mut().0 += all_day;
            ids.borrow_mut().1 += expected.rows.len() - all_day;
            let want: Vec<String> = expected.rows.into_iter().map(|row| row.id).collect();
            prop_assert_eq!(got, want, "{}", calendar.text());
            Ok(())
        })
        .unwrap_or_else(|why| panic!("{why}"));
    let (all_day, timed) = *ids.borrow();
    println!("ids of all-day entries: {all_day}, of timed entries: {timed}");
    assert!(all_day > 0 && timed > 0, "never drawn");
}

const CASES_FILE: &str = "HOLON_TEST_ICS_CASES";

/// The offsets of a zone in January and in July, to see which zone a process
/// has.
fn offsets<Z: TimeZone>(zone: &Z) -> [i32; 2] {
    [1, 7].map(|month| {
        let at = NaiveDate::from_ymd_opt(2026, month, 1).expect("a real day");
        zone.offset_from_utc_datetime(&midnight(at))
            .fix()
            .local_minus_utc()
    })
}

/// The same calendars give the rows of the oracle in each zone of the machine.
/// `TZ` holds for a whole process, so each zone has a child process: this test
/// again, with the cases in a file.
#[test]
fn the_zone_of_the_machine_changes_no_row() {
    if let Some(path) = std::env::var_os(CASES_FILE) {
        return decode_file(std::path::Path::new(&path));
    }
    let folder = tempfile::tempdir().expect("a folder for the cases");
    let mut cases = fixed_cases();
    let mut runner = runner(512);
    for number in 0..runner.config().cases {
        let drawn = calendar().new_tree(&mut runner).expect("a drawn calendar");
        cases.push((format!("drawn {number}"), drawn.current()));
    }
    let texts: Vec<(String, DateTime<Utc>)> = cases
        .iter()
        .map(|(_, calendar)| (calendar.text(), calendar.now))
        .collect();
    let input = folder.path().join("cases.json");
    std::fs::write(&input, serde_json::to_vec(&texts).expect("json")).expect("write the cases");

    for zone in ZONES {
        let run = std::process::Command::new(std::env::current_exe().expect("this program"))
            .args([
                "--exact",
                "ics_series::the_zone_of_the_machine_changes_no_row",
            ])
            .env("TZ", zone.name())
            .env(CASES_FILE, &input)
            .output()
            .expect("start the child process");
        assert!(run.status.success(), "{zone}: {run:?}");
        let answer = std::fs::read(input.with_extension("out")).expect("the child's answer");
        std::fs::remove_file(input.with_extension("out")).expect("each zone answers anew");
        let (seen, rows): ([i32; 2], Vec<Result<Vec<serde_json::Value>, String>>) =
            serde_json::from_slice(&answer).expect("json");
        assert_eq!(seen, offsets(&zone), "{zone}: the child has this zone");
        let decoded = rows
            .into_iter()
            .map(|rows| rows.map(|rows| rows.iter().map(row_of).collect()))
            .collect();
        check_all(&cases, decoded, &format!("machine zone {zone}"))
            .unwrap_or_else(|why| panic!("{why}"));
    }
}

fn decode_file(input: &std::path::Path) {
    let texts: Vec<(String, DateTime<Utc>)> =
        serde_json::from_slice(&std::fs::read(input).expect("read the cases")).expect("json");
    let rows: Vec<Result<Vec<serde_json::Value>, String>> = texts
        .iter()
        .map(|(text, now)| {
            decode(text, IcsWindow::default(), *now).map_err(|why| format!("{why:#}"))
        })
        .collect();
    let answer = serde_json::to_vec(&(offsets(&Local), rows)).expect("json");
    std::fs::write(input.with_extension("out"), answer).expect("write the answer");
}
