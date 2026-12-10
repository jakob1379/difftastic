use std::collections::BTreeMap;

use line_numbers::LineNumber;
use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};

use crate::display::context::{all_matched_lines_filled, opposite_positions};
use crate::display::hunks::{
    matched_lines_indexes_for_hunk, matched_pos_to_hunks, merge_adjacent,
    try_matched_lines_indexes_for_hunk,
};
use crate::display::side_by_side::lines_with_novel;
use crate::lines::MaxLine;
use crate::parse::syntax::{self, MatchedPos, StringKind};
use crate::summary::{DiffResult, FileContent, FileFormat};

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Status {
    Unchanged,
    Changed,
    Created,
    Deleted,
}

#[derive(Debug)]
struct File<'f> {
    language: &'f FileFormat,
    path: &'f str,
    aligned_lines: Vec<(Option<u32>, Option<u32>)>,
    chunks: Vec<Vec<Line<'f>>>,
    moves: Vec<Move>,
    status: Status,
}

#[derive(Debug, Serialize)]
struct LineRange {
    start: u32,
    end: u32,
}

#[derive(Debug, Serialize)]
struct Move {
    id: u32,
    edited: bool,
    lhs: LineRange,
    rhs: LineRange,
}

impl<'f> File<'f> {
    fn with_sections(
        language: &'f FileFormat,
        path: &'f str,
        aligned_lines: Vec<(Option<u32>, Option<u32>)>,
        chunks: Vec<Vec<Line<'f>>>,
        moves: Vec<Move>,
    ) -> Self {
        File {
            language,
            path,
            aligned_lines,
            chunks,
            moves,
            status: Status::Changed,
        }
    }

    fn with_status(language: &'f FileFormat, path: &'f str, status: Status) -> Self {
        File {
            language,
            path,
            aligned_lines: Vec::new(),
            chunks: Vec::new(),
            moves: Vec::new(),
            status,
        }
    }
}

impl<'f> From<&'f DiffResult> for File<'f> {
    fn from(summary: &'f DiffResult) -> Self {
        match (&summary.lhs_src, &summary.rhs_src) {
            (FileContent::Text(lhs_src), FileContent::Text(rhs_src)) => {
                // TODO: move into function as it effectively duplicates the hunk computation in main::diff_file_content.
                let opposite_to_lhs = opposite_positions(&summary.lhs_positions);
                let opposite_to_rhs = opposite_positions(&summary.rhs_positions);

                let hunks = matched_pos_to_hunks(&summary.lhs_positions, &summary.rhs_positions);
                let hunks = merge_adjacent(
                    &hunks,
                    &opposite_to_lhs,
                    &opposite_to_rhs,
                    lhs_src.max_line(),
                    rhs_src.max_line(),
                    0,
                );

                if hunks.is_empty() {
                    return File::with_status(
                        &summary.file_format,
                        &summary.display_path,
                        Status::Unchanged,
                    );
                }

                if lhs_src.is_empty() {
                    return File::with_status(
                        &summary.file_format,
                        &summary.display_path,
                        Status::Created,
                    );
                }
                if rhs_src.is_empty() {
                    return File::with_status(
                        &summary.file_format,
                        &summary.display_path,
                        Status::Deleted,
                    );
                }

                let lhs_lines = lhs_src.split('\n').collect::<Vec<&str>>();
                let rhs_lines = rhs_src.split('\n').collect::<Vec<&str>>();

                let (lhs_lines_with_novel, rhs_lines_with_novel) =
                    lines_with_novel(&summary.lhs_positions, &summary.rhs_positions);

                let matched_lines = all_matched_lines_filled(
                    &summary.lhs_positions,
                    &summary.rhs_positions,
                    &lhs_lines,
                    &rhs_lines,
                );

                // Convert alignment to serializable format (Option<u32>, Option<u32>)
                let aligned_lines: Vec<(Option<u32>, Option<u32>)> = matched_lines
                    .iter()
                    .map(|(lhs, rhs)| (lhs.map(|l| l.0), rhs.map(|l| l.0)))
                    .collect();

                let full_matched_lines = &matched_lines[..];
                let mut offset = 0;

                let mut chunks = Vec::with_capacity(hunks.len());
                for hunk in &hunks {
                    let mut lines = BTreeMap::new();

                    let aligned_lines = if let Some((start_i, end_i)) =
                        try_matched_lines_indexes_for_hunk(&full_matched_lines[offset..], hunk, 0)
                    {
                        let slice = &full_matched_lines[offset + start_i..offset + end_i];
                        offset += start_i;
                        slice
                    } else {
                        let (start_i, end_i) =
                            matched_lines_indexes_for_hunk(full_matched_lines, hunk, 0);
                        &full_matched_lines[start_i..end_i]
                    };

                    for (lhs_line_num, rhs_line_num) in aligned_lines {
                        if !lhs_lines_with_novel.contains(&lhs_line_num.unwrap_or(LineNumber(0)))
                            && !rhs_lines_with_novel
                                .contains(&rhs_line_num.unwrap_or(LineNumber(0)))
                        {
                            continue;
                        }

                        let line = lines
                            .entry((lhs_line_num.map(|l| l.0), rhs_line_num.map(|l| l.0)))
                            .or_insert_with(|| {
                                Line::new(lhs_line_num.map(|l| l.0), rhs_line_num.map(|l| l.0))
                            });

                        if let Some(line_num) = lhs_line_num {
                            add_changes_to_side(
                                line.lhs.as_mut().unwrap(),
                                *line_num,
                                &lhs_lines,
                                &summary.lhs_positions,
                            );
                        }
                        if let Some(line_num) = rhs_line_num {
                            add_changes_to_side(
                                line.rhs.as_mut().unwrap(),
                                *line_num,
                                &rhs_lines,
                                &summary.rhs_positions,
                            );
                        }
                    }

                    chunks.push(lines.into_values().collect());
                }

                File::with_sections(
                    &summary.file_format,
                    &summary.display_path,
                    aligned_lines,
                    chunks,
                    summary
                        .moves
                        .iter()
                        .map(|g| Move {
                            id: g.id,
                            edited: g.has_edits,
                            lhs: LineRange {
                                start: g.lhs_start.0,
                                end: g.lhs_end.0,
                            },
                            rhs: LineRange {
                                start: g.rhs_start.0,
                                end: g.rhs_end.0,
                            },
                        })
                        .collect(),
                )
            }
            (FileContent::Binary, FileContent::Binary) => {
                let status = if summary.has_byte_changes.is_some() {
                    Status::Changed
                } else {
                    Status::Unchanged
                };
                File::with_status(&FileFormat::Binary, &summary.display_path, status)
            }
            (_, FileContent::Binary) | (FileContent::Binary, _) => {
                File::with_status(&FileFormat::Binary, &summary.display_path, Status::Changed)
            }
        }
    }
}

impl Serialize for File<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        // Count fields: language, path, status are always present (3)
        // + aligned_lines if not empty (1)
        // + chunks if not empty (1)
        // + moves if not empty (1)
        let field_count = 3
            + (!self.aligned_lines.is_empty()) as usize
            + (!self.chunks.is_empty()) as usize
            + (!self.moves.is_empty()) as usize;

        let mut file = serializer.serialize_struct("File", field_count)?;

        if !self.aligned_lines.is_empty() {
            file.serialize_field("aligned_lines", &self.aligned_lines)?;
        }
        if !self.chunks.is_empty() {
            file.serialize_field("chunks", &self.chunks)?;
        }

        file.serialize_field("language", &format!("{}", self.language))?;
        if !self.moves.is_empty() {
            file.serialize_field("moves", &self.moves)?;
        }
        file.serialize_field("path", &self.path)?;
        file.serialize_field("status", &self.status)?;

        file.end()
    }
}

#[derive(Debug, Serialize)]
struct Line<'l> {
    #[serde(skip_serializing_if = "Option::is_none")]
    lhs: Option<Side<'l>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rhs: Option<Side<'l>>,
}

impl<'l> Line<'l> {
    fn new(lhs_number: Option<u32>, rhs_number: Option<u32>) -> Self {
        Line {
            lhs: lhs_number.map(Side::new),
            rhs: rhs_number.map(Side::new),
        }
    }
}

#[derive(Debug, Serialize)]
struct Side<'s> {
    line_number: u32,
    changes: Vec<Change<'s>>,
}

impl<'s> Side<'s> {
    fn new(line_number: u32) -> Self {
        Side {
            line_number,
            changes: Vec::new(),
        }
    }
}

#[derive(Debug, Serialize)]
struct Change<'c> {
    start: u32,
    end: u32,
    content: &'c str,
    highlight: Highlight,
    #[serde(skip_serializing_if = "Option::is_none")]
    move_id: Option<u32>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
// TODO: use syntax::TokenKind and syntax::AtomKind instead of this merged enum,
// blocked by https://github.com/serde-rs/serde/issues/1402
enum Highlight {
    Delimiter,
    Normal,
    String,
    Type,
    Comment,
    Keyword,
    TreeSitterError,
}

impl Highlight {
    fn from_match(kind: &syntax::MatchKind) -> Self {
        use syntax::{AtomKind, MatchKind, TokenKind};

        let highlight = match kind {
            MatchKind::Ignored { highlight, .. } => highlight,
            MatchKind::UnchangedToken { highlight, .. } => highlight,
            MatchKind::Novel { highlight, .. } => highlight,
            MatchKind::NovelWord { highlight, .. } => highlight,
            MatchKind::UnchangedPartOfNovelItem { highlight, .. } => highlight,
            MatchKind::Moved { highlight, .. } => highlight,
        };

        match highlight {
            TokenKind::Delimiter => Self::Delimiter,
            TokenKind::Atom(atom) => match atom {
                AtomKind::String(StringKind::StringLiteral) => Self::String,
                AtomKind::String(StringKind::Text) => Self::Normal,
                AtomKind::Keyword => Self::Keyword,
                AtomKind::Comment => Self::Comment,
                AtomKind::Type => Self::Type,
                AtomKind::Normal => Self::Normal,
                AtomKind::CanIgnore => Self::Normal,
                AtomKind::TreeSitterError => Self::TreeSitterError,
            },
        }
    }
}

pub(crate) fn print_directory(diffs: Vec<DiffResult>, print_unchanged: bool) {
    let files = diffs
        .iter()
        .map(File::from)
        .filter(|f| print_unchanged || f.status != Status::Unchanged)
        .collect::<Vec<File>>();
    println!(
        "{}",
        serde_json::to_string(&files).expect("failed to serialize files")
    );
}

pub(crate) fn print(diff: &DiffResult) {
    let file = File::from(diff);
    println!(
        "{}",
        serde_json::to_string(&file).expect("failed to serialize file")
    )
}

fn add_changes_to_side<'s>(
    side: &mut Side<'s>,
    line_num: LineNumber,
    src_lines: &[&'s str],
    all_matches: &[MatchedPos],
) {
    let src_line = src_lines[line_num.0 as usize];

    let matches = matches_for_line(all_matches, line_num);
    for m in matches {
        side.changes.push(Change {
            start: m.pos.start_col,
            end: m.pos.end_col,
            content: &src_line[(m.pos.start_col as usize)..(m.pos.end_col as usize)],
            highlight: Highlight::from_match(&m.kind),
            move_id: match m.kind {
                syntax::MatchKind::Moved { move_id, .. } => Some(move_id),
                _ => None,
            },
        })
    }
}

fn matches_for_line(matches: &[MatchedPos], line_num: LineNumber) -> Vec<&MatchedPos> {
    matches
        .iter()
        .filter(|m| m.pos.line == line_num)
        .filter(|m| m.kind.is_novel())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use serde_json::Value;

    use super::*;
    use crate::options::{DiffOptions, DisplayOptions, FileArgument};

    const MOVED_RS: &str = "fn moved_function(values: &[i64]) -> i64 {
    let mut total = 0;
    for value in values {
        total += value * 2 + 1;
    }
    total
}
";

    const UNCHANGED_RS: &str = "fn first_unchanged(name: &str, count: usize) -> String {
    let mut parts = Vec::new();
    for index in 0..count {
        parts.push(format!(\"{}-{}\", name, index));
    }
    let joined = parts.join(\",\");
    joined.to_uppercase()
}
";

    fn diff_json(lhs: &str, rhs: &str) -> Value {
        let path = FileArgument::from_path_argument(OsStr::new("foo.rs"));
        let diff = crate::diff_file_content(
            "foo.rs",
            None,
            &path,
            &path,
            lhs,
            rhs,
            &DisplayOptions::default(),
            &DiffOptions::default(),
            &[],
        );
        serde_json::to_value(File::from(&diff)).unwrap()
    }

    fn changes(file: &Value) -> Vec<&Value> {
        file["chunks"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|chunk| chunk.as_array().unwrap())
            .flat_map(|line| [&line["lhs"], &line["rhs"]])
            .filter_map(|side| side["changes"].as_array())
            .flatten()
            .collect()
    }

    #[test]
    fn test_pure_move() {
        let lhs = format!("{MOVED_RS}\n{UNCHANGED_RS}");
        let rhs = format!("{UNCHANGED_RS}\n{MOVED_RS}");
        let file = diff_json(&lhs, &rhs);

        assert_eq!(
            file["moves"],
            serde_json::json!([{
                "id": 1,
                "edited": false,
                "lhs": {"start": 0, "end": 6},
                "rhs": {"start": 9, "end": 15},
            }])
        );
        let changes = changes(&file);
        assert!(!changes.is_empty());
        assert!(changes.iter().all(|c| c["move_id"] == 1), "{file}");
    }

    #[test]
    fn test_edited_move() {
        let edited = MOVED_RS.replace("value * 2 + 1", "value * 3 + 1");
        let lhs = format!("{MOVED_RS}\n{UNCHANGED_RS}");
        let rhs = format!("{UNCHANGED_RS}\n{edited}");
        let file = diff_json(&lhs, &rhs);

        assert_eq!(
            file["moves"],
            serde_json::json!([{
                "id": 1,
                "edited": true,
                "lhs": {"start": 0, "end": 6},
                "rhs": {"start": 9, "end": 15},
            }])
        );

        let side_changes = |side: &str| -> Vec<&serde_json::Value> {
            file["chunks"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|chunk| chunk.as_array().unwrap())
                .filter_map(|line| line[side]["changes"].as_array())
                .flatten()
                .collect()
        };
        let lhs_changes = side_changes("lhs");
        let rhs_changes = side_changes("rhs");
        assert!(lhs_changes.iter().any(|c| c["move_id"] == 1), "{file}");
        assert!(rhs_changes.iter().any(|c| c["move_id"] == 1), "{file}");
        assert!(
            lhs_changes
                .iter()
                .any(|c| c.get("move_id").is_none() && c["content"] == "2"),
            "{file}"
        );
        assert!(
            rhs_changes
                .iter()
                .any(|c| c.get("move_id").is_none() && c["content"] == "3"),
            "{file}"
        );
    }

    #[test]
    fn test_no_moves_omits_moves() {
        let rhs = MOVED_RS.replace("value * 2 + 1", "value * 3 + 1");
        let file = diff_json(MOVED_RS, &rhs);

        assert!(file.get("moves").is_none(), "{file}");
        assert!(changes(&file).iter().all(|c| c.get("move_id").is_none()));
    }

    #[test]
    fn test_multiple_moves_and_out_of_order_hunk_fallback() {
        let second = "fn second_helper(flag: bool) -> &'static str {\n    if flag {\n        \"on\"\n    } else {\n        \"off\"\n    }\n}\n";
        let anchor_b = "fn anchor_b(x: i32) -> i32 {\n    let doubled = x * 2;\n    println!(\"{}\", doubled);\n    doubled + 5\n}\n";
        // Extra blank line before `second` on LHS aligns RHS's `MOVED_RS` start
        // one row earlier than LHS's `second` start, so LHS Hunk A advances
        // `matched_lines_offset` past RHS Hunk B's start and exercises the
        // out-of-order fallback in `File::from`.
        let lhs = format!("{MOVED_RS}\n{UNCHANGED_RS}\n\n{second}\n{anchor_b}");
        let rhs = format!("{UNCHANGED_RS}\n{MOVED_RS}\n{anchor_b}\n{second}");

        let path = crate::options::FileArgument::NamedPath("test.rs".into());
        let summary = crate::diff_file_content(
            "test.rs",
            None,
            &path,
            &path,
            &lhs,
            &rhs,
            &crate::options::DisplayOptions::default(),
            &crate::options::DiffOptions::default(),
            &[],
        );

        // Self-verify that at least one hunk genuinely triggers the
        // `try_matched_lines_indexes_for_hunk(...) == None` fallback path.
        let opposite_to_lhs = opposite_positions(&summary.lhs_positions);
        let opposite_to_rhs = opposite_positions(&summary.rhs_positions);
        let raw_hunks = matched_pos_to_hunks(&summary.lhs_positions, &summary.rhs_positions);
        let hunks = merge_adjacent(
            &raw_hunks,
            &opposite_to_lhs,
            &opposite_to_rhs,
            lhs.max_line(),
            rhs.max_line(),
            0,
        );
        let lhs_lines: Vec<_> = crate::lines::split_on_newlines(&lhs).collect();
        let rhs_lines: Vec<_> = crate::lines::split_on_newlines(&rhs).collect();
        let full_matched = all_matched_lines_filled(
            &summary.lhs_positions,
            &summary.rhs_positions,
            &lhs_lines,
            &rhs_lines,
        );
        let mut offset = 0;
        let mut fallback_idx = None;
        for (idx, hunk) in hunks.iter().enumerate() {
            if let Some((start_i, _)) =
                try_matched_lines_indexes_for_hunk(&full_matched[offset..], hunk, 0)
            {
                offset += start_i;
            } else {
                fallback_idx = Some(idx);
            }
        }
        let fallback_idx = fallback_idx
            .expect("expected fixture to trigger out-of-order hunk fallback in json::File::from");

        let file = serde_json::to_value(File::from(&summary)).unwrap();
        assert_eq!(
            file["moves"],
            serde_json::json!([
                {"id": 1, "edited": false, "lhs": {"start": 0, "end": 6}, "rhs": {"start": 9, "end": 15}},
                {"id": 2, "edited": false, "lhs": {"start": 18, "end": 24}, "rhs": {"start": 23, "end": 29}},
            ]),
            "{file}"
        );
        let chunks = file["chunks"].as_array().unwrap();
        assert_eq!(chunks.len(), hunks.len(), "{file}");
        assert!(chunks.iter().all(|c| !c.as_array().unwrap().is_empty()));

        // Verify the fallback chunk itself starts at pre-offset RHS line 9 and
        // contains the moved RHS `moved_function` tokens (not a truncated or wrong slice).
        let fallback_chunk = chunks[fallback_idx].as_array().unwrap();
        assert_eq!(fallback_chunk.len(), 7, "{file}");
        assert_eq!(fallback_chunk[0]["rhs"]["line_number"], 9, "{file}");
        assert_eq!(
            fallback_chunk.last().unwrap()["rhs"]["line_number"],
            15,
            "{file}"
        );
        assert!(
            fallback_chunk[0]["rhs"]["changes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["move_id"] == 1 && c["content"] == "moved_function"),
            "{file}"
        );

        let rhs_changes: Vec<&serde_json::Value> = chunks
            .iter()
            .flat_map(|c| c.as_array().unwrap())
            .filter_map(|line| line["rhs"]["changes"].as_array())
            .flatten()
            .collect();
        assert!(
            rhs_changes
                .iter()
                .any(|c| c["move_id"] == 1 && c["content"] == "moved_function"),
            "{file}"
        );
        assert!(
            rhs_changes
                .iter()
                .any(|c| c["move_id"] == 2 && c["content"] == "second_helper"),
            "{file}"
        );
    }
}
