//! Content negotiation on `Accept`: which of the media types that a route
//! offers a client asks for (RFC 9110, section 12.5.1). `Format::of` and
//! the markdown test of `llms.rs` both call `negotiate`.

use std::cmp::Ordering;

use crate::routes::{media_type, weight};

/// How specific a media range of `Accept` is. A more specific range
/// gives the weight of a type.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Specificity {
    /// `*/*`.
    Any,
    /// `text/*`: each type of one group.
    AnyOfGroup,
    Exact,
}

/// The weight that `Accept` gives a media type, from its most specific
/// range, and where that range is in the list.
struct Preference {
    specificity: Specificity,
    weight: f64,
    place: usize,
}

/// The index in `offered` of the media type that `accept` gives the
/// highest weight, whatever the case or the parameters of the ranges.
/// At the same weight, the range listed first wins. At the same weight
/// from the same range, the type offered first wins. A type with weight
/// 0, or with a `q` that is not a number from 0 to 1, is refused. `None`
/// when `accept` gives no offered type a weight.
pub(crate) fn negotiate(accept: &str, offered: &[&str]) -> Option<usize> {
    let mut best: Option<(usize, Preference)> = None;
    for (index, wanted) in offered.iter().enumerate() {
        let Some(found) = preference(accept, wanted) else {
            continue;
        };
        if found.weight <= 0.0 {
            continue;
        }
        if let Some((_, chosen)) = &best {
            let kept = match chosen.weight.total_cmp(&found.weight) {
                Ordering::Greater => true,
                Ordering::Equal => chosen.place <= found.place,
                Ordering::Less => false,
            };
            if kept {
                continue;
            }
        }
        best = Some((index, found));
    }
    best.map(|(index, _)| index)
}

/// What `accept` says of `wanted`; `None` when no range matches it. Of
/// two ranges of the same specificity, the one with the higher weight
/// counts.
fn preference(accept: &str, wanted: &str) -> Option<Preference> {
    let mut found: Option<Preference> = None;
    for (place, range) in accept.split(',').enumerate() {
        let Some(specificity) = specificity(media_type(range), wanted) else {
            continue;
        };
        let range_weight = weight(range);
        if let Some(earlier) = &found
            && (earlier.specificity > specificity
                || (earlier.specificity == specificity && earlier.weight >= range_weight))
        {
            continue;
        }
        found = Some(Preference {
            specificity,
            weight: range_weight,
            place,
        });
    }
    found
}

fn specificity(range: &str, wanted: &str) -> Option<Specificity> {
    if range.eq_ignore_ascii_case(wanted) {
        return Some(Specificity::Exact);
    }
    if range == "*/*" {
        return Some(Specificity::Any);
    }
    let (group, subtype) = range.split_once('/')?;
    let (wanted_group, _) = wanted.split_once('/')?;
    (subtype == "*" && group.eq_ignore_ascii_case(wanted_group)).then_some(Specificity::AnyOfGroup)
}

#[cfg(test)]
mod tests {
    use super::negotiate;

    const OFFERED: [&str; 2] = ["application/json", "text/plain"];

    #[test]
    fn a_range_picks_the_offered_type_with_the_highest_weight() {
        let cases = [
            ("text/*;q=1, application/json;q=0.5", Some(1)),
            ("text/*", Some(1)),
            ("TEXT/*, image/png", Some(1)),
            ("application/*", Some(0)),
            ("*/*", Some(0)),
            ("*/*;q=0.1, text/plain;q=0.5", Some(1)),
            ("text/plain, application/json", Some(1)),
            ("application/json, text/plain", Some(0)),
            ("text/plain;q=0.8, application/json;q=0.8", Some(1)),
            ("text/plain;q=0.1, application/json;q=0.9", Some(0)),
            ("text/plain;q=0, text/plain;q=0.5", Some(1)),
            ("Application/JSON; charset=utf-8", Some(0)),
        ];
        for (accept, chosen) in cases {
            assert_eq!(negotiate(accept, &OFFERED), chosen, "{accept}");
        }
    }

    #[test]
    fn a_range_that_matches_nothing_or_refuses_picks_nothing() {
        let cases = [
            "",
            "text/html",
            "image/*",
            "text/plain;q=0, application/json;q=0",
            "text/plain;q=0, */*;q=0.5, application/json;q=0",
            "text/plain;q=nan",
            "text/plain;q=2",
            "text/plain;Q=0",
            "texts/*",
            "*/plain",
        ];
        for accept in cases {
            assert_eq!(negotiate(accept, &OFFERED), None, "{accept}");
        }
    }

    #[test]
    fn a_specific_range_overrides_a_wildcard_in_both_directions() {
        // `text/plain;q=0` refuses text although `*/*` allows it.
        assert_eq!(negotiate("text/plain;q=0, */*", &OFFERED), Some(0));
        // `text/plain` gives text 0.2 although `text/*` gives 1.
        assert_eq!(
            negotiate("text/*, text/plain;q=0.2, application/json;q=0.5", &OFFERED),
            Some(0)
        );
    }
}
