//! Checking what a generated answer cites.
//!
//! The model is told to cite only the events it was given, and small ones
//! sometimes make an event up. An id that was not in the results is taken out,
//! and so is a sentence left with nothing else to show for it.

use once_cell::sync::Lazy;
use regex::{Captures, Regex};

/// "[event 512]", "[events 512, 513]", "[512]", and a link's target after it.
static BRACKETED: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\[\s*(?:events?\b[\s:]*(?:ids?\b[\s:]*)?)?#?\d+(?:(?:[\s,;&]|and|events?\b|#)+\d+)*\s*\](?:\([^)]*\))?",
    )
    .unwrap()
});

/// "event 512", "event #512", "event_id: 512", "events 512, 513 and 514".
static WRITTEN: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(?:events[\s:]*(?:ids?\b[\s:]*)?#?\d+(?:\s*(?:,\s*and|,|&|and)\s*#?\d+)*|event(?:[\s_]*id)?[\s:]*#?\d+)\b",
    )
    .unwrap()
});

/// What a citation taken out leaves behind: "(  )", or a space before a stop.
static GAP: Lazy<Regex> = Lazy::new(|| Regex::new(r"\s*\(\s*\)|\s+([.,;!?])").unwrap());

static NUMBER: Lazy<Regex> = Lazy::new(|| Regex::new(r"\d+").unwrap());

/// `answer` with only citations of `known` events, or `None` when nothing of it
/// is left.
pub fn check(answer: &str, known: &[u64]) -> Option<String> {
    let mut out = String::with_capacity(answer.len());
    for sentence in sentences(answer) {
        let mut good = 0;
        let mut bad = 0;
        let mut keep = |c: &Captures, open: &str, close: &str| {
            let all: Vec<&str> = NUMBER.find_iter(cited(&c[0])).map(|n| n.as_str()).collect();
            let ids: Vec<&str> = all
                .iter()
                .copied()
                .filter(|n| n.parse().is_ok_and(|id| known.contains(&id)))
                .collect();
            good += ids.len();
            if ids.len() == all.len() {
                return c[0].to_string();
            }
            bad += all.len() - ids.len();
            match ids[..] {
                [] => String::new(),
                [id] => format!("{open}event {id}{close}"),
                _ => format!("{open}events {}{close}", ids.join(", ")),
            }
        };
        let checked = BRACKETED.replace_all(sentence, |c: &Captures| keep(c, "[", "]"));
        // What is in brackets by now is good, and must not count twice.
        let mut last = 0;
        let mut checked_all = String::with_capacity(checked.len());
        for b in BRACKETED.find_iter(&checked) {
            checked_all +=
                &WRITTEN.replace_all(&checked[last..b.start()], |c: &Captures| keep(c, "", ""));
            checked_all += b.as_str();
            last = b.end();
        }
        checked_all += &WRITTEN.replace_all(&checked[last..], |c: &Captures| keep(c, "", ""));
        if bad == 0 || good > 0 {
            out += &if bad > 0 {
                GAP.replace_all(&checked_all, "$1").into_owned()
            } else {
                checked_all
            };
        } else if sentence.ends_with('\n') && !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
    }
    let out = out.trim();
    out.contains(|c: char| c.is_alphanumeric())
        .then(|| out.to_string())
}

/// The citation without a link's target, whose numbers are not ids of their own.
fn cited(citation: &str) -> &str {
    citation.split("](").next().unwrap_or(citation)
}

/// `text` cut after each sentence and line. A citation that follows the full
/// stop belongs to the sentence before it.
fn sentences(text: &str) -> Vec<&str> {
    static END: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"(?:[.!?](?:\s*\[[^\]\n]*\](?:\([^)\n]*\))?)*[.]?(?:\s+|$))|\n+").unwrap()
    });
    let mut out = Vec::new();
    let mut start = 0;
    for end in END.find_iter(text) {
        out.push(&text[start..end.end()]);
        start = end.end();
    }
    out.push(&text[start..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn becomes(answer: &str, expected: &str) {
        assert_eq!(
            check(answer, &[512, 513]).as_deref().unwrap_or(""),
            expected
        );
    }

    #[test]
    fn an_answer_that_cites_its_events_is_left_alone() {
        for answer in [
            "A person came to the door [event 512]. A car left at 14:30 [event 513].",
            "Two cars: [events 512, 513].",
            "See event 512 and event #513.",
            "Seen in [event 512](/events/512).",
            "- 3 people [512]\n- 2 dogs [513]",
            "The events don't answer the question.",
            "There were 7 events on 29 December.",
        ] {
            becomes(answer, answer);
        }
    }

    #[test]
    fn made_up_events_are_dropped_with_what_rests_on_them() {
        becomes(
            "A person came [event 512]. A burglar came [event 999]. A car left [event 513].",
            "A person came [event 512]. A car left [event 513].",
        );
        // The citation can follow the full stop.
        becomes(
            "A person came. [event 512] A burglar. [event 999]",
            "A person came. [event 512]",
        );
        becomes(
            "- a cat [event 999]\n- a dog [event 512]",
            "- a dog [event 512]",
        );
        becomes(
            "In event 999 a dog barked. All was quiet.",
            "All was quiet.",
        );
    }

    #[test]
    fn a_sentence_with_a_real_event_keeps_that_one() {
        becomes("Cars came [events 512, 999].", "Cars came [event 512].");
        becomes(
            "Cars came [event 512, event 999, event 513].",
            "Cars came [events 512, 513].",
        );
        becomes(
            "Events 512, 999 and 513 show cars.",
            "events 512, 513 show cars.",
        );
        becomes(
            "Cars came [event 512] [event 999].",
            "Cars came [event 512].",
        );
    }

    #[test]
    fn an_answer_with_nothing_real_in_it_is_no_answer() {
        assert_eq!(check("It was event 7.", &[512]), None);
        assert_eq!(check("[event 7]", &[]), None);
        assert_eq!(check("  ", &[512]), None);
        assert_eq!(check("[event 99999999999999999999999]", &[512]), None);
    }
}
