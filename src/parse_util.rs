use std::borrow::Cow;
use std::collections::HashMap;

use crate::{Date, Diagnostic, Error, Parsed, PublicationDate, Record};

/// Return [`Error::EmptyInput`] if `input` is empty or whitespace-only.
pub(crate) fn check_empty(input: &str) -> Result<(), Error> {
    if input.trim().is_empty() {
        return Err(Error::EmptyInput);
    }
    Ok(())
}

/// Remove a leading UTF-8 byte-order mark (U+FEFF). Exports from some databases begin with one.
/// Only a single mark at the very start is removed; one after leading whitespace, or later in the
/// input, is content.
pub(crate) fn strip_byte_order_mark(input: &str) -> &str {
    input.strip_prefix('\u{feff}').unwrap_or(input)
}

/// Normalise `\r\n` → `\n`. Returns a borrowed view when no `\r` is present
/// (the common case), avoiding allocation.
pub(crate) fn normalize_line_endings(input: &str) -> Cow<'_, str> {
    if input.contains('\r') {
        Cow::Owned(input.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(input)
    }
}

/// Append `text` to an existing `Option<String>`, separated by a space unless the existing value is
/// empty. Tag values are trimmed at the end and continuation lines are fully trimmed, so a blank
/// value is always empty, and a blank field continued on the next line becomes exactly `text`.
pub(crate) fn append_to_opt(field: &mut Option<String>, text: &str) {
    if let Some(existing) = field {
        push_continuation(existing, text);
    }
}

/// Append `text` to the last element of a slice, separated by a space unless that element is empty.
/// See [`append_to_opt`].
pub(crate) fn append_to_last(vec: &mut [String], text: &str) {
    if let Some(last) = vec.last_mut() {
        push_continuation(last, text);
    }
}

/// Append `text` to `existing`, with a separating space only when `existing` is not empty.
fn push_continuation(existing: &mut String, text: &str) {
    if !existing.is_empty() {
        existing.push(' ');
    }
    existing.push_str(text);
}

/// Return the first non-blank candidate, in the order given.
///
/// If every present candidate is blank, the first of them is returned, so a blank tag on its own
/// is kept as an empty value; if none is present, the result is `None`. Callers strip trailing
/// whitespace from every value, so a blank value is always empty.
pub(crate) fn first_non_blank<const N: usize>(candidates: [Option<String>; N]) -> Option<String> {
    // `min_by_key` keeps the first of equal keys, and `false` (non-empty) sorts before `true`.
    candidates
        .into_iter()
        .flatten()
        .min_by_key(String::is_empty)
}

/// Report [`Diagnostic::MissingTitle`] for the record starting at `line` if its title is `None` or
/// blank.
pub(crate) fn report_missing_title(
    title: Option<&str>,
    line: usize,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if title.is_none_or(|t| t.trim().is_empty()) {
        diagnostics.push(Diagnostic::MissingTitle { line });
    }
}

/// Assemble a [`Parsed`], sorting `diagnostics` by line. The sort is stable, so diagnostics on the
/// same line keep the order in which they were found.
pub(crate) fn parsed(records: Vec<Record>, mut diagnostics: Vec<Diagnostic>) -> Parsed {
    diagnostics.sort_by_key(Diagnostic::line);
    Parsed {
        records,
        diagnostics,
    }
}

/// Trim every value of a list field and drop the ones left empty, keeping the rest in order.
/// `str::trim` removes Unicode whitespace too, so a value of only such whitespace is dropped.
pub(crate) fn non_blank(values: Vec<String>) -> Vec<String> {
    values
        .into_iter()
        .filter_map(|value| {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
        .collect()
}

/// The values of a list field that are not blank, in order: the ones a serialiser writes.
pub(crate) fn non_blank_values(values: &[String]) -> impl Iterator<Item = &str> {
    values
        .iter()
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
}

/// Append `value` to the `extras` list under `key`.
pub(crate) fn push_extra(extras: &mut HashMap<String, Vec<String>>, key: String, value: &str) {
    extras.entry(key).or_default().push(value.to_owned());
}

/// The extras in `format`'s namespace, as `(tag, values)` pairs sorted by tag. The tag is the key
/// without its `"{format}:"` prefix.
pub(crate) fn own_extras<'a>(
    extras: &'a HashMap<String, Vec<String>>,
    format: &str,
) -> Vec<(&'a str, &'a [String])> {
    let mut own: Vec<(&str, &[String])> = extras
        .iter()
        .filter_map(|(key, values)| {
            let tag = key.strip_prefix(format)?.strip_prefix(':')?;
            Some((tag, values.as_slice()))
        })
        .collect();
    own.sort_unstable_by_key(|&(tag, _)| tag);
    own
}

/// Update the date being read, `slot`, with one more date `value`, read by `parse`.
///
/// A value `parse` reads replaces the date, so the last readable value wins. Text it cannot read
/// is kept, trimmed, as [`Date::Unparsed`], unless the date already is one that was read, which
/// wins over any text. A blank value leaves the date as it was.
pub(crate) fn update_date(
    slot: &mut Option<Date>,
    value: &str,
    parse: impl FnOnce(&str) -> Option<PublicationDate>,
) {
    if let Some(date) = parse(value) {
        *slot = Some(Date::Parsed(date));
    } else if !value.trim().is_empty() && !matches!(slot, Some(Date::Parsed(_))) {
        *slot = Some(Date::Unparsed(value.trim().to_owned()));
    }
}

#[cfg(test)]
mod tests {
    use proptest::collection::vec;
    use proptest::prelude::*;
    use test_strategy::proptest;

    use super::*;

    /// A year read from the whole of `value`, as a stand-in for a format's date parser.
    fn year_only(value: &str) -> Option<PublicationDate> {
        let year = value.trim().parse().ok()?;
        Some(PublicationDate {
            year,
            month: None,
            day: None,
        })
    }

    /// The date read from `values` in turn.
    fn read(values: &[&str]) -> Option<Date> {
        let mut slot = None;
        for value in values {
            update_date(&mut slot, value, year_only);
        }
        slot
    }

    /// A parsed date of only `year`.
    fn parsed(year: i32) -> Option<Date> {
        year_only(&year.to_string()).map(Date::Parsed)
    }

    /// A readable value replaces any date; text replaces text but not a readable date; a blank
    /// value changes nothing.
    #[test]
    fn every_transition() {
        assert_eq!(read(&[]), None);
        assert_eq!(read(&[" "]), None);
        assert_eq!(read(&["2020"]), parsed(2020));
        assert_eq!(
            read(&[" in press "]),
            Some(Date::Unparsed("in press".to_owned()))
        );
        assert_eq!(
            read(&["in press", "n.d."]),
            Some(Date::Unparsed("n.d.".to_owned()))
        );
        assert_eq!(read(&["in press", "2020"]), parsed(2020));
        assert_eq!(read(&["2020", "in press"]), parsed(2020));
        assert_eq!(read(&["2020", "2021"]), parsed(2021));
        assert_eq!(read(&["2020", ""]), parsed(2020));
        assert_eq!(
            read(&["in press", ""]),
            Some(Date::Unparsed("in press".to_owned()))
        );
    }

    /// Any sequence of values gives the last readable one, or else the last text that is not
    /// blank, trimmed, or else no date.
    #[proptest]
    fn matches_reference(
        #[strategy(vec(prop_oneof![
            (1900_i32..2100).prop_map(|year| year.to_string()),
            "[ a-z.]{0,6}",
        ], 0..6))]
        values: Vec<String>,
    ) {
        let values: Vec<&str> = values.iter().map(String::as_str).collect();
        let expected = values
            .iter()
            .rev()
            .find_map(|value| year_only(value))
            .map(Date::Parsed)
            .or_else(|| {
                values
                    .iter()
                    .rev()
                    .map(|value| value.trim())
                    .find(|value| !value.is_empty())
                    .map(|value| Date::Unparsed(value.to_owned()))
            });
        prop_assert_eq!(read(&values), expected);
    }
}
