//! Reader for NoPayStation's `PSP_GAMES.tsv`, the game index pkgj browses.
//!
//! Tab-separated, one game per line, with a header row:
//!
//! ```text
//! Title ID  Region  Type  Name  PKG direct link  Content ID  Last Modification Date
//! RAP  Download .RAP file  File Size  SHA256
//! ```
//!
//! The column mapping and the rules for skipping rows follow pkgj's `db.cpp`
//! (`ModePspGames`). pkgj identifies a game by the title ID embedded in its
//! content ID, not by the first column.

extern crate alloc;

use alloc::vec::Vec;
use core::fmt;

/// Row numbers in the database are 1-based, counting the header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseError {
    /// Number of the line that could not be parsed.
    pub line: usize,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "malformed database line {}", self.line)
    }
}

/// One game of the database.
///
/// All fields are slices into the input text, so parsing a real catalog does
/// not allocate per field (important on the PSP, whose allocator uses a
/// kernel object per allocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Item<'a> {
    /// Title ID such as `"NPUF30007"`, without a dash.
    pub title_id: &'a str,

    /// Region as written in the database (`"US"`, `"EU"`, `"JP"`, `"ASIA"`).
    pub region: &'a str,

    /// Human-readable name.
    pub name: &'a str,

    /// Address of the PKG holding the game.
    pub url: &'a str,

    /// Content ID such as `"UP0555-NPUF30007_00-BOMBERMAN940EH01"`.
    pub content_id: &'a str,

    /// Modification date, as written in the database.
    pub last_modified: &'a str,

    /// Size of the PKG, in bytes.
    pub size: u64,

    /// SHA-256 digest of the PKG, when the database provides one.
    pub digest: Option<[u8; 32]>,
}

/// Parses a whole database.
///
/// The header row is skipped, and so are games whose PKG is not distributed
/// (`MISSING`, `CART ONLY`). Any other malformed line is an error carrying
/// its line number.
pub fn parse(input: &str) -> Result<Vec<Item<'_>>, ParseError> {
    let mut items = Vec::new();

    for (line_number, line) in input.lines().enumerate() {
        let line_number = line_number + 1;
        if line_number == 1 || line.is_empty() {
            continue;
        }

        let malformed = || ParseError { line: line_number };
        let mut columns = line.split('\t');
        let mut column = || columns.next().ok_or_else(malformed);

        let _title_id_column = column()?;
        let region = column()?;
        let _kind = column()?;
        let name = column()?;
        let url = column()?;
        let content_id = column()?;
        let last_modified = column()?;
        let _rap = column()?;
        let _rap_url = column()?;
        let size = column()?;
        let digest = column()?;

        // Games that are not distributed have no file size or digest, so
        // check the availability markers before requiring a numeric size.
        if url.is_empty() || url == "MISSING" || url == "CART ONLY" {
            continue;
        }
        let size = size.parse::<u64>().map_err(|_| malformed())?;

        items.push(Item {
            title_id: content_id_from(content_id),
            region,
            name,
            url,
            content_id,
            last_modified,
            size,
            digest: parse_digest(digest),
        });
    }

    Ok(items)
}

/// Extracts the title ID from a content ID.
///
/// In `"UP0555-NPUF30007_00-…"`, the title ID is characters 7 to 16
/// (`"NPUF30007"`). An unusually short content ID yields an empty ID, as in
/// pkgj.
fn content_id_from(content_id: &str) -> &str {
    content_id.get(7..16).unwrap_or("")
}

fn parse_digest(digest: &str) -> Option<[u8; 32]> {
    if digest.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        let pair = digest.get(i * 2..i * 2 + 2)?;
        *byte = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_prelude::*;

    const HEADER: &str = "Title ID\tRegion\tType\tName\tPKG direct link\tContent ID\tLast Modification Date\tRAP\tDownload .RAP file\tFile Size\tSHA256";

    fn row(
        region: &str,
        name: &str,
        url: &str,
        content_id: &str,
        size: &str,
        digest: &str,
    ) -> String {
        format!(
            "IGNORED-00001\t{region}\tGame\t{name}\t{url}\t{content_id}\t2021-04-23 02:52:02\t\t\t{size}\t{digest}"
        )
    }

    #[test]
    fn parses_games() {
        let input = [
            HEADER,
            &row(
                "US",
                "Bomberman '94 (PC Engine)",
                "http://zeus.dl.playstation.net/cdn/UP0555/NPUF30007_00/uaHYyreBQJk.pkg",
                "UP0555-NPUF30007_00-BOMBERMAN940EH01",
                "18637808",
                "b4d36c61f83c75a9506345059a7588724abc64ff8c9ede831f3bbd36c785e725",
            ),
            &row(
                "EU",
                "A Game",
                "http://example/eu.pkg",
                "EP1006-NPEG00042_00-AGAME00000000001",
                "1000",
                "",
            ),
            "",
        ]
        .join("\n");

        let items = parse(&input).unwrap();
        assert_eq!(items.len(), 2);

        assert_eq!(
            items[0],
            Item {
                title_id: "NPUF30007",
                region: "US",
                name: "Bomberman '94 (PC Engine)",
                url: "http://zeus.dl.playstation.net/cdn/UP0555/NPUF30007_00/uaHYyreBQJk.pkg",
                content_id: "UP0555-NPUF30007_00-BOMBERMAN940EH01",
                last_modified: "2021-04-23 02:52:02",
                size: 18_637_808,
                digest: Some([
                    0xb4, 0xd3, 0x6c, 0x61, 0xf8, 0x3c, 0x75, 0xa9, 0x50, 0x63, 0x45, 0x05, 0x9a,
                    0x75, 0x88, 0x72, 0x4a, 0xbc, 0x64, 0xff, 0x8c, 0x9e, 0xde, 0x83, 0x1f, 0x3b,
                    0xbd, 0x36, 0xc7, 0x85, 0xe7, 0x25,
                ]),
            }
        );

        assert_eq!(
            (items[1].title_id, items[1].size, items[1].digest),
            ("NPEG00042", 1000, None)
        );
    }

    #[test]
    fn skips_games_without_a_download() {
        let missing = row("US", "Missing", "MISSING", "UP0555-NPUF30007_00-X", "1", "");
        let cart = row(
            "US",
            "Cart only",
            "CART ONLY",
            "UP0000-UCUS98732_00-X",
            "1",
            "",
        );
        let empty = row("US", "No link", "", "UP0000-UCUS98732_00-X", "1", "");
        // Real PSP_GAMES.tsv rows for unavailable games leave the size and
        // digest columns blank.
        let unavailable =
            "NPUH10036\tUS\tPSP\tUnavailable\tMISSING\tUP0177-NPUH10036_00-X\t\t\t\t\t";
        let input = [HEADER, &missing, &cart, &empty, unavailable].join("\n");

        assert_eq!(parse(&input), Ok(Vec::new()));
    }

    #[test]
    fn malformed_lines_report_their_number() {
        let good = row(
            "US",
            "Good",
            "http://example/g.pkg",
            "UP0000-UCUS98732_00-X",
            "10",
            "",
        );
        let truncated = "UCUS98732\tUS\tGame\tTruncated\thttp://example/t.pkg";
        let bad_size = row(
            "US",
            "Bad size",
            "http://example/b.pkg",
            "UP0000-UCUS98732_00-X",
            "10 MB",
            "",
        );
        let crlf = format!(
            "{}\r",
            row(
                "JP",
                "Windows line endings",
                "http://example/c.pkg",
                "JP0000-NPJG00001_00-X",
                "5",
                ""
            )
        );

        let input = [HEADER, &good, &truncated].join("\n");
        assert_eq!(parse(&input), Err(ParseError { line: 3 }));

        let input = [HEADER, &bad_size].join("\r\n");
        assert_eq!(parse(&input), Err(ParseError { line: 2 }));

        let input = [HEADER, &good, &crlf].join("\n");
        assert_eq!(parse(&input).unwrap().len(), 2);
    }

    #[test]
    fn title_id_comes_from_the_content_id() {
        assert_eq!(
            content_id_from("UP0555-NPUF30007_00-BOMBERMAN940EH01"),
            "NPUF30007"
        );
        assert_eq!(content_id_from("SHORT"), "");
    }
}
