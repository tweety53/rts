//! The parts of a wasm source map that say which source file each code offset came from.

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Deserialize)]
struct Raw {
    sources: Vec<Option<String>>,
    mappings: String,
}

/// The sources of a source map, and for every mapped code offset the source it came from, in
/// order of offset.
pub struct SourceMap {
    pub sources: Vec<String>,
    /// (byte offset in the wasm file, index into `sources`), sorted by offset.
    pub segments: Vec<(u64, u32)>,
}

impl SourceMap {
    pub fn parse(text: &str) -> Result<SourceMap> {
        let raw: Raw = serde_json::from_str(text).context("reading the source map")?;
        let sources = raw
            .sources
            .into_iter()
            .map(Option::unwrap_or_default)
            .collect();
        let mut segments = Vec::new();
        // A wasm source map has one line; its columns are byte offsets in the file. Every
        // field is relative to the one before it.
        let mut source = 0i64;
        for line in raw.mappings.split(';') {
            let mut column = 0i64;
            for segment in line.split(',').filter(|s| !s.is_empty()) {
                let fields = vlq(segment)?;
                column += fields[0];
                if fields.len() >= 4 {
                    source += fields[1];
                    segments.push((
                        u64::try_from(column).context("a negative offset")?,
                        u32::try_from(source).context("a negative source")?,
                    ));
                }
            }
        }
        segments.sort_by_key(|s| s.0);
        Ok(SourceMap { sources, segments })
    }

    /// The sources of the segments within `range`.
    pub fn sources_in(&self, range: std::ops::Range<u64>) -> impl Iterator<Item = u32> + '_ {
        let start = self.segments.partition_point(|s| s.0 < range.start);
        self.segments[start..]
            .iter()
            .take_while(move |s| s.0 < range.end)
            .map(|s| s.1)
    }
}

/// The numbers of one Base64 VLQ segment.
fn vlq(segment: &str) -> Result<Vec<i64>> {
    let mut out = Vec::new();
    let (mut value, mut shift) = (0i64, 0u32);
    for c in segment.bytes() {
        let digit = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => bail!("not a source map segment: {segment}"),
        } as i64;
        value += (digit & 31) << shift;
        if digit & 32 != 0 {
            shift += 5;
            continue;
        }
        out.push(if value & 1 == 1 {
            -(value >> 1)
        } else {
            value >> 1
        });
        (value, shift) = (0, 0);
    }
    if shift != 0 {
        bail!("a source map segment ends mid-number: {segment}");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_vlq_numbers() {
        assert_eq!(vlq("AAAA").unwrap(), [0, 0, 0, 0]);
        assert_eq!(vlq("CAAC").unwrap(), [1, 0, 0, 1]);
        assert_eq!(vlq("D").unwrap(), [-1]);
        assert_eq!(vlq("gB").unwrap(), [16]);
        assert!(vlq("g").is_err());
    }

    #[test]
    fn segments_carry_absolute_offsets_and_sources() {
        // Offsets 10, 12 (source 0) and 18 (source 1); a one-field segment maps nothing.
        let map = SourceMap::parse(r#"{"sources":["a.kt","b.kt"],"mappings":"UAAA,EAAA,E,ICAA"}"#)
            .unwrap();
        assert_eq!(map.sources, ["a.kt", "b.kt"]);
        assert_eq!(map.segments, [(10, 0), (12, 0), (18, 1)]);
        assert_eq!(map.sources_in(11..21).collect::<Vec<_>>(), [0, 1]);
        assert_eq!(map.sources_in(13..18).count(), 0);
    }
}
