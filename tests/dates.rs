//! A date that cannot be read is kept as its text in every format.

use biblio::csv::{Layout, parse_as};
use biblio::{Date, bibtex, csv, endnote_xml, nbib, ris};

/// `in press` is kept as the date's text in every format.
#[test]
fn unreadable_date_kept_in_every_format() {
    let results = [
        ris::parse("TY  - JOUR\nTI  - T\nPY  - in press\nER  -\n"),
        nbib::parse("PMID- 1\nTI  - T\nDP  - in press\n"),
        endnote_xml::parse(
            "<xml><records><record><titles><title>T</title></titles><dates><year>in press</year></dates></record></records></xml>",
        ),
        bibtex::parse("@article{k, title = {T}, year = {in press}}"),
        csv::parse("title,year\nT,in press\n"),
        parse_as(Layout::Zotero, "Title,Date\nT,in press\n"),
        parse_as(Layout::Syrf, "Title,Year\nT,in press\n"),
    ];
    for parsed in results {
        let record = &parsed.unwrap().records[0];
        assert_eq!(
            record.date,
            Some(Date::Unparsed("in press".to_owned())),
            "{record:?}"
        );
    }
}
