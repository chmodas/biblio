//! Parser and serializer for the `RIS` bibliographic format.
//!
//! # References
//!
//! - [RIS format (Wikipedia)](https://en.wikipedia.org/wiki/RIS_(file_format))
//! - [RIS specification (gris docs)](https://gris.readthedocs.io/en/latest/specification.html)

use std::collections::HashMap;
use std::fmt::Write as _;

use winnow::Parser;
use winnow::token::{rest, take_while};

use crate::identifier;
use crate::parse_util::{
    append_to_last, append_to_opt, check_empty, first_non_blank, non_blank, non_blank_values,
    normalize_line_endings, own_extras, parsed, push_extra, report_missing_title,
    strip_byte_order_mark, update_date,
};
use crate::{Date, Diagnostic, Error, Parsed, PublicationDate, Record};

/// Parse `RIS`-formatted text into zero or more [`Record`]s.
///
/// Every record is kept, even one without a title. Problems are reported as diagnostics:
///
/// - [`Diagnostic::MissingTitle`]: a record has no `TI` or `T1`, or only a blank one.
/// - [`Diagnostic::UnterminatedRecord`]: a record is not closed with `ER` before the next `TY` or
///   the end of the input.
/// - [`Diagnostic::IgnoredLine`]: a line outside any record, or a non-tag line directly after `TY`.
///
/// A leading byte-order mark is ignored.
///
/// # Extras
///
/// Every tag without a field is kept in [`Record::extras`] as `"ris:{tag}"`, one value per
/// occurrence, with its continuation lines joined; the record type from `TY` is kept as `"ris:TY"`.
/// Tags that are read but lose to another are dropped: `T1` when `TI` is present, `Y1` and `PY`
/// that lose to another, all but the last `DB` and `LB`, and journal tags that lose to a
/// preferred one. The database from `DB` is kept in [`Record::database`], and the label from `LB`
/// in [`Record::label`].
///
/// # Date
///
/// The date is read from `PY` and `Y1`, wherever they appear: the last one a year can be read
/// from wins. When none can be read, the last one that is not blank is kept as
/// [`Date::Unparsed`]. A blank one changes nothing, and continuation lines of either are
/// ignored.
///
/// # Keywords and links
///
/// Each `KW` adds one keyword to [`Record::keywords`] and each `UR` one link to [`Record::urls`],
/// in order. Their continuation lines are joined to the value like any other tag's, so an export
/// that lists several keywords one per line under a single `KW` gives one keyword. Values are
/// trimmed, and blank ones are dropped.
///
/// # Identifiers
///
/// Every `SN`, with its continuation lines, may list identifiers. One is kept in [`Record::isbn`]
/// by the rule described there, and the others in `"ris:SN"`.
///
/// # Errors
///
/// Returns [`Error::EmptyInput`] if the input, after any leading byte-order mark, is empty or
/// whitespace-only.
///
/// # Journal
///
/// The journal is read from `JF`, `T2`, `JO`, `JA`, `J2` and `J1`, preferring them in that order
/// (full names before abbreviations) wherever they appear in the record. A tag with a blank value
/// never hides a less preferred tag with a value; if every journal tag is blank, the journal is an
/// empty string. `T2` is read for every record type, so for chapters, conference papers and books
/// the journal may hold the book, proceedings or series title.
pub fn parse(input: &str) -> Result<Parsed, Error> {
    let input = strip_byte_order_mark(input);
    check_empty(input)?;
    let input = normalize_line_endings(input);

    let mut records = Vec::new();
    let mut diagnostics = Vec::new();
    let mut pending: Option<PendingRecord> = None;

    // Each RIS line is one of three kinds:
    //   1. Tag line:  "XX  - value"  (exactly 2 uppercase chars, two spaces, dash, space)
    //   2. End tag:   "ER  -"        (finalizes the current record)
    //   3. Start tag: "TY  - TYPE"   (begins a new record)
    // Lines that don't match a tag pattern while inside a record are continuation lines.
    for (line_idx, line) in input.lines().enumerate() {
        let line_number = line_idx + 1;

        if line.trim().is_empty() {
            continue;
        }

        if let Ok((tag, value)) = tag_line.parse(line) {
            match tag {
                // TY starts a new record, closing any record still open.
                "TY" => {
                    if let Some(open) = pending.take() {
                        diagnostics.push(Diagnostic::UnterminatedRecord {
                            line: open.line_start,
                        });
                        records.push(open.finish(&mut diagnostics));
                    }
                    let mut open = PendingRecord {
                        line_start: line_number,
                        ..PendingRecord::default()
                    };
                    push_extra(&mut open.extras, "ris:TY".to_owned(), value);
                    pending = Some(open);
                }
                // ER finalizes the current record.
                "ER" => match pending.take() {
                    Some(open) => records.push(open.finish(&mut diagnostics)),
                    None => diagnostics.push(Diagnostic::IgnoredLine { line: line_number }),
                },
                // Any other tag – dispatch to the current record.
                _ => match pending.as_mut() {
                    Some(open) => open.dispatch(tag, value),
                    None => diagnostics.push(Diagnostic::IgnoredLine { line: line_number }),
                },
            }
        } else if !pending
            .as_mut()
            .is_some_and(|open| open.append_continuation(line.trim()))
        {
            // Neither a tag nor a continuation of one.
            diagnostics.push(Diagnostic::IgnoredLine { line: line_number });
        }
    }

    // Keep a record that was never closed with ER.
    if let Some(open) = pending.take() {
        diagnostics.push(Diagnostic::UnterminatedRecord {
            line: open.line_start,
        });
        records.push(open.finish(&mut diagnostics));
    }

    Ok(parsed(records, diagnostics))
}

/// Serialize [`Record`]s to `RIS` format.
///
/// The record type comes from `extras["ris:TY"]`, falling back to `JOUR` (journal article). Pages
/// are split into `SP`/`EP` tags on hyphens or en-dashes. Other `ris:` extras are written as tags
/// after the fields, sorted by tag; keys that are not two-character tags, and tags the parser reads
/// into fields, are skipped. The exception is `ris:SN`, the identifiers listed beside
/// [`Record::isbn`], which are written as `SN` lines after it. A date that could not be read is
/// written as `PY` with its text. Extras of other formats are not
/// written.
#[must_use]
pub fn serialize(records: &[Record]) -> String {
    let mut buf = String::new();

    for (i, record) in records.iter().enumerate() {
        if i > 0 {
            buf.push('\n');
        }

        let record_type = record
            .extras
            .get("ris:TY")
            .and_then(|values| values.first())
            .map_or("JOUR", String::as_str);
        write_tag(&mut buf, "TY", record_type);
        if let Some(title) = &record.title {
            write_tag(&mut buf, "TI", title);
        }

        for author in &record.authors {
            write_tag(&mut buf, "AU", author);
        }

        match &record.date {
            Some(Date::Parsed(date)) => write_tag(&mut buf, "PY", &format_date(*date)),
            Some(Date::Unparsed(text)) => write_tag(&mut buf, "PY", text),
            None => {}
        }

        if let Some(journal) = &record.journal {
            write_tag(&mut buf, "JO", journal);
        }

        if let Some(doi) = &record.doi {
            write_tag(&mut buf, "DO", doi);
        }

        if let Some(pages) = &record.pages {
            // Split pages on hyphen or en-dash for SP/EP.
            let normalized = pages.replace('\u{2013}', "-");
            if let Some((sp, ep)) = normalized.split_once('-') {
                write_tag(&mut buf, "SP", sp.trim());
                write_tag(&mut buf, "EP", ep.trim());
            } else {
                write_tag(&mut buf, "SP", &normalized);
            }
        }

        if let Some(volume) = &record.volume {
            write_tag(&mut buf, "VL", volume);
        }

        if let Some(number) = &record.number {
            write_tag(&mut buf, "IS", number);
        }

        if let Some(abstract_text) = &record.abstract_text {
            write_tag(&mut buf, "AB", abstract_text);
        }

        if let Some(isbn) = &record.isbn {
            write_tag(&mut buf, "SN", isbn);
        }
        for isbn in record.extras.get("ris:SN").into_iter().flatten() {
            write_tag(&mut buf, "SN", isbn);
        }

        if let Some(database) = &record.database {
            write_tag(&mut buf, "DB", database);
        }

        if let Some(label) = &record.label {
            write_tag(&mut buf, "LB", label);
        }

        for keyword in non_blank_values(&record.keywords) {
            write_tag(&mut buf, "KW", keyword);
        }

        for url in non_blank_values(&record.urls) {
            write_tag(&mut buf, "UR", url);
        }

        // Extras of this format, sorted by tag for deterministic output.
        for (tag, values) in own_extras(&record.extras, "ris") {
            if is_tag_shape(tag) && !is_read_tag(tag) {
                for value in values {
                    write_tag(&mut buf, tag, value);
                }
            }
        }

        write_tag(&mut buf, "ER", "");
    }

    buf
}

fn write_tag(buf: &mut String, tag: &str, value: &str) {
    if value.is_empty() {
        let _ = writeln!(buf, "{tag}  -");
    } else {
        let _ = writeln!(buf, "{tag}  - {value}");
    }
}

fn format_date(date: PublicationDate) -> String {
    let month = date.month.map_or(String::new(), |m| format!("{m:02}"));
    let day = date.day.map_or(String::new(), |d| format!("{d:02}"));
    format!("{}/{month}/{day}/", date.year)
}

fn parse_date(value: &str) -> Option<PublicationDate> {
    let mut parts = value.split('/');
    let year = parts.next()?.trim().parse::<i32>().ok()?;
    let month = parts
        .next()
        .and_then(|s| s.trim().parse::<u8>().ok())
        .filter(|m| (1..=12).contains(m));
    let day = parts
        .next()
        .and_then(|s| s.trim().parse::<u8>().ok())
        .filter(|d| (1..=31).contains(d));
    Some(PublicationDate { year, month, day })
}

/// Parse a single `RIS` tag line into its (tag, value) pair.
///
/// The `RIS` line format is exactly: 2 uppercase characters, two spaces, a dash, a space, then the
/// value. For example:
///
/// ```text
/// TI  - Article title here
/// AU  - Doe, Jane
/// ER  -
/// ```
///
/// The `winnow` parser consumes `input` left to right through a chain of `parse_next` calls. Each
/// call advances the input past what it matched or returns `Err` to signal the line isn't a valid
/// tag line.
fn tag_line<'a>(input: &mut &'a str) -> winnow::ModalResult<(&'a str, &'a str)> {
    // Consume exactly 2 uppercase ASCII characters for the tag (e.g. "TI", "AU", "ER").
    let tag = take_while(2..=2, |c: char| {
        c.is_ascii_uppercase() || c.is_ascii_digit()
    })
    .parse_next(input)?;
    // Match the literal separator "  - " (two spaces, dash, space).
    // For end-of-record "ER  -", the trailing space may be absent.
    "  -".parse_next(input)?;
    let value = rest.parse_next(input)?;
    let value = value.strip_prefix(' ').unwrap_or(value);
    Ok((tag, value.trim_end()))
}

/// The tags that carry a journal name, in order of preference: full names (`JF`, `T2`) first, then
/// `JO`, then the abbreviations (`JA`, `J2`, and the user abbreviation `J1`).
const JOURNAL_TAGS: [&str; 6] = ["JF", "T2", "JO", "JA", "J2", "J1"];

/// Whether the parser reads `tag` itself, into a field or as record structure, rather than keeping
/// it in `extras`. The serialiser never writes such a tag from `extras`.
fn is_read_tag(tag: &str) -> bool {
    journal_index(tag).is_some()
        || matches!(
            tag,
            "TY" | "ER"
                | "TI"
                | "T1"
                | "AU"
                | "A1"
                | "PY"
                | "Y1"
                | "DO"
                | "SP"
                | "EP"
                | "VL"
                | "IS"
                | "AB"
                | "N2"
                | "SN"
                | "DB"
                | "LB"
                | "KW"
                | "UR"
        )
}

/// Whether `tag` has the shape of a `RIS` tag: two uppercase ASCII letters or digits.
fn is_tag_shape(tag: &str) -> bool {
    tag.len() == 2
        && tag
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Return the position of `tag` in [`JOURNAL_TAGS`], or `None` if it does not carry a journal.
fn journal_index(tag: &str) -> Option<usize> {
    JOURNAL_TAGS.iter().position(|t| *t == tag)
}

/// A record being read, before its fields are combined into a [`Record`].
#[derive(Default)]
struct PendingRecord {
    /// Line of the record's `TY` tag.
    line_start: usize,
    ti_title: Option<String>,
    t1_title: Option<String>,
    authors: Vec<String>,
    date: Option<Date>,
    /// The value of each journal tag, indexed like [`JOURNAL_TAGS`]. The journal is chosen from
    /// these in [`PendingRecord::finish`].
    journals: [Option<String>; JOURNAL_TAGS.len()],
    doi: Option<String>,
    start_page: Option<String>,
    end_page: Option<String>,
    volume: Option<String>,
    number: Option<String>,
    abstract_text: Option<String>,
    /// The value of every `SN`, from which [`PendingRecord::finish`] chooses the identifier.
    isbns: Vec<String>,
    database: Option<String>,
    label: Option<String>,
    keywords: Vec<String>,
    urls: Vec<String>,
    /// Values of tags that are not read into a field, keyed `"ris:{tag}"`.
    extras: HashMap<String, Vec<String>>,
    last_tag: Option<String>,
}

impl PendingRecord {
    fn dispatch(&mut self, tag: &str, value: &str) {
        if let Some(i) = journal_index(tag) {
            self.journals[i] = Some(value.to_owned());
        } else {
            match tag {
                "TI" => self.ti_title = Some(value.to_owned()),
                "T1" => self.t1_title = Some(value.to_owned()),
                "AU" | "A1" => self.authors.push(value.to_owned()),
                "PY" | "Y1" => update_date(&mut self.date, value, parse_date),
                "DO" => self.doi = Some(value.to_owned()),
                "SP" => self.start_page = Some(value.to_owned()),
                "EP" => self.end_page = Some(value.to_owned()),
                "VL" => self.volume = Some(value.to_owned()),
                "IS" => self.number = Some(value.to_owned()),
                "AB" | "N2" => self.abstract_text = Some(value.to_owned()),
                "SN" => self.isbns.push(value.to_owned()),
                "DB" => self.database = Some(value.to_owned()),
                "LB" => self.label = Some(value.to_owned()),
                "KW" => self.keywords.push(value.to_owned()),
                "UR" => self.urls.push(value.to_owned()),
                // Keep this list in step with `is_read_tag`.
                _ => push_extra(&mut self.extras, format!("ris:{tag}"), value),
            }
        }
        self.last_tag = Some(tag.to_owned());
    }

    /// Append a continuation line to the field of the previous tag. Returns `false` if there is no
    /// previous tag to continue; a tag whose field is not read still takes its continuation lines.
    fn append_continuation(&mut self, text: &str) -> bool {
        let Some(tag) = self.last_tag.as_deref() else {
            return false;
        };
        if let Some(i) = journal_index(tag) {
            append_to_opt(&mut self.journals[i], text);
            return true;
        }
        match tag {
            "TI" => append_to_opt(&mut self.ti_title, text),
            "T1" => append_to_opt(&mut self.t1_title, text),
            "AB" | "N2" => append_to_opt(&mut self.abstract_text, text),
            "DB" => append_to_opt(&mut self.database, text),
            "LB" => append_to_opt(&mut self.label, text),
            "AU" | "A1" => append_to_last(&mut self.authors, text),
            "SN" => append_to_last(&mut self.isbns, text),
            "KW" => append_to_last(&mut self.keywords, text),
            "UR" => append_to_last(&mut self.urls, text),
            _ => {
                if let Some(values) = self.extras.get_mut(&format!("ris:{tag}")) {
                    append_to_last(values, text);
                }
            }
        }
        true
    }

    /// Combine the fields into a [`Record`], reporting a missing title.
    fn finish(self, diagnostics: &mut Vec<Diagnostic>) -> Record {
        // Prefer TI over T1.
        let title = self.ti_title.or(self.t1_title);
        report_missing_title(title.as_deref(), self.line_start, diagnostics);

        // Combine SP + EP into a single pages string.
        let pages = match (self.start_page, self.end_page) {
            (Some(sp), Some(ep)) => Some(format!("{sp}-{ep}")),
            (Some(sp), None) => Some(sp),
            _ => None,
        };

        let journal = first_non_blank(self.journals);
        let mut extras = self.extras;
        let isbn =
            identifier::choose_into(self.isbns.iter().map(String::as_str), &mut extras, "ris:SN");

        Record {
            title,
            authors: self.authors,
            date: self.date,
            journal,
            doi: self.doi,
            pages,
            volume: self.volume,
            number: self.number,
            abstract_text: self.abstract_text,
            isbn,
            database: self.database,
            label: self.label,
            keywords: non_blank(self.keywords),
            urls: non_blank(self.urls),
            extras,
        }
    }
}
