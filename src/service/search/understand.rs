//! What a search query says about time and objects.
//!
//! "how many cars yesterday" asks for events from yesterday with a car in them.
//! This reads the time words into a range in the server's zone and the object
//! words into detector classes, with rules and no model, so the same words
//! always mean the same thing and the caller can be shown what they meant.
//! What is left over is the text to search for.
//!
//! English only. Words that can't be read for certain are left in the text: a
//! wrong filter hides events, a missing one only ranks them worse.

use jiff::civil::{Date, DateTime, Time, Weekday};
use jiff::{Span, ToSpan, Zoned};
use once_cell::sync::Lazy;
use regex::Regex;

use super::store::Filter;

/// What was read from a query.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Understood {
    /// The words it was read from: "cars, yesterday".
    pub summary: String,
    /// The first and last second of the time range, in epoch seconds.
    pub from: Option<i64>,
    pub to: Option<i64>,
    /// Detector classes. An event needs one of each group.
    pub objects: Vec<Vec<String>>,
}

/// A query taken apart.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reading {
    /// What was understood, if anything.
    pub understood: Option<Understood>,
    /// The words to search the descriptions for. `None` when the rest says
    /// nothing about what is in the picture, as in "what happened last night".
    pub text: Option<String>,
    /// The words that ask for something and are in no filter, so a count of
    /// what the filters match doesn't follow them: "red" in "how many red cars".
    pub ignored: Vec<String>,
}

/// Read `query` as asked at `now`, whose zone is the one days and hours are in.
/// What `filter` already says wins over the words.
pub fn read(query: &str, filter: &Filter, now: &Zoned) -> Reading {
    let mut words = Words::new(query);
    let mut understood = Understood::default();
    let mut said = Vec::new();

    let time = find_time(&mut words, now);
    let mut followed: Vec<usize> = Vec::new();
    for (first, last, classes) in find_objects(&words, is_count(query)) {
        if filter.classes.is_empty() {
            said.push(words.original(first, last).to_string());
            understood.objects.push(classes);
            followed.extend(first..last);
        } else if classes.iter().any(|c| filter.classes.contains(c)) {
            followed.extend(first..last);
        }
    }
    let mut ignored = words.ignored(&followed);
    if let Some(time) = time {
        if filter.from.is_none() && filter.to.is_none() {
            understood.from = time.from;
            understood.to = time.to;
            said.push(time.words);
        } else {
            ignored.push(time.words);
        }
    }
    let text = words.search_text();
    understood.summary = said.join(", ");
    Reading {
        understood: (!said.is_empty()).then_some(understood),
        text,
        ignored,
    }
}

/// Whether the query asks for a number of events.
pub fn is_count(query: &str) -> bool {
    let q = query.to_lowercase();
    q.contains("how many") || q.contains("number of") || q.starts_with("count ")
}

/// The detector classes a description mentions, for an event whose detections
/// are not known.
pub fn classes_in(text: &str) -> Vec<String> {
    // Hooks write "detected:person:97%".
    let words = text.replace([':', ',', '/', '|', '(', ')'], " ");
    let words = Words::new(&words);
    let mut out: Vec<String> = Vec::new();
    for class in (0..words.list.len()).filter_map(|i| Some(object_at(&words, i)?[0])) {
        if !out.iter().any(|known| known == class) {
            out.push(class.to_string());
        }
    }
    out
}

// ---- words ----------------------------------------------------------------

struct Word {
    /// Lower case, without the punctuation around it.
    text: String,
    start: usize,
    end: usize,
    /// It was part of a time and is not searched for.
    used: bool,
}

struct Words<'a> {
    query: &'a str,
    list: Vec<Word>,
}

/// Two times or numbers joined by a dash: "2-4pm", "14:00-16:00".
static DASHED: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)^(\d{1,2}(?:[:.]\d{2})?(?:am|pm)?)[-\u{2013}](\d{1,2}(?:[:.]\d{2})?(?:am|pm)?)$",
    )
    .unwrap()
});

impl<'a> Words<'a> {
    fn new(query: &'a str) -> Self {
        let mut list = Vec::new();
        for raw in query.split_whitespace() {
            let start = raw.as_ptr() as usize - query.as_ptr() as usize;
            let trimmed = raw.trim_matches(|c: char| !c.is_alphanumeric());
            if trimmed.is_empty() {
                // A dash between spaces joins times too.
                if matches!(raw, "-" | "\u{2013}") {
                    list.push(Word {
                        text: "to".into(),
                        start,
                        end: start + raw.len(),
                        used: false,
                    });
                }
                continue;
            }
            let start = trimmed.as_ptr() as usize - query.as_ptr() as usize;
            let mut push = |text: &str, start: usize, end: usize| {
                let text = text.to_lowercase().replace('\u{2019}', "'");
                let text = text.strip_suffix("'s").unwrap_or(&text).to_string();
                list.push(Word {
                    text,
                    start,
                    end,
                    used: false,
                });
            };
            if let Some(c) = DASHED.captures(trimmed) {
                let (a, b) = (c.get(1).unwrap(), c.get(2).unwrap());
                push(a.as_str(), start, start + a.end());
                push("to", start + a.end(), start + b.start());
                push(b.as_str(), start + b.start(), start + b.end());
            } else {
                push(trimmed, start, start + trimmed.len());
            }
        }
        Self { query, list }
    }

    fn at(&self, i: usize) -> &str {
        self.list.get(i).map_or("", |w| w.text.as_str())
    }

    /// The word before `i`, if there is one.
    fn before(&self, i: usize) -> &str {
        i.checked_sub(1).map_or("", |i| self.at(i))
    }

    /// Words `first..last` as they were typed.
    fn original(&self, first: usize, last: usize) -> &str {
        &self.query[self.list[first].start..self.list[last - 1].end]
    }

    /// The words that are not time words, not in `followed` and not filler.
    fn ignored(&self, followed: &[usize]) -> Vec<String> {
        (0..self.list.len())
            .filter(|i| !self.list[*i].used && !followed.contains(i))
            .filter(|i| !FILLER.contains(&self.at(*i)))
            .map(|i| self.original(i, i + 1).to_string())
            .collect()
    }

    /// The query without its time words, or `None` when nothing in it says
    /// what to look for beyond the classes.
    fn search_text(&self) -> Option<String> {
        let left: Vec<usize> = (0..self.list.len())
            .filter(|i| !self.list[*i].used)
            .collect();
        let says_something = left.iter().any(|i| {
            let word = self.at(*i);
            !FILLER.contains(&word) && classes_of(word).is_none()
        });
        if !says_something {
            return None;
        }
        // "how many red cars" looks for "red cars".
        let lead = left
            .iter()
            .take_while(|i| LEAD.contains(&self.at(**i)))
            .count();
        let kept = if lead < left.len() {
            &left[lead..]
        } else {
            &left
        };
        let words: Vec<&str> = kept.iter().map(|i| self.original(*i, *i + 1)).collect();
        Some(words.join(" "))
    }
}

/// Words that ask, and say nothing about the picture.
const LEAD: &[&str] = &[
    "how", "many", "number", "of", "count", "show", "me", "find", "list", "all", "any", "the",
    "please", "search", "for",
];

const FILLER: &[&str] = &[
    "a",
    "an",
    "the",
    "this",
    "that",
    "these",
    "those",
    "there",
    "here",
    "it",
    "its",
    "and",
    "or",
    "of",
    "on",
    "at",
    "in",
    "to",
    "from",
    "for",
    "by",
    "with",
    "between",
    "during",
    "over",
    "how",
    "many",
    "much",
    "number",
    "count",
    "what",
    "when",
    "which",
    "where",
    "is",
    "are",
    "was",
    "were",
    "be",
    "been",
    "has",
    "have",
    "had",
    "do",
    "does",
    "did",
    "show",
    "me",
    "my",
    "our",
    "us",
    "i",
    "we",
    "find",
    "list",
    "get",
    "give",
    "tell",
    "about",
    "search",
    "all",
    "any",
    "every",
    "everything",
    "anything",
    "something",
    "please",
    "happen",
    "happened",
    "happening",
    "come",
    "came",
    "go",
    "went",
    "pass",
    "passed",
    "see",
    "seen",
    "saw",
    "detected",
    "recorded",
    "event",
    "events",
    "recording",
    "recordings",
    "clip",
    "clips",
    "video",
    "videos",
    "footage",
    "activity",
    "camera",
    "cameras",
    "time",
    "times",
    "total",
];

// ---- objects --------------------------------------------------------------

const PERSON: &[&str] = &["person"];
const CAR: &[&str] = &["car"];
const TRUCK: &[&str] = &["truck"];
const BUS: &[&str] = &["bus"];
const MOTORCYCLE: &[&str] = &["motorcycle"];
const BICYCLE: &[&str] = &["bicycle"];
const VEHICLE: &[&str] = &["vehicle", "car", "truck", "bus", "motorcycle"];
const ANIMAL: &[&str] = &[
    "animal", "cat", "dog", "bird", "horse", "sheep", "cow", "bear",
];
const CAT: &[&str] = &["cat"];
const DOG: &[&str] = &["dog"];
const BIRD: &[&str] = &["bird"];
const HORSE: &[&str] = &["horse"];
const SHEEP: &[&str] = &["sheep"];
const COW: &[&str] = &["cow"];
const BEAR: &[&str] = &["bear"];
const BOAT: &[&str] = &["boat"];
const TRAIN: &[&str] = &["train"];
const AIRPLANE: &[&str] = &["airplane"];
const BACKPACK: &[&str] = &["backpack"];
const HANDBAG: &[&str] = &["handbag"];
const SUITCASE: &[&str] = &["suitcase"];
const UMBRELLA: &[&str] = &["umbrella"];

/// The classes an object word stands for, by the names detectors trained on
/// COCO use. Any of them will do; the first is the word's own.
///
/// Only things those detectors find: a filter on a class none of them reports,
/// such as a parcel, would hide every event. Words that are also something else
/// on a camera ("orange", "clock") are left out for the same reason.
fn classes_of(word: &str) -> Option<&'static [&'static str]> {
    Some(match word {
        "person" | "persons" | "people" | "man" | "men" | "woman" | "women" | "boy" | "boys"
        | "girl" | "girls" | "child" | "children" | "kid" | "kids" | "someone" | "somebody"
        | "anyone" | "anybody" | "who" | "human" | "humans" | "pedestrian" | "pedestrians"
        | "visitor" | "visitors" | "intruder" | "intruders" => PERSON,
        "car" | "cars" => CAR,
        "truck" | "trucks" | "lorry" | "lorries" => TRUCK,
        "bus" | "buses" => BUS,
        "motorcycle" | "motorcycles" | "motorbike" | "motorbikes" => MOTORCYCLE,
        "bicycle" | "bicycles" | "bike" | "bikes" | "cyclist" | "cyclists" => BICYCLE,
        "vehicle" | "vehicles" => VEHICLE,
        "animal" | "animals" => ANIMAL,
        "cat" | "cats" => CAT,
        "dog" | "dogs" => DOG,
        "bird" | "birds" => BIRD,
        "horse" | "horses" => HORSE,
        "sheep" => SHEEP,
        "cow" | "cows" => COW,
        "bear" | "bears" => BEAR,
        "boat" | "boats" => BOAT,
        "train" | "trains" => TRAIN,
        "airplane" | "airplanes" | "aeroplane" | "aeroplanes" => AIRPLANE,
        "backpack" | "backpacks" => BACKPACK,
        "handbag" | "handbags" => HANDBAG,
        "suitcase" | "suitcases" => SUITCASE,
        "umbrella" | "umbrellas" => UMBRELLA,
        _ => return None,
    })
}

/// After an object word, these make it a place: "car park", "bus stop".
const PLACES: &[&str] = &[
    "park", "port", "stop", "shelter", "station", "house", "flap", "bath", "feeder", "table",
    "box", "shed", "rack", "path", "lane", "wash", "bed", "track", "tracks",
];

const NEGATIONS: &[&str] = &["no", "not", "without", "except", "excluding", "nobody"];

/// The classes the word at `i` stands for, unless it names a place or something
/// that isn't there.
fn object_at(words: &Words, i: usize) -> Option<&'static [&'static str]> {
    let classes = classes_of(words.at(i))?;
    let nearest = (0..i)
        .rev()
        .map(|j| words.at(j))
        .find(|w| !["a", "an", "any", "the"].contains(w));
    let absent = nearest.is_some_and(|w| NEGATIONS.contains(&w));
    (!words.list[i].used && !absent && !PLACES.contains(&words.at(i + 1))).then_some(classes)
}

/// The object words, each with the classes it stands for. "cars or trucks" is
/// one entry that either satisfies. So is "cars and trucks" when `counting`,
/// where it asks for the total.
fn find_objects(words: &Words, counting: bool) -> Vec<(usize, usize, Vec<String>)> {
    let mut found: Vec<(usize, usize, Vec<String>)> = Vec::new();
    for i in 0..words.list.len() {
        let Some(classes) = object_at(words, i) else {
            continue;
        };
        let either = found.last().is_some_and(|(_, last, _)| {
            let between = &words.query[words.list[*last - 1].end..words.list[i].start];
            match i - *last {
                0 => between.contains(',') || between.contains('/'),
                1 => {
                    let joint = words.at(*last);
                    joint == "or" || joint == "and" && counting
                }
                _ => false,
            }
        });
        let classes = classes.iter().map(|c| c.to_string());
        match found.last_mut().filter(|_| either) {
            Some((_, last, group)) => {
                *last = i + 1;
                for class in classes {
                    if !group.contains(&class) {
                        group.push(class);
                    }
                }
            }
            None => {
                let classes: Vec<String> = classes.collect();
                if !found.iter().any(|(_, _, group)| *group == classes) {
                    found.push((i, i + 1, classes));
                }
            }
        }
    }
    found
}

// ---- time -----------------------------------------------------------------

struct FoundTime {
    from: Option<i64>,
    to: Option<i64>,
    words: String,
}

/// Civil times, the end exclusive.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Window {
    start: DateTime,
    end: DateTime,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Part {
    Morning,
    Afternoon,
    Evening,
    Night,
}

impl Part {
    fn of(word: &str) -> Option<Self> {
        Some(match word {
            "morning" => Part::Morning,
            "afternoon" => Part::Afternoon,
            "evening" => Part::Evening,
            "night" => Part::Night,
            _ => return None,
        })
    }

    /// This part of `day`. A night runs on into the next morning.
    fn window(self, day: Date) -> Option<Window> {
        let (from, hours) = match self {
            Part::Morning => (6, 6),
            Part::Afternoon => (12, 6),
            Part::Evening => (18, 6),
            Part::Night => (18, 12),
        };
        let start = day.at(from, 0, 0, 0);
        let end = start.checked_add(hours.hours()).ok()?;
        Some(Window { start, end })
    }
}

/// A time of day as typed.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Clock {
    hour: i8,
    minute: i8,
    /// The hour is on the 24 hour clock. When not, it is 1 to 12 and the half
    /// of the day has to be worked out.
    known: bool,
}

impl Clock {
    /// The times it can mean.
    fn readings(self) -> Vec<Time> {
        let at = |hour| Time::new(hour, self.minute, 0, 0).ok();
        if self.known {
            return at(self.hour).into_iter().collect();
        }
        [at(self.hour % 12), at(self.hour % 12 + 12)]
            .into_iter()
            .flatten()
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Hours {
    Between(Clock, Clock),
    After(Clock),
    Before(Clock),
    Around(Clock),
}

/// Which side of a day is meant: "since Monday", "before yesterday".
#[derive(Debug, Clone, Copy, PartialEq)]
enum Side {
    On,
    Since,
    After,
    Before,
    Until,
}

enum Piece {
    /// Whole days, the end exclusive, and the part of the first one meant.
    Days(Date, Date, Option<Part>),
    Part(Part),
    Hours(Hours),
    /// A stretch up to or around now, in epoch seconds.
    Stretch(i64, i64),
}

/// Find the time words, mark those that were used, and work out the range.
fn find_time(words: &mut Words, now: &Zoned) -> Option<FoundTime> {
    let mut days: Option<(usize, usize, Date, Date, Option<Part>, Side)> = None;
    let mut part: Option<(usize, usize, Part)> = None;
    let mut hours: Option<(usize, usize, Hours, bool)> = None;
    let mut stretch: Option<(usize, usize, i64, i64)> = None;

    let mut i = 0;
    while i < words.list.len() {
        let Some((len, piece, side)) = piece_at(words, i, now) else {
            i += 1;
            continue;
        };
        let end = i + len;
        match piece {
            Piece::Days(a, b, p) if days.is_none() => days = Some((i, end, a, b, p, side)),
            Piece::Part(p) if part.is_none() => part = Some((i, end, p)),
            Piece::Hours(h) if hours.is_none() => hours = Some((i, end, h, side == Side::Since)),
            Piece::Stretch(a, b) if stretch.is_none() => stretch = Some((i, end, a, b)),
            _ => {}
        }
        i = end;
    }

    let zone = now.time_zone();
    let second = |t: DateTime| {
        t.to_zoned(zone.clone())
            .ok()
            .map(|z| z.timestamp().as_second())
    };
    let mut used: Vec<(usize, usize)> = Vec::new();

    let (from, to) = if let Some((first, last, from, to)) = stretch {
        used.push((first, last));
        (Some(from), Some(to))
    } else {
        // The end is exclusive, and `None` means up to now.
        let mut window: Option<(DateTime, Option<DateTime>)> = None;
        let mut side = Side::On;
        // A part of the day on its own ("at night") is every night: no range.
        let mut named_part = None;
        let mut named: Option<Window> = None;
        if let Some((first, last, start, end, own_part, day_side)) = days {
            used.push((first, last));
            side = day_side;
            let one_day = start.tomorrow().ok() == Some(end);
            if let Some(p) = own_part {
                named_part = Some(p);
            } else if let Some((a, b, p)) = part.filter(|_| one_day) {
                used.push((a, b));
                named_part = Some(p);
            }
            let whole = Window {
                start: start.to_datetime(Time::midnight()),
                end: end.to_datetime(Time::midnight()),
            };
            named = match named_part {
                Some(p) => p.window(start),
                None => Some(whole),
            };
            window = named.map(|w| (w.start, Some(w.end)));
            if !one_day {
                hours = None;
            }
        }
        let mut since = side == Side::Since;
        if let Some((first, last, h, open)) = hours {
            if let Some((from, to)) = place_hours(h, named, named_part.is_some(), now) {
                used.push((first, last));
                since |= open;
                if side != Side::Before && side != Side::Until {
                    side = Side::On;
                }
                window = Some((from, to));
            }
        }
        let (start, end) = window?;
        let start = second(start);
        let end = end.and_then(second).map(|s| s - 1);
        match side {
            _ if since => (start, None),
            Side::On | Side::Since => (start, end),
            Side::After => (end.map(|s| s + 1), None),
            Side::Before => (None, start.map(|s| s - 1)),
            Side::Until => (None, end),
        }
    };
    if from.is_none() && to.is_none() {
        return None;
    }

    used.sort_unstable();
    let mut said = Vec::new();
    for (first, last) in used {
        said.push(words.original(first, last).to_string());
        // "on", "in the" and the like go with it.
        let mut first = first;
        while first > 0
            && !words.list[first - 1].used
            && ["on", "at", "in", "the", "during", "of", "from", "over"]
                .contains(&words.at(first - 1))
        {
            first -= 1;
        }
        for word in &mut words.list[first..last] {
            word.used = true;
        }
    }
    Some(FoundTime {
        from,
        to,
        words: said.join(" "),
    })
}

/// The time expression that starts at word `i`: its length, what it is, and for
/// days which side of them is meant.
fn piece_at(words: &Words, i: usize, now: &Zoned) -> Option<(usize, Piece, Side)> {
    let today = now.date();
    if let Some((len, a, b)) = days_between(words, i, today) {
        return Some((len, Piece::Days(a, b, None), Side::On));
    }
    if let Some((len, hours)) = hours_at(words, i) {
        let side = match words.at(i) {
            "since" => Side::Since,
            _ => Side::On,
        };
        return Some((len, Piece::Hours(hours), side));
    }
    if let Some((len, from, to)) = stretch_at(words, i, now) {
        return Some((len, Piece::Stretch(from, to), Side::On));
    }
    let side = match words.at(i) {
        "since" => Side::Since,
        "after" => Side::After,
        "before" => Side::Before,
        "until" | "till" => Side::Until,
        _ => Side::On,
    };
    let skip = usize::from(side != Side::On);
    if let Some((len, a, b, part)) = days_at(words, i + skip, now) {
        // "Monday night" is one thing, and so is its other side.
        let own = part.or_else(|| Part::of(words.at(i + skip + len)));
        let extra = usize::from(part.is_none() && own.is_some());
        let own = own.filter(|_| a.tomorrow().ok() == Some(b));
        let extra = if own.is_some() { extra } else { 0 };
        return Some((skip + len + extra, Piece::Days(a, b, own), side));
    }
    let part = Part::of(words.at(i))?;
    Some((1, Piece::Part(part), Side::On))
}

const NUMBERS: &[&str] = &[
    "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven",
    "twelve",
];

fn number(word: &str) -> Option<i64> {
    if let Some(n) = NUMBERS.iter().position(|w| *w == word) {
        return Some(n as i64 + 1);
    }
    match word {
        "a" | "an" => Some(1),
        "couple" => Some(2),
        "few" => Some(3),
        _ => word.parse().ok().filter(|n| (1..=1000).contains(n)),
    }
}

/// One of a unit of time, and whether it is a day or longer.
fn unit(word: &str) -> Option<(Span, bool)> {
    Some(match word {
        "minute" | "minutes" | "min" | "mins" => (1.minute(), false),
        "hour" | "hours" | "hr" | "hrs" => (1.hour(), false),
        "day" | "days" => (1.day(), true),
        "week" | "weeks" => (1.week(), true),
        "month" | "months" => (1.month(), true),
        _ => return None,
    })
}

/// "the last 3 hours", "past week", "2 hours ago".
fn stretch_at(words: &Words, i: usize, now: &Zoned) -> Option<(usize, i64, i64)> {
    let back = |span: Span| Some(now.checked_sub(span).ok()?.timestamp().as_second());
    let end = now.timestamp().as_second();
    if ["last", "past", "previous"].contains(&words.at(i)) {
        // "last week" is a calendar week and "past week" is seven days.
        let (n, at) = match number(words.at(i + 1)) {
            Some(n) if words.at(i + 2) == "of" => (n, i + 3),
            Some(n) => (n, i + 2),
            None => (1, i + 1),
        };
        let (one, long) = unit(words.at(at))?;
        if at == i + 1 && long && words.at(i) != "past" && !words.at(at).starts_with("day") {
            return None;
        }
        let from = back(one.checked_mul(n).ok()?)?;
        return Some((at + 1 - i, from, end));
    }
    // "2 hours ago": that hour, give or take half of one.
    let n = number(words.at(i))?;
    let (one, long) = unit(words.at(i + 1))?;
    if long || words.at(i + 2) != "ago" {
        return None;
    }
    let half = if words.at(i + 1).starts_with('h') {
        1800
    } else {
        300
    };
    let middle = back(one.checked_mul(n).ok()?)?;
    Some((3, middle - half, (middle + half).min(end)))
}

fn weekday(word: &str, before: &str) -> Option<Weekday> {
    Some(match word {
        "monday" | "mon" => Weekday::Monday,
        "tuesday" | "tue" | "tues" => Weekday::Tuesday,
        "wednesday" => Weekday::Wednesday,
        "thursday" | "thu" | "thur" | "thurs" => Weekday::Thursday,
        "friday" | "fri" => Weekday::Friday,
        "saturday" => Weekday::Saturday,
        "sunday" => Weekday::Sunday,
        // Words of their own, unless something says a day follows.
        "wed" | "sat" | "sun" if ["on", "last", "this", "since"].contains(&before) => match word {
            "wed" => Weekday::Wednesday,
            "sat" => Weekday::Saturday,
            _ => Weekday::Sunday,
        },
        _ => return None,
    })
}

fn month(word: &str) -> Option<i8> {
    const NAMES: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    let word = if word == "sept" { "sep" } else { word };
    NAMES
        .iter()
        .position(|name| *name == word || (word.len() == 3 && name.starts_with(word)))
        .map(|i| i as i8 + 1)
}

/// "29", "29th".
fn day_of_month(word: &str) -> Option<i8> {
    let digits = ["st", "nd", "rd", "th"]
        .iter()
        .find_map(|s| word.strip_suffix(s))
        .unwrap_or(word);
    digits.parse().ok().filter(|d| (1..=31).contains(d))
}

fn year(word: &str) -> Option<i16> {
    word.parse().ok().filter(|y| (2000..=2100).contains(y))
}

/// The days named at word `i`: the first, the one after the last, and the part
/// of the first when the words say it.
fn days_at(words: &Words, i: usize, now: &Zoned) -> Option<(usize, Date, Date, Option<Part>)> {
    let today = now.date();
    let yesterday = today.yesterday().ok()?;
    let one = |len, day: Date| Some((len, day, day.tomorrow().ok()?, None));
    let first_of = |y, m| Date::new(y, m, 1).ok();
    let next_month = |d: Date| d.checked_add(1.month()).ok();
    // Before six in the morning the night that began yesterday is still on.
    let tonight = if now.hour() < 6 { yesterday } else { today };
    let (word, next) = (words.at(i), words.at(i + 1));

    match word {
        "today" => return one(1, today),
        "yesterday" => return one(1, yesterday),
        "tonight" => {
            let end = tonight.tomorrow().ok()?;
            return Some((1, tonight, end, Some(Part::Night)));
        }
        "overnight" => return Some((1, yesterday, today, Some(Part::Night))),
        "the" if next != "the" => {
            let (len, a, b, part) = match next {
                "day" | "weekend" => days_at(words, i + 1, now)?,
                _ => return None,
            };
            return Some((len + 1, a, b, part));
        }
        "day" if next == "before" && words.at(i + 2) == "yesterday" => {
            return one(3, yesterday.yesterday().ok()?);
        }
        _ => {}
    }

    // "3 days ago", "a week ago" (that week, Monday to Sunday).
    if let (Some(n), Some((span, true)), "ago") = (number(word), unit(next), words.at(i + 2)) {
        let day = today.checked_sub(span.checked_mul(n).ok()?).ok()?;
        return match next {
            "day" | "days" => one(3, day),
            "week" | "weeks" => {
                let monday = monday_of(day)?;
                Some((3, monday, monday.checked_add(1.week()).ok()?, None))
            }
            _ => {
                let start = first_of(day.year(), day.month())?;
                Some((3, start, next_month(start)?, None))
            }
        };
    }

    let which = ["last", "this", "previous"].contains(&word);
    let (name, len) = if which { (next, 2) } else { (word, 1) };
    let earlier = which && word != "this";
    if which {
        let monday = monday_of(today)?;
        match name {
            "night" if earlier => return Some((2, yesterday, today, Some(Part::Night))),
            "morning" | "afternoon" | "evening" => {
                let day = if earlier { yesterday } else { today };
                return Some((2, day, day.tomorrow().ok()?, Part::of(name)));
            }
            "week" => {
                let start = if earlier {
                    monday.checked_sub(1.week()).ok()?
                } else {
                    monday
                };
                return Some((2, start, start.checked_add(1.week()).ok()?, None));
            }
            "month" => {
                let this = first_of(today.year(), today.month())?;
                let start = if earlier {
                    this.checked_sub(1.month()).ok()?
                } else {
                    this
                };
                return Some((2, start, next_month(start)?, None));
            }
            "year" => {
                let y = today.year() - i16::from(earlier);
                return Some((2, first_of(y, 1)?, first_of(y + 1, 1)?, None));
            }
            _ => {}
        }
    }
    if name == "weekend" {
        // The latest one that has begun; "last" is one that is over.
        let mut saturday = monday_of(today)?.checked_add(5.days()).ok()?;
        if saturday > today || earlier {
            saturday = saturday.checked_sub(1.week()).ok()?;
        }
        return Some((len, saturday, saturday.checked_add(2.days()).ok()?, None));
    }
    if let Some(weekday) = weekday(name, words.before(i + len - 1)) {
        let since = today.weekday().since(weekday);
        let days = if since == 0 && earlier { 7 } else { since };
        return one(len, today.checked_sub(i64::from(days).days()).ok()?);
    }

    if let Ok(date) = word.parse::<Date>() {
        return (word.len() == 10).then(|| one(1, date)).flatten();
    }
    // "29 December 2026", "Dec 29th". Without a year, the latest one.
    let dated = match (day_of_month(word), month(next)) {
        (Some(d), Some(m)) => Some((d, m, 2)),
        _ => match (month(word), day_of_month(next)) {
            (Some(m), Some(d)) => Some((d, m, 2)),
            _ => None,
        },
    };
    if let Some((d, m, len)) = dated {
        if let Some(y) = year(words.at(i + len)) {
            return one(len + 1, Date::new(y, m, d).ok()?);
        }
        let this = Date::new(today.year(), m, d).ok();
        let day = match this.filter(|day| *day <= today) {
            Some(day) => day,
            None => Date::new(today.year() - 1, m, d).ok()?,
        };
        return one(len, day);
    }
    // "in May", but not "a man may be".
    let named = which || ["in", "during", "since", "of"].contains(&words.before(i));
    if let Some(m) = month(name).filter(|_| named) {
        if let Some(y) = year(words.at(i + len)) {
            let start = first_of(y, m)?;
            return Some((len + 1, start, next_month(start)?, None));
        }
        let y = today.year() - i16::from(m > today.month() || m == today.month() && earlier);
        let start = first_of(y, m)?;
        return Some((len, start, next_month(start)?, None));
    }
    if let Some(y) = year(word).filter(|_| named) {
        return Some((1, first_of(y, 1)?, first_of(y + 1, 1)?, None));
    }
    None
}

fn monday_of(day: Date) -> Option<Date> {
    day.checked_sub(i64::from(day.weekday().to_monday_zero_offset()).days())
        .ok()
}

/// "from Monday to Wednesday", "between 27 and 29 December".
fn days_between(words: &Words, i: usize, today: Date) -> Option<(usize, Date, Date)> {
    let joint: &[&str] = match words.at(i) {
        "between" => &["and"],
        "from" => &["to", "until", "till"],
        _ => return None,
    };
    // Noon, so that "tonight" and the like don't depend on the hour.
    let now = today
        .at(12, 0, 0, 0)
        .to_zoned(jiff::tz::TimeZone::UTC)
        .ok()?;
    // "between 27 and 29 December": the month comes with the second day.
    if let (Some(d), true) = (
        day_of_month(words.at(i + 1)),
        joint.contains(&words.at(i + 2)),
    ) {
        let (len, last, end, _) = days_at(words, i + 3, &now)?;
        month(words.at(i + 4)).or_else(|| month(words.at(i + 3)))?;
        let first = Date::new(last.year(), last.month(), d).ok()?;
        return (first < last).then_some((3 + len, first, end));
    }
    let (a_len, first, _, a_part) = days_at(words, i + 1, &now)?;
    if !joint.contains(&words.at(i + 1 + a_len)) || a_part.is_some() {
        return None;
    }
    let (b_len, last, mut end, b_part) = days_at(words, i + 2 + a_len, &now)?;
    if b_part.is_some() {
        return None;
    }
    let mut first = first;
    // "from Saturday to Monday" on a Sunday: this Saturday to last Monday
    // is backwards, so the range ends now.
    if last < first {
        if words.at(i + 2 + a_len) == "today" {
            return None;
        }
        let earlier = first.checked_sub(1.week()).ok()?;
        if earlier <= last {
            first = earlier;
        } else {
            end = today.tomorrow().ok()?;
        }
    }
    Some((2 + a_len + b_len, first, end))
}

/// "3pm", "3.30 pm", "15:00", "3 o'clock", "noon".
fn clock_at(words: &Words, i: usize) -> Option<(usize, Clock, bool)> {
    static CLOCK: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"^(\d{1,2})(?:([:.])(\d{2}))?(am|pm|a\.m|p\.m)?$").unwrap());
    let known = |hour| Clock {
        hour,
        minute: 0,
        known: true,
    };
    match words.at(i) {
        "noon" | "midday" => return Some((1, known(12), true)),
        "midnight" => return Some((1, known(0), true)),
        _ => {}
    }
    let c = CLOCK.captures(words.at(i))?;
    let hour: i8 = c[1].parse().ok()?;
    let minute: i8 = c.get(3).map_or(Some(0), |m| m.as_str().parse().ok())?;
    let mut len = 1;
    let half = match c.get(4) {
        Some(half) => Some(half.as_str().starts_with('p')),
        None => match words.at(i + 1) {
            "am" | "a.m" => Some(false),
            "pm" | "p.m" => Some(true),
            _ => None,
        }
        .inspect(|_| len = 2),
    };
    if minute > 59 {
        return None;
    }
    if let Some(pm) = half {
        let hour = (1..=12)
            .contains(&hour)
            .then_some(hour % 12 + if pm { 12 } else { 0 })?;
        return Some((
            len,
            Clock {
                hour,
                minute,
                known: true,
            },
            true,
        ));
    }
    let oclock = words.at(i + 1) == "o'clock";
    let colon = c.get(2).is_some_and(|p| p.as_str() == ":");
    let clock = Clock {
        hour,
        minute,
        // "14:00" can only be one thing; "2" and "2 o'clock" can't be told.
        known: colon || !(1..=12).contains(&hour),
    };
    (hour < 24).then_some((1 + usize::from(oclock), clock, colon || oclock))
}

/// The hours named at word `i`. Something has to show that they are hours:
/// "between 2 and 4" may be about people.
fn hours_at(words: &Words, i: usize) -> Option<(usize, Hours)> {
    let word = words.at(i);
    let joints = ["to", "until", "till", "and"];

    let led = ["between", "from"].contains(&word);
    let start = i + usize::from(led);
    if let Some((a_len, a, a_sure)) = clock_at(words, start) {
        let joint = words.at(start + a_len);
        let joined = joints.contains(&joint) && (led || joint != "and");
        if let Some((b_len, b, b_sure)) = clock_at(words, start + a_len + 1).filter(|_| joined) {
            let len = start + a_len + 1 + b_len - i;
            // "yesterday afternoon between 2 and 4" shows it with the part.
            let sure = a_sure || b_sure || (led && Part::of(words.before(i)).is_some());
            return sure.then_some((len, Hours::Between(a, b)));
        }
    }
    let led = |make: fn(Clock) -> Hours, around: usize| {
        let (len, clock, sure) = clock_at(words, i + around)?;
        let sure = sure || Part::of(words.before(i)).is_some();
        sure.then_some((around + len, make(clock)))
    };
    match word {
        "after" | "since" | "from" | "past" => led(Hours::After, 1),
        "before" | "until" | "till" | "by" => led(Hours::Before, 1),
        "at" | "around" | "about" => {
            led(Hours::Around, 1).or_else(|| led(Hours::Around, 2).filter(|_| word == "at"))
        }
        _ => led(Hours::Around, 0),
    }
}

/// Put hours on the calendar: within `window` when the words name a day, else
/// the last time those hours came round. `part`: the window is a part of a day.
/// `None` for the end means up to now.
fn place_hours(
    hours: Hours,
    window: Option<Window>,
    part: bool,
    now: &Zoned,
) -> Option<(DateTime, Option<DateTime>)> {
    let half_an_hour = 30.minutes();
    let now = now.datetime();
    let base = window.unwrap_or(Window {
        start: now.date().to_datetime(Time::midnight()),
        end: now.date().tomorrow().ok()?.to_datetime(Time::midnight()),
    });
    // The first such time from the window's start on.
    let place = |t: Time| {
        let at = base.start.date().to_datetime(t);
        if at < base.start {
            at.checked_add(1.day()).ok()
        } else {
            Some(at)
        }
    };
    // Of the two halves of the day, the one inside the window. A whole day has
    // both, and then nothing says which.
    let pick = |clock: Clock| {
        let fits: Vec<DateTime> = clock
            .readings()
            .into_iter()
            .filter_map(place)
            .filter(|at| *at < base.end)
            .collect();
        match fits[..] {
            [at] => Some(at),
            [at, _] if part => Some(at),
            _ => None,
        }
    };
    let day_before = |at: DateTime| at.checked_sub(1.day()).ok();

    Some(match hours {
        Hours::Between(a, b) => {
            // The shortest way from one to the other: "11 and 2pm" is three
            // hours, "10 and 2am" four.
            let mut best: Option<(DateTime, DateTime)> = None;
            for from in a.readings().into_iter().filter_map(place) {
                for to in b.readings() {
                    let mut to = from.date().to_datetime(to);
                    if to <= from {
                        to = to.checked_add(1.day()).ok()?;
                    }
                    let inside = !part || from < base.end;
                    let length = |(a, b): (DateTime, DateTime)| b.duration_since(a);
                    if inside && best.is_none_or(|b| length((from, to)) < length(b)) {
                        best = Some((from, to));
                    }
                }
            }
            let (from, to) = best?;
            if window.is_none() && from > now {
                (day_before(from)?, Some(day_before(to)?))
            } else {
                (from, Some(to))
            }
        }
        Hours::After(clock) => {
            let from = pick(clock)?;
            match window {
                Some(w) => (from, Some(w.end)),
                None if from > now => (day_before(from)?, None),
                None => (from, None),
            }
        }
        Hours::Before(clock) => (base.start, Some(pick(clock)?)),
        Hours::Around(clock) => {
            let mut at = pick(clock)?;
            if window.is_none() && at > now {
                at = day_before(at)?;
            }
            (
                at.checked_sub(half_an_hour).ok()?,
                Some(at.checked_add(half_an_hour).ok()?),
            )
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wednesday 30 December 2026, 15:20 in Sydney.
    const NOW: &str = "2026-12-30T15:20:00[Australia/Sydney]";

    fn at(now: &str, query: &str) -> Reading {
        read(query, &Filter::default(), &now.parse().unwrap())
    }

    /// The range as wall-clock text in the zone of `now`, the end exclusive.
    fn range_at(now: &str, query: &str) -> (String, String) {
        let zone = now.parse::<Zoned>().unwrap().time_zone().clone();
        let show = |s: Option<i64>, add: i64| {
            s.map_or("-".to_string(), |s| {
                jiff::Timestamp::from_second(s + add)
                    .unwrap()
                    .to_zoned(zone.clone())
                    .strftime("%m-%d %H:%M")
                    .to_string()
            })
        };
        let u = at(now, query).understood.unwrap_or_default();
        (show(u.from, 0), show(u.to, 1))
    }

    #[track_caller]
    fn check(query: &str, from: &str, to: &str) {
        assert_eq!(
            range_at(NOW, query),
            (from.to_string(), to.to_string()),
            "{query}"
        );
    }

    fn classes(query: &str) -> Vec<Vec<String>> {
        at(NOW, query).understood.unwrap_or_default().objects
    }

    #[test]
    fn how_many_cars_yesterday() {
        let r = at(NOW, "How many cars yesterday?");
        let u = r.understood.unwrap();
        assert_eq!(u.summary, "cars, yesterday");
        assert_eq!(u.objects, [["car"]]);
        assert_eq!(
            range_at(NOW, "How many cars yesterday?"),
            ("12-29 00:00".into(), "12-30 00:00".into())
        );
        assert_eq!(r.text, None, "nothing is left to search for");
    }

    #[test]
    fn days() {
        check("today", "12-30 00:00", "12-31 00:00");
        check(
            "cars the day before yesterday",
            "12-28 00:00",
            "12-29 00:00",
        );
        check("3 days ago", "12-27 00:00", "12-28 00:00");
        check("cars on Monday", "12-28 00:00", "12-29 00:00");
        check("cars last Wednesday", "12-23 00:00", "12-24 00:00");
        check("cars on Wednesday", "12-30 00:00", "12-31 00:00");
        check("person on 2026-12-05", "12-05 00:00", "12-06 00:00");
        check("person on 5th December", "12-05 00:00", "12-06 00:00");
        check("person on Dec 5, 2026", "12-05 00:00", "12-06 00:00");
        check("since Monday", "12-28 00:00", "-");
        check("before yesterday", "-", "12-29 00:00");
        check("from Monday to Tuesday", "12-28 00:00", "12-30 00:00");
        check("between 27 and 29 December", "12-27 00:00", "12-30 00:00");
    }

    #[test]
    fn longer_stretches() {
        check("this week", "12-28 00:00", "01-04 00:00");
        check("last week", "12-21 00:00", "12-28 00:00");
        check("last weekend", "12-26 00:00", "12-28 00:00");
        check("over the weekend", "12-26 00:00", "12-28 00:00");
        check("last month", "11-01 00:00", "12-01 00:00");
        check("in November", "11-01 00:00", "12-01 00:00");
        check("in the last 3 hours", "12-30 12:20", "12-30 15:20");
        check("the last hour", "12-30 14:20", "12-30 15:20");
        check("past week", "12-23 15:20", "12-30 15:20");
        check("two hours ago", "12-30 12:50", "12-30 13:50");
    }

    #[test]
    fn parts_of_a_day() {
        check("last night", "12-29 18:00", "12-30 06:00");
        check("Monday morning", "12-28 06:00", "12-28 12:00");
        check("on Monday night", "12-28 18:00", "12-29 06:00");
        check("yesterday afternoon", "12-29 12:00", "12-29 18:00");
        check("this morning", "12-30 06:00", "12-30 12:00");
        check("tonight", "12-30 18:00", "12-31 06:00");
        check("yesterday in the evening", "12-29 18:00", "12-30 00:00");
    }

    /// At two in the morning "last night" is the night that is still going on.
    #[test]
    fn last_night_before_dawn() {
        let now = "2026-12-30T02:10:00[Australia/Sydney]";
        let night = ("12-29 18:00".to_string(), "12-30 06:00".to_string());
        assert_eq!(range_at(now, "last night"), night);
        assert_eq!(range_at(now, "tonight"), night);
    }

    #[test]
    fn hours() {
        check("between 2 and 4pm", "12-30 14:00", "12-30 16:00");
        check("cars 2-4pm yesterday", "12-29 14:00", "12-29 16:00");
        check(
            "cars yesterday between 2 and 4 p.m.",
            "12-29 14:00",
            "12-29 16:00",
        );
        check("Monday from 11 to 2pm", "12-28 11:00", "12-28 14:00");
        check("14:00 to 16:30 on Monday", "12-28 14:00", "12-28 16:30");
        check("yesterday after 10pm", "12-29 22:00", "12-30 00:00");
        check("before 7am today", "12-30 00:00", "12-30 07:00");
        check("after 10pm", "12-29 22:00", "-");
        check("since 9am", "12-30 09:00", "-");
        check("since 9am yesterday", "12-29 09:00", "-");
        check("yesterday at 3pm", "12-29 14:30", "12-29 15:30");
        check("yesterday at around noon", "12-29 11:30", "12-29 12:30");
        check(
            "yesterday afternoon between 2 and 4",
            "12-29 14:00",
            "12-29 16:00",
        );
        // 4 to 6pm hasn't come yet today, so it is yesterday's.
        check("between 4 and 6pm", "12-29 16:00", "12-29 18:00");
    }

    #[test]
    fn hours_across_midnight() {
        check("between 10pm and 2am", "12-29 22:00", "12-30 02:00");
        check(
            "last night between 10 and 2am",
            "12-29 22:00",
            "12-30 02:00",
        );
        check("last night after 11", "12-29 23:00", "12-30 06:00");
        check("last night at 2am", "12-30 01:30", "12-30 02:30");
    }

    /// Sydney's clocks went back an hour on 5 April 2026.
    #[test]
    fn a_day_the_clocks_change_is_as_long_as_it_was() {
        let u = at("2026-04-06T09:00:00[Australia/Sydney]", "yesterday")
            .understood
            .unwrap();
        assert_eq!(u.to.unwrap() + 1 - u.from.unwrap(), 25 * 3600);
    }

    /// The same words at the same instant are another day somewhere else.
    #[test]
    fn days_are_the_servers_own() {
        let sydney: Zoned = NOW.parse().unwrap();
        let new_york = sydney.with_time_zone(jiff::tz::TimeZone::get("America/New_York").unwrap());
        let from = |now: &Zoned| {
            read("yesterday", &Filter::default(), now)
                .understood
                .unwrap()
                .from
                .unwrap()
        };
        // It is still the 29th in New York, and midnight there comes 16 hours
        // after Sydney's.
        assert_eq!(from(&sydney) - from(&new_york), (24 - 16) * 3600);
    }

    #[test]
    fn words_that_only_look_like_times_are_left_alone() {
        for query in [
            "person at the front door at night",
            "between 2 and 4 people",
            "a man may be running",
            "cat sat by the door",
            "red car at number 12",
            "every monday-ish thing",
        ] {
            let u = at(NOW, query).understood.unwrap_or_default();
            assert_eq!((u.from, u.to), (None, None), "{query}");
        }
        assert_eq!(
            at(NOW, "person at the front door at night").text.unwrap(),
            "person at the front door at night"
        );
    }

    #[test]
    fn what_is_left_is_searched_for() {
        let text = |q| at(NOW, q).text;
        assert_eq!(
            text("a red car in the driveway last night").as_deref(),
            Some("a red car in the driveway")
        );
        assert_eq!(
            text("how many red cars came on Monday").as_deref(),
            Some("red cars came")
        );
        assert_eq!(
            text("did anyone leave a parcel between 2 and 4pm yesterday?").as_deref(),
            Some("did anyone leave a parcel")
        );
        assert_eq!(text("what happened last night"), None);
        assert_eq!(text("show me all events from yesterday"), None);
    }

    #[test]
    fn words_a_count_can_not_follow_are_named() {
        for (query, ignored) in [
            ("how many cars yesterday", vec![]),
            ("how many cars and trucks came last night?", vec![]),
            ("how many events were there on Monday", vec![]),
            ("how many people with dogs", vec![]),
            ("how many red cars", vec!["red"]),
            ("how many red cars in the driveway", vec!["red", "driveway"]),
            ("how many events without a car", vec!["without", "car"]),
            ("how many car parks", vec!["parks"]),
            ("how many cars on camera 2", vec!["2"]),
        ] {
            assert_eq!(at(NOW, query).ignored, ignored, "{query}");
        }
        // The caller's own filter wins, so these words are not followed.
        let now: Zoned = NOW.parse().unwrap();
        let set = Filter {
            from: Some(5),
            classes: vec!["dog".into()],
            ..Default::default()
        };
        let ignored = |q| read(q, &set, &now).ignored;
        assert_eq!(ignored("how many cars yesterday"), ["cars", "yesterday"]);
        assert_eq!(ignored("how many dogs"), Vec::<String>::new());
    }

    #[test]
    fn objects() {
        assert_eq!(classes("a woman with a dog"), [["person"], ["dog"]]);
        assert_eq!(classes("cars or trucks"), [["car", "truck"]]);
        assert_eq!(classes("cars, trucks"), [["car", "truck"]]);
        assert_eq!(classes("how many cars and trucks"), [["car", "truck"]]);
        assert!(classes("vehicles")[0].contains(&"truck".to_string()));
        assert_eq!(classes("who was here"), [["person"]]);
        for query in [
            "the car park",
            "an empty street with no cars",
            "driveway without a car",
            "parcel on the step",
            "carpet",
        ] {
            assert!(classes(query).is_empty(), "{query}");
        }
    }

    #[test]
    fn filters_the_caller_set_win() {
        let now: Zoned = NOW.parse().unwrap();
        let set = Filter {
            from: Some(5),
            classes: vec!["dog".into()],
            ..Default::default()
        };
        let r = read("cars yesterday", &set, &now);
        assert_eq!(r.understood, None);
        let set = Filter {
            from: Some(5),
            ..Default::default()
        };
        let u = read("cars yesterday", &set, &now).understood.unwrap();
        assert_eq!((u.summary.as_str(), u.from), ("cars", None));
    }

    #[test]
    fn classes_in_a_description() {
        assert_eq!(
            classes_in("A man walks his dog past a parked car. The man waves."),
            ["person", "dog", "car"]
        );
        assert_eq!(classes_in("detected:person:97% car:80%"), ["person", "car"]);
        assert!(classes_in("Motion: All").is_empty());
    }

    /// Nothing typed may panic: slices are cut by byte.
    #[test]
    fn odd_input_is_read_without_a_panic() {
        for query in [
            "",
            "   ",
            "?",
            "-",
            "last",
            "between",
            "between 2 and",
            "from monday to",
            "99:99pm",
            "0am",
            "24:00",
            "31 february",
            "\u{130}stanbul caf\u{e9} yesterday\u{2019}s \u{1f697}",
            "1000 months ago",
            "last 1000 weeks",
            "between tonight and yesterday",
            "9999-12-31",
            "-9999-01-01",
            "2-4",
        ] {
            at(NOW, query);
            at("2026-01-01T00:00:00[UTC]", query);
            classes_in(query);
        }
    }
}
