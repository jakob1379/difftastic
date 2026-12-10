//! Side-by-side (two column) display of diffs.

use std::cmp::{max, min};
use std::io::{self, Write};

use line_numbers::{LineNumber, SingleLineSpan};
use owo_colors::{OwoColorize, Style};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::constants::Side;
use crate::diff::moves::{MoveGroup, MoveId};
use crate::display::context::all_matched_lines_filled;
use crate::display::hunks::{matched_lines_indexes_for_hunk, Hunk};
use crate::display::style::{
    self, apply_colors, apply_line_number_style, color_positions, novel_style, replace_tabs,
    split_and_apply, width_respecting_tabs, BackgroundColor, LineNumberStyle,
};
use crate::hash::{DftHashMap, DftHashSet};
use crate::lines::{format_line_num, format_line_num_padded, split_on_newlines};
use crate::options::{DisplayMode, DisplayOptions};
use crate::parse::syntax::{zip_pad_shorter, MatchedPos};
use crate::summary::FileFormat;

/// The space shown between LHS and RHS columns.
const SPACER: &str = "  ";

fn format_missing_line_num(
    prev_num: LineNumber,
    source_dims: &SourceDimensions,
    side: Side,
    is_continuation: bool,
    use_color: bool,
) -> String {
    let column_width = match side {
        Side::Left => source_dims.lhs_line_nums_width,
        Side::Right => source_dims.rhs_line_nums_width,
    };

    let after_end = match side {
        Side::Left => prev_num >= source_dims.lhs_max_line_in_file,
        Side::Right => prev_num >= source_dims.rhs_max_line_in_file,
    };

    let mut style = Style::new();
    if use_color {
        style = style.dimmed();
    }

    let c = if is_continuation {
        // Always show dots when this line is too long so we had to
        // split it over several lines when displaying.
        "."
    } else if after_end {
        // The file on this side has fewer lines, and we've already
        // shown the last ones.
        " "
    } else {
        // There are more lines in this file.
        "."
    };

    let num_digits = prev_num.display().len();
    format!(
        "{:>width$} ",
        c.repeat(num_digits),
        width = column_width - 1
    )
    .style(style)
    .to_string()
}

/// Display `src` in a single column (e.g. a file removal or addition).
fn display_single_column(
    display_path: &str,
    old_path: Option<&String>,
    file_format: &FileFormat,
    src_lines: &[String],
    side: Side,
    display_options: &DisplayOptions,
) -> Vec<String> {
    let column_width = format_line_num((src_lines.len() as u32).into()).len();

    let mut formatted_lines = Vec::with_capacity(src_lines.len());

    let mut header_line = String::new();
    header_line.push_str(&style::header(
        display_path,
        old_path,
        1,
        1,
        file_format,
        display_options,
    ));
    header_line.push('\n');
    formatted_lines.push(header_line);

    let mut style = Style::new();
    if display_options.use_color {
        style = novel_style(Style::new(), side, display_options.background_color);
    }

    for (i, line) in src_lines.iter().enumerate() {
        let mut formatted_line = String::with_capacity(line.len());
        formatted_line.push_str(
            &format_line_num_padded((i as u32).into(), column_width)
                .style(style)
                .to_string(),
        );
        formatted_line.push_str(line);
        formatted_lines.push(formatted_line);
    }

    formatted_lines
}

fn display_line_nums(
    lhs_line_num: Option<LineNumber>,
    rhs_line_num: Option<LineNumber>,
    source_dims: &SourceDimensions,
    display_options: &DisplayOptions,
    lhs_style: LineNumberStyle,
    rhs_style: LineNumberStyle,
    prev_lhs_line_num: Option<LineNumber>,
    prev_rhs_line_num: Option<LineNumber>,
) -> (String, String) {
    let display_lhs_line_num: String = match lhs_line_num {
        Some(line_num) => {
            let s = format_line_num_padded(line_num, source_dims.lhs_line_nums_width);
            apply_line_number_style(&s, lhs_style, Side::Left, display_options)
        }
        None => format_missing_line_num(
            prev_lhs_line_num.unwrap_or_else(|| 1.into()),
            source_dims,
            Side::Left,
            false,
            display_options.use_color,
        ),
    };
    let display_rhs_line_num: String = match rhs_line_num {
        Some(line_num) => {
            let s = format_line_num_padded(line_num, source_dims.rhs_line_nums_width);
            apply_line_number_style(&s, rhs_style, Side::Right, display_options)
        }
        None => format_missing_line_num(
            prev_rhs_line_num.unwrap_or_else(|| 1.into()),
            source_dims,
            Side::Right,
            false,
            display_options.use_color,
        ),
    };

    (display_lhs_line_num, display_rhs_line_num)
}

// Sizes used when displaying a hunk.
#[derive(Debug)]
struct SourceDimensions {
    /// The number of characters used to display LHS source lines. Any
    /// line that exceeds this length will be wrapped.
    lhs_content_display_width: usize,
    /// The number of characters used to display RHS source lines. Any
    /// line that exceeds this length will be wrapped.
    rhs_content_display_width: usize,
    /// The number of characters required to display line numbers on
    /// the LHS.
    lhs_line_nums_width: usize,
    /// The number of characters required to display line numbers on
    /// the RHS.
    rhs_line_nums_width: usize,
    lhs_max_line_in_file: LineNumber,
    rhs_max_line_in_file: LineNumber,
}

impl SourceDimensions {
    fn new(
        terminal_width: usize,
        lhs_max_line_visible: LineNumber,
        rhs_max_line_visible: LineNumber,
        lhs_max_line_in_file: LineNumber,
        rhs_max_line_in_file: LineNumber,
        lhs_content_max_width: usize,
        rhs_content_max_width: usize,
    ) -> Self {
        let lhs_line_nums_width = format_line_num(lhs_max_line_visible).len();
        let rhs_line_nums_width = format_line_num(rhs_max_line_visible).len();

        let content_max_width = max(lhs_content_max_width, rhs_content_max_width);

        // If the file lines are extremely short, treat them as if
        // they have a line of 25 characters.
        let content_max_width = max(content_max_width, 25);

        // If the terminal is very wide, we don't want to use the full
        // 50% for the LHS column, we end up with too much space
        // between LHS and RHS.
        //
        // Instead, cap the display width based on the maximum length
        // of visible lines within the file.
        //
        // This naively assumes that byte length is the same as
        // display length, which is generally OK because byte length
        // will tend to be larger than the display length. Tab
        // characters are an exception, where display width exceeds
        // byte length, so we account for tab expansion explicitly.
        let width_without_truncation = lhs_line_nums_width
            + content_max_width
            + SPACER.len()
            + rhs_line_nums_width
            + content_max_width;
        let display_width = min(terminal_width, width_without_truncation);

        assert!(
            display_width > SPACER.len(),
            "Terminal total width should not overflow"
        );
        let lhs_total_width = (display_width - SPACER.len()) / 2;

        let lhs_content_width = if lhs_line_nums_width < lhs_total_width {
            lhs_total_width - lhs_line_nums_width
        } else {
            // The terminal is so narrow that even the column numbers
            // display doesn't fit. Ensure we show a non-zero number
            // of content columns anyway.
            1
        };

        let rhs_content_width = max(
            1,
            display_width as isize
                - lhs_total_width as isize
                - SPACER.len() as isize
                - rhs_line_nums_width as isize,
        ) as usize;

        // We want the content width to be the same on both
        // sides. This ensures that line wrapping splits lines at the
        // same point on both sides.
        let content_width = min(lhs_content_width, rhs_content_width);

        Self {
            lhs_content_display_width: content_width,
            rhs_content_display_width: content_width,
            lhs_line_nums_width,
            rhs_line_nums_width,
            lhs_max_line_in_file,
            rhs_max_line_in_file,
        }
    }
}

pub(crate) fn lines_with_novel(
    lhs_mps: &[MatchedPos],
    rhs_mps: &[MatchedPos],
) -> (DftHashSet<LineNumber>, DftHashSet<LineNumber>) {
    let lhs_lines_with_novel: DftHashSet<LineNumber> = lhs_mps
        .iter()
        .filter(|mp| mp.kind.is_novel())
        .map(|mp| mp.pos.line)
        .collect();
    let rhs_lines_with_novel: DftHashSet<LineNumber> = rhs_mps
        .iter()
        .filter(|mp| mp.kind.is_novel())
        .map(|mp| mp.pos.line)
        .collect();

    (lhs_lines_with_novel, rhs_lines_with_novel)
}

/// Calculate positions of highlights on both sides. This includes
/// both syntax highlighting and added/removed content highlighting.
fn highlight_positions(
    background: BackgroundColor,
    syntax_highlight: bool,
    file_format: &FileFormat,
    lhs_mps: &[MatchedPos],
    rhs_mps: &[MatchedPos],
) -> (
    DftHashMap<LineNumber, Vec<(SingleLineSpan, Style)>>,
    DftHashMap<LineNumber, Vec<(SingleLineSpan, Style)>>,
) {
    let lhs_positions = color_positions(
        Side::Left,
        background,
        syntax_highlight,
        file_format,
        lhs_mps,
    );
    let mut lhs_styles: DftHashMap<LineNumber, Vec<(SingleLineSpan, Style)>> =
        DftHashMap::default();
    for (span, style) in lhs_positions {
        let styles = lhs_styles.entry(span.line).or_insert_with(Vec::new);
        styles.push((span, style));
    }

    let rhs_positions = color_positions(
        Side::Right,
        background,
        syntax_highlight,
        file_format,
        rhs_mps,
    );
    let mut rhs_styles: DftHashMap<LineNumber, Vec<(SingleLineSpan, Style)>> =
        DftHashMap::default();
    for (span, style) in rhs_positions {
        let styles = rhs_styles.entry(span.line).or_insert_with(Vec::new);
        styles.push((span, style));
    }

    (lhs_styles, rhs_styles)
}

fn highlight_as_novel(
    line_num: Option<LineNumber>,
    lines: &[&str],
    opposite_line_num: Option<LineNumber>,
    lines_with_novel: &DftHashSet<LineNumber>,
) -> bool {
    if let Some(line_num) = line_num {
        // If this line contains any novel tokens, highlight it.
        if lines_with_novel.contains(&line_num) {
            return true;
        }

        let line_content = lines.get(line_num.as_usize()).map(|s| str::trim(s));
        // If this is a blank line without a corresponding line on the
        // other side, highlight it too. This helps highlight novel
        // blank lines.
        if line_content == Some("") && opposite_line_num.is_none() {
            return true;
        }
    }

    false
}

/// Find the longest line in `lhs_src` and `rhs_src` that will be
/// displayed. Return the length of that line for both LHS and RHS.
fn visible_content_max_display_width(
    lhs_src: &str,
    rhs_src: &str,
    hunks: &[Hunk],
    num_context_lines: u32,
    tab_width: usize,
) -> (usize, usize) {
    let mut lhs_displayed_lines: DftHashSet<usize> = DftHashSet::default();
    let mut rhs_displayed_lines: DftHashSet<usize> = DftHashSet::default();

    for hunk in hunks {
        let mut min_lhs_line: Option<LineNumber> = None;
        let mut max_lhs_line: Option<LineNumber> = None;
        let mut min_rhs_line: Option<LineNumber> = None;
        let mut max_rhs_line: Option<LineNumber> = None;

        // Collect the earliest and latest line numbers in this hunk,
        // on both sides.
        for (lhs_line, rhs_line) in &hunk.lines {
            if let Some(lhs_line) = lhs_line {
                if let Some(current_min) = min_lhs_line {
                    min_lhs_line = Some(min(current_min, *lhs_line));
                } else {
                    min_lhs_line = Some(*lhs_line);
                }

                if let Some(current_max) = max_lhs_line {
                    max_lhs_line = Some(max(current_max, *lhs_line));
                } else {
                    max_lhs_line = Some(*lhs_line);
                }
            }

            if let Some(rhs_line) = rhs_line {
                if let Some(current_min) = min_rhs_line {
                    min_rhs_line = Some(min(current_min, *rhs_line));
                } else {
                    min_rhs_line = Some(*rhs_line);
                }

                if let Some(current_max) = max_rhs_line {
                    max_rhs_line = Some(max(current_max, *rhs_line));
                } else {
                    max_rhs_line = Some(*rhs_line);
                }
            }
        }

        // We will display all the lines in this hunk, plus the lines within the context.
        if let (Some(min_lhs_line), Some(max_lhs_line)) = (min_lhs_line, max_lhs_line) {
            let min_lhs_plus_padding =
                max(0, min_lhs_line.0 as isize - num_context_lines as isize) as usize;
            let max_lhs_plus_padding = max_lhs_line.0 as usize + num_context_lines as usize;
            for lhs_line_num in min_lhs_plus_padding..=max_lhs_plus_padding {
                lhs_displayed_lines.insert(lhs_line_num);
            }
        }

        if let (Some(min_rhs_line), Some(max_rhs_line)) = (min_rhs_line, max_rhs_line) {
            let min_rhs_plus_padding =
                max(0, min_rhs_line.0 as isize - num_context_lines as isize) as usize;
            let max_rhs_plus_padding = max_rhs_line.0 as usize + num_context_lines as usize;
            for rhs_line_num in min_rhs_plus_padding..=max_rhs_plus_padding {
                rhs_displayed_lines.insert(rhs_line_num);
            }
        }
    }

    let mut lhs_content_max_width: usize = 0;
    let mut rhs_content_max_width: usize = 0;

    for (lhs_i, lhs_line) in lhs_src.lines().enumerate() {
        if lhs_displayed_lines.contains(&lhs_i) {
            lhs_content_max_width = max(
                lhs_content_max_width,
                width_respecting_tabs(lhs_line, tab_width),
            );
        }
    }
    for (rhs_i, rhs_line) in rhs_src.lines().enumerate() {
        if rhs_displayed_lines.contains(&rhs_i) {
            rhs_content_max_width = max(
                rhs_content_max_width,
                width_respecting_tabs(rhs_line, tab_width),
            );
        }
    }

    (lhs_content_max_width, rhs_content_max_width)
}

pub(crate) fn print(
    hunks: &[Hunk],
    display_options: &DisplayOptions,
    display_path: &str,
    old_path: Option<&String>,
    file_format: &FileFormat,
    lhs_src: &str,
    rhs_src: &str,
    lhs_mps: &[MatchedPos],
    rhs_mps: &[MatchedPos],
    moves: &[MoveGroup],
) {
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    if let Err(err) = render_to(
        &mut handle,
        hunks,
        display_options,
        display_path,
        old_path,
        file_format,
        lhs_src,
        rhs_src,
        lhs_mps,
        rhs_mps,
        moves,
    ) {
        if err.kind() != io::ErrorKind::BrokenPipe {
            panic!("failed to write to stdout: {}", err);
        }
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn render(
    hunks: &[Hunk],
    display_options: &DisplayOptions,
    display_path: &str,
    old_path: Option<&String>,
    file_format: &FileFormat,
    lhs_src: &str,
    rhs_src: &str,
    lhs_mps: &[MatchedPos],
    rhs_mps: &[MatchedPos],
    moves: &[MoveGroup],
) -> String {
    let mut buf = Vec::new();
    render_to(
        &mut buf,
        hunks,
        display_options,
        display_path,
        old_path,
        file_format,
        lhs_src,
        rhs_src,
        lhs_mps,
        rhs_mps,
        moves,
    )
    .unwrap();
    String::from_utf8(buf).unwrap()
}

#[allow(clippy::too_many_arguments)]
fn render_to<W: Write>(
    out: &mut W,
    hunks: &[Hunk],
    display_options: &DisplayOptions,
    display_path: &str,
    old_path: Option<&String>,
    file_format: &FileFormat,
    lhs_src: &str,
    rhs_src: &str,
    lhs_mps: &[MatchedPos],
    rhs_mps: &[MatchedPos],
    moves: &[MoveGroup],
) -> io::Result<()> {
    let (lhs_content_max_width, rhs_content_max_width) = visible_content_max_display_width(
        lhs_src,
        rhs_src,
        hunks,
        display_options.num_context_lines,
        display_options.tab_width,
    );
    let banner_max_width = |side: Side| {
        moves
            .iter()
            .map(|g| style::format_move_banner(side, g).width())
            .max()
            .unwrap_or(0)
    };
    let lhs_content_max_width = max(lhs_content_max_width, banner_max_width(Side::Left));
    let rhs_content_max_width = max(rhs_content_max_width, banner_max_width(Side::Right));

    let (lhs_colored_lines, rhs_colored_lines) = if display_options.use_color {
        (
            apply_colors(
                lhs_src,
                Side::Left,
                display_options.syntax_highlight,
                file_format,
                display_options.background_color,
                lhs_mps,
            ),
            apply_colors(
                rhs_src,
                Side::Right,
                display_options.syntax_highlight,
                file_format,
                display_options.background_color,
                rhs_mps,
            ),
        )
    } else {
        (
            split_on_newlines(lhs_src)
                .map(|s| format!("{}\n", s))
                .collect(),
            split_on_newlines(rhs_src)
                .map(|s| format!("{}\n", s))
                .collect(),
        )
    };

    // Style positions are relative to the source code offsets. Now
    // that we've applied styling, we can replace tabs.
    let lhs_colored_lines: Vec<_> = lhs_colored_lines
        .iter()
        .map(|l| replace_tabs(l, display_options.tab_width))
        .collect();
    let rhs_colored_lines: Vec<_> = rhs_colored_lines
        .iter()
        .map(|l| replace_tabs(l, display_options.tab_width))
        .collect();

    if lhs_src.is_empty()
        && !matches!(
            display_options.display_mode,
            DisplayMode::SideBySideShowBoth
        )
    {
        for line in display_single_column(
            display_path,
            old_path,
            file_format,
            &rhs_colored_lines,
            Side::Right,
            display_options,
        ) {
            write!(out, "{}", line)?;
        }
        writeln!(out)?;
        return Ok(());
    }
    if rhs_src.is_empty()
        && !matches!(
            display_options.display_mode,
            DisplayMode::SideBySideShowBoth
        )
    {
        for line in display_single_column(
            display_path,
            old_path,
            file_format,
            &lhs_colored_lines,
            Side::Left,
            display_options,
        ) {
            write!(out, "{}", line)?;
        }
        writeln!(out)?;
        return Ok(());
    }

    // TODO: this is largely duplicating the `apply_colors` logic.
    let (lhs_highlights, rhs_highlights) = if display_options.use_color {
        highlight_positions(
            display_options.background_color,
            display_options.syntax_highlight,
            file_format,
            lhs_mps,
            rhs_mps,
        )
    } else {
        (DftHashMap::default(), DftHashMap::default())
    };

    let (lhs_lines_with_novel, rhs_lines_with_novel) = lines_with_novel(lhs_mps, rhs_mps);
    let lhs_line_styles = style::line_number_styles(lhs_mps);
    let rhs_line_styles = style::line_number_styles(rhs_mps);
    let mut announced_lhs: DftHashSet<MoveId> = DftHashSet::default();
    let mut announced_rhs: DftHashSet<MoveId> = DftHashSet::default();

    let mut prev_lhs_line_num = None;
    let mut prev_rhs_line_num = None;

    let mut lhs_lines = split_on_newlines(lhs_src).collect::<Vec<_>>();
    let mut rhs_lines = split_on_newlines(rhs_src).collect::<Vec<_>>();

    if lhs_lines.last() == Some(&"") && lhs_lines.len() > 1 {
        lhs_lines.pop();
    }
    if rhs_lines.last() == Some(&"") && rhs_lines.len() > 1 {
        rhs_lines.pop();
    }

    let matched_lines = all_matched_lines_filled(lhs_mps, rhs_mps, &lhs_lines, &rhs_lines);
    let full_matched_lines = &matched_lines[..];
    let matched_lines_index =
        MatchedLinesIndex::new(full_matched_lines, lhs_lines.len(), rhs_lines.len());
    let mut matched_lines_offset = 0;

    let mut lhs_max_visible_line = 1.into();
    let mut rhs_max_visible_line = 1.into();
    let num_ctx = display_options.num_context_lines as usize;

    for hunk in hunks {
        let (start_i, end_i) = matched_lines_index
            .hunk_bounds(hunk, num_ctx)
            .unwrap_or_else(|| matched_lines_indexes_for_hunk(full_matched_lines, hunk, num_ctx));
        let (hunk_lhs_max, hunk_rhs_max) = matched_lines_index.last_lines_in_range(start_i, end_i);
        if let Some(lhs_line_num) = hunk_lhs_max {
            lhs_max_visible_line = max(lhs_max_visible_line, lhs_line_num);
        }
        if let Some(rhs_line_num) = hunk_rhs_max {
            rhs_max_visible_line = max(rhs_max_visible_line, rhs_line_num);
        }
    }

    let lhs_max_line_in_file = LineNumber(lhs_lines.len().saturating_sub(1) as u32);
    let rhs_max_line_in_file = LineNumber(rhs_lines.len().saturating_sub(1) as u32);

    lhs_max_visible_line = LineNumber(min(
        lhs_max_visible_line.0 + display_options.num_context_lines,
        lhs_max_line_in_file.0,
    ));
    rhs_max_visible_line = LineNumber(min(
        rhs_max_visible_line.0 + display_options.num_context_lines,
        rhs_max_line_in_file.0,
    ));

    let source_dims = SourceDimensions::new(
        display_options.terminal_width,
        lhs_max_visible_line,
        rhs_max_visible_line,
        lhs_max_line_in_file,
        rhs_max_line_in_file,
        lhs_content_max_width,
        rhs_content_max_width,
    );

    for (i, hunk) in hunks.iter().enumerate() {
        writeln!(
            out,
            "{}",
            style::header(
                display_path,
                old_path,
                i + 1,
                hunks.len(),
                file_format,
                display_options
            )
        )?;

        // Resolve hunk bounds in O(|hunk|) via `matched_lines_index`, clamping
        // `start_i` to `matched_lines_offset` when hunks advance monotonically
        // and falling back to full-slice bounds when hunks are out of order
        // (e.g. due to moved code).
        let aligned_lines =
            if let Some((raw_start, raw_end)) = matched_lines_index.hunk_raw_bounds(hunk) {
                let end_i = min(
                    (raw_end + 1).saturating_add(num_ctx),
                    full_matched_lines.len(),
                );
                if raw_start >= matched_lines_offset {
                    let start_i = max(raw_start.saturating_sub(num_ctx), matched_lines_offset);
                    matched_lines_offset = start_i;
                    &full_matched_lines[start_i..end_i]
                } else {
                    let start_i = raw_start.saturating_sub(num_ctx);
                    &full_matched_lines[start_i..end_i]
                }
            } else {
                let (start_i, end_i) =
                    matched_lines_indexes_for_hunk(full_matched_lines, hunk, num_ctx);
                &full_matched_lines[start_i..end_i]
            };

        let no_lhs_changes = hunk.novel_lhs.is_empty();
        let no_rhs_changes = hunk.novel_rhs.is_empty();
        let same_lines = aligned_lines.iter().all(|(l, r)| l == r);

        for (lhs_line_num, rhs_line_num) in aligned_lines {
            let lhs_line_novel = highlight_as_novel(
                *lhs_line_num,
                &lhs_lines,
                *rhs_line_num,
                &lhs_lines_with_novel,
            );
            let rhs_line_novel = highlight_as_novel(
                *rhs_line_num,
                &rhs_lines,
                *lhs_line_num,
                &rhs_lines_with_novel,
            );
            let lhs_num_style = line_num_style(
                *lhs_line_num,
                lhs_line_novel,
                &lhs_line_styles,
                moves,
                Side::Left,
            );
            let rhs_num_style = line_num_style(
                *rhs_line_num,
                rhs_line_novel,
                &rhs_line_styles,
                moves,
                Side::Right,
            );

            let (display_lhs_line_num, display_rhs_line_num) = display_line_nums(
                *lhs_line_num,
                *rhs_line_num,
                &source_dims,
                display_options,
                lhs_num_style,
                rhs_num_style,
                prev_lhs_line_num,
                prev_rhs_line_num,
            );

            let show_both = matches!(
                display_options.display_mode,
                DisplayMode::SideBySideShowBoth
            );
            if no_lhs_changes && !show_both {
                match rhs_line_num {
                    Some(rhs_line_num) => {
                        let banners =
                            new_move_banners(*rhs_line_num, moves, Side::Right, &mut announced_rhs);
                        let gutter_width = if same_lines {
                            source_dims.rhs_line_nums_width
                        } else {
                            source_dims.lhs_line_nums_width + source_dims.rhs_line_nums_width
                        };
                        write_single_column_banners(out, &banners, gutter_width, display_options)?;
                        let rhs_line = &rhs_colored_lines[rhs_line_num.as_usize()];
                        if same_lines {
                            write!(out, "{}{}", display_rhs_line_num, rhs_line)?;
                        } else {
                            write!(
                                out,
                                "{}{}{}",
                                display_lhs_line_num, display_rhs_line_num, rhs_line
                            )?;
                        }
                    }
                    None => {
                        // We didn't have any changed RHS lines in the
                        // hunk, but we had some contextual lines that
                        // only occurred on the LHS (e.g. extra newlines).
                        writeln!(out, "{}{}", display_lhs_line_num, display_rhs_line_num)?;
                    }
                }
            } else if no_rhs_changes && !show_both {
                match lhs_line_num {
                    Some(lhs_line_num) => {
                        let banners =
                            new_move_banners(*lhs_line_num, moves, Side::Left, &mut announced_lhs);
                        let gutter_width = if same_lines {
                            source_dims.lhs_line_nums_width
                        } else {
                            source_dims.lhs_line_nums_width + source_dims.rhs_line_nums_width
                        };
                        write_single_column_banners(out, &banners, gutter_width, display_options)?;
                        let lhs_line = &lhs_colored_lines[lhs_line_num.as_usize()];
                        if same_lines {
                            write!(out, "{}{}", display_lhs_line_num, lhs_line)?;
                        } else {
                            write!(
                                out,
                                "{}{}{}",
                                display_lhs_line_num, display_rhs_line_num, lhs_line
                            )?;
                        }
                    }
                    None => {
                        writeln!(out, "{}{}", display_lhs_line_num, display_rhs_line_num)?;
                    }
                }
            } else {
                let lhs_banners = lhs_line_num
                    .map(|l| new_move_banners(l, moves, Side::Left, &mut announced_lhs))
                    .unwrap_or_default();
                let rhs_banners = rhs_line_num
                    .map(|l| new_move_banners(l, moves, Side::Right, &mut announced_rhs))
                    .unwrap_or_default();
                write_two_column_banners(
                    out,
                    &lhs_banners,
                    &rhs_banners,
                    &source_dims,
                    display_options,
                )?;

                let lhs_line = match lhs_line_num {
                    Some(lhs_line_num) => split_and_apply(
                        lhs_lines[lhs_line_num.as_usize()],
                        source_dims.lhs_content_display_width,
                        display_options.tab_width,
                        lhs_highlights.get(lhs_line_num).unwrap_or(&vec![]),
                        Side::Left,
                    ),
                    None => vec![" ".repeat(source_dims.lhs_content_display_width)],
                };
                let rhs_line = match rhs_line_num {
                    Some(rhs_line_num) => split_and_apply(
                        rhs_lines[rhs_line_num.as_usize()],
                        source_dims.rhs_content_display_width,
                        display_options.tab_width,
                        rhs_highlights.get(rhs_line_num).unwrap_or(&vec![]),
                        Side::Right,
                    ),
                    None => vec!["".into()],
                };

                for (i, (lhs_line, rhs_line)) in zip_pad_shorter(&lhs_line, &rhs_line)
                    .into_iter()
                    .enumerate()
                {
                    let lhs_line = lhs_line
                        .unwrap_or_else(|| " ".repeat(source_dims.lhs_content_display_width));
                    let rhs_line = rhs_line.unwrap_or_else(|| "".into());
                    let lhs_num: String = if i == 0 {
                        display_lhs_line_num.clone()
                    } else {
                        let mut s = format_missing_line_num(
                            lhs_line_num
                                .unwrap_or_else(|| prev_lhs_line_num.unwrap_or_else(|| 10.into())),
                            &source_dims,
                            Side::Left,
                            true,
                            display_options.use_color,
                        );
                        if let Some(line_num) = lhs_line_num {
                            s = apply_line_number_style(
                                &s,
                                lhs_line_styles
                                    .get(line_num)
                                    .copied()
                                    .unwrap_or(LineNumberStyle::Unchanged),
                                Side::Left,
                                display_options,
                            );
                        }
                        s
                    };
                    let rhs_num: String = if i == 0 {
                        display_rhs_line_num.clone()
                    } else {
                        let mut s = format_missing_line_num(
                            rhs_line_num
                                .unwrap_or_else(|| prev_rhs_line_num.unwrap_or_else(|| 10.into())),
                            &source_dims,
                            Side::Right,
                            true,
                            display_options.use_color,
                        );
                        if let Some(line_num) = rhs_line_num {
                            s = apply_line_number_style(
                                &s,
                                rhs_line_styles
                                    .get(line_num)
                                    .copied()
                                    .unwrap_or(LineNumberStyle::Unchanged),
                                Side::Right,
                                display_options,
                            );
                        }
                        s
                    };

                    writeln!(
                        out,
                        "{}{}{}{}{}",
                        lhs_num, lhs_line, SPACER, rhs_num, rhs_line
                    )?;
                }
            }

            if lhs_line_num.is_some() {
                prev_lhs_line_num = *lhs_line_num;
            }
            if rhs_line_num.is_some() {
                prev_rhs_line_num = *rhs_line_num;
            }
        }
        writeln!(out)?;
    }

    Ok(())
}

/// Single-pass O(N) index over `all_matched_lines_filled` so hunk bounds and
/// per-hunk last visible line numbers are resolved without re-scanning the
/// alignment vector for every hunk.
struct MatchedLinesIndex {
    len: usize,
    lhs_first_row: Vec<Option<usize>>,
    lhs_last_row: Vec<Option<usize>>,
    rhs_first_row: Vec<Option<usize>>,
    rhs_last_row: Vec<Option<usize>>,
    prev_lhs: Vec<Option<(usize, LineNumber)>>,
    prev_rhs: Vec<Option<(usize, LineNumber)>>,
}

impl MatchedLinesIndex {
    fn new(
        matched_lines: &[(Option<LineNumber>, Option<LineNumber>)],
        lhs_len: usize,
        rhs_len: usize,
    ) -> Self {
        let mut lhs_first_row = vec![None; lhs_len];
        let mut lhs_last_row = vec![None; lhs_len];
        let mut rhs_first_row = vec![None; rhs_len];
        let mut rhs_last_row = vec![None; rhs_len];
        let mut prev_lhs = Vec::with_capacity(matched_lines.len());
        let mut prev_rhs = Vec::with_capacity(matched_lines.len());

        let mut last_lhs: Option<(usize, LineNumber)> = None;
        let mut last_rhs: Option<(usize, LineNumber)> = None;

        for (i, &(lhs_line, rhs_line)) in matched_lines.iter().enumerate() {
            if let Some(line) = lhs_line {
                let idx = line.as_usize();
                if idx >= lhs_first_row.len() {
                    lhs_first_row.resize(idx + 1, None);
                    lhs_last_row.resize(idx + 1, None);
                }
                if lhs_first_row[idx].is_none() {
                    lhs_first_row[idx] = Some(i);
                }
                lhs_last_row[idx] = Some(i);
                last_lhs = Some((i, line));
            }
            if let Some(line) = rhs_line {
                let idx = line.as_usize();
                if idx >= rhs_first_row.len() {
                    rhs_first_row.resize(idx + 1, None);
                    rhs_last_row.resize(idx + 1, None);
                }
                if rhs_first_row[idx].is_none() {
                    rhs_first_row[idx] = Some(i);
                }
                rhs_last_row[idx] = Some(i);
                last_rhs = Some((i, line));
            }
            prev_lhs.push(last_lhs);
            prev_rhs.push(last_rhs);
        }

        Self {
            len: matched_lines.len(),
            lhs_first_row,
            lhs_last_row,
            rhs_first_row,
            rhs_last_row,
            prev_lhs,
            prev_rhs,
        }
    }

    /// Return the inclusive `(raw_start, raw_end)` row indexes for `hunk`
    /// before context expansion, matching `matched_lines_indexes_for_hunk`.
    fn hunk_raw_bounds(&self, hunk: &Hunk) -> Option<(usize, usize)> {
        let min_lhs = hunk.novel_lhs.iter().min().copied();
        let max_lhs = hunk.novel_lhs.iter().max().copied();
        let min_rhs = hunk.novel_rhs.iter().min().copied();
        let max_rhs = hunk.novel_rhs.iter().max().copied();

        let lhs_start =
            min_lhs.and_then(|l| self.lhs_first_row.get(l.as_usize()).copied().flatten());
        let rhs_start =
            min_rhs.and_then(|r| self.rhs_first_row.get(r.as_usize()).copied().flatten());
        let raw_start = match (lhs_start, rhs_start) {
            (Some(a), Some(b)) => min(a, b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => return None,
        };

        let lhs_end = max_lhs.and_then(|l| self.lhs_last_row.get(l.as_usize()).copied().flatten());
        let rhs_end = max_rhs.and_then(|r| self.rhs_last_row.get(r.as_usize()).copied().flatten());
        let raw_end = match (lhs_end, rhs_end) {
            (Some(a), Some(b)) => max(a, b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => return None,
        };

        if raw_start > raw_end {
            return None;
        }
        Some((raw_start, raw_end))
    }

    fn hunk_bounds(&self, hunk: &Hunk, num_context_lines: usize) -> Option<(usize, usize)> {
        let (raw_start, raw_end) = self.hunk_raw_bounds(hunk)?;
        let start_i = raw_start.saturating_sub(num_context_lines);
        let end_i = min((raw_end + 1).saturating_add(num_context_lines), self.len);
        Some((start_i, end_i))
    }

    /// Return the last non-`None` LHS and RHS line numbers within `start_i..end_i`.
    fn last_lines_in_range(
        &self,
        start_i: usize,
        end_i: usize,
    ) -> (Option<LineNumber>, Option<LineNumber>) {
        if end_i <= start_i || end_i > self.len {
            return (None, None);
        }
        let last = end_i - 1;
        let lhs = self.prev_lhs[last]
            .filter(|&(row, _)| row >= start_i)
            .map(|(_, line)| line);
        let rhs = self.prev_rhs[last]
            .filter(|&(row, _)| row >= start_i)
            .map(|(_, line)| line);
        (lhs, rhs)
    }
}

fn line_num_style(
    line_num: Option<LineNumber>,
    is_novel: bool,
    line_styles: &DftHashMap<LineNumber, LineNumberStyle>,
    moves: &[MoveGroup],
    side: Side,
) -> LineNumberStyle {
    if let Some(line_style) = line_num.and_then(|l| line_styles.get(&l)) {
        return *line_style;
    }
    if !is_novel {
        return LineNumberStyle::Unchanged;
    }
    let in_unedited_move =
        line_num.is_some_and(|l| moves.iter().any(|g| !g.has_edits && g.contains(side, l)));
    if in_unedited_move {
        LineNumberStyle::Moved
    } else {
        LineNumberStyle::Novel
    }
}

/// Banners for moves on `side` that contain `line_num` and have not
/// been announced yet.
fn new_move_banners(
    line_num: LineNumber,
    moves: &[MoveGroup],
    side: Side,
    announced: &mut DftHashSet<MoveId>,
) -> Vec<String> {
    let mut banners = vec![];
    for g in moves {
        if g.contains(side, line_num) && announced.insert(g.id) {
            banners.push(style::format_move_banner(side, g));
        }
    }
    banners
}

/// Split `s` into pieces of at most `max_width` display columns,
/// preferring word boundaries (spaces) and falling back to character
/// boundaries when a single word exceeds `max_width`. Always takes at
/// least one char per piece.
fn wrap_by_width(s: &str, max_width: usize) -> Vec<String> {
    let mut pieces = vec![];
    let mut current = String::new();
    let mut current_width = 0;

    let push_word =
        |word: &str, pieces: &mut Vec<String>, current: &mut String, current_width: &mut usize| {
            let word_width = word.width();
            if current.is_empty() {
                if word_width <= max_width {
                    current.push_str(word);
                    *current_width = word_width;
                    return;
                }
            } else if *current_width + 1 + word_width <= max_width {
                current.push(' ');
                current.push_str(word);
                *current_width += 1 + word_width;
                return;
            } else {
                pieces.push(std::mem::take(current));
                *current_width = 0;
                if word_width <= max_width {
                    current.push_str(word);
                    *current_width = word_width;
                    return;
                }
            }

            // Word itself is wider than `max_width`; split by character.
            for c in word.chars() {
                let char_width = c.width().unwrap_or(0);
                if !current.is_empty() && *current_width + char_width > max_width {
                    pieces.push(std::mem::take(current));
                    *current_width = 0;
                }
                current.push(c);
                *current_width += char_width;
            }
        };

    for word in s.split(' ') {
        if word.is_empty() {
            continue;
        }
        push_word(word, &mut pieces, &mut current, &mut current_width);
    }

    if !current.is_empty() || pieces.is_empty() {
        pieces.push(current);
    }
    pieces
}

fn write_single_column_banners<W: Write>(
    out: &mut W,
    banners: &[String],
    gutter_width: usize,
    display_options: &DisplayOptions,
) -> io::Result<()> {
    let gutter = " ".repeat(gutter_width);
    let max_width = display_options.terminal_width.saturating_sub(gutter_width);
    for banner in banners {
        for piece in wrap_by_width(banner, max_width) {
            writeln!(
                out,
                "{}{}",
                gutter,
                style::style_move_banner(&piece, display_options)
            )?;
        }
    }
    Ok(())
}

fn write_two_column_banners<W: Write>(
    out: &mut W,
    lhs_banners: &[String],
    rhs_banners: &[String],
    source_dims: &SourceDimensions,
    display_options: &DisplayOptions,
) -> io::Result<()> {
    let lhs_pieces: Vec<String> = lhs_banners
        .iter()
        .flat_map(|b| wrap_by_width(b, source_dims.lhs_content_display_width))
        .collect();
    let rhs_pieces: Vec<String> = rhs_banners
        .iter()
        .flat_map(|b| wrap_by_width(b, source_dims.rhs_content_display_width))
        .collect();

    for (lhs_piece, rhs_piece) in zip_pad_shorter(&lhs_pieces, &rhs_pieces) {
        let mut line = " ".repeat(source_dims.lhs_line_nums_width);
        let lhs_width = lhs_piece.as_ref().map_or(0, |p| p.width());
        if let Some(lhs_piece) = &lhs_piece {
            line.push_str(&style::style_move_banner(lhs_piece, display_options));
        }
        if let Some(rhs_piece) = rhs_piece {
            line.push_str(
                &" ".repeat(
                    source_dims
                        .lhs_content_display_width
                        .saturating_sub(lhs_width),
                ),
            );
            line.push_str(SPACER);
            line.push_str(&" ".repeat(source_dims.rhs_line_nums_width));
            line.push_str(&style::style_move_banner(&rhs_piece, display_options));
        }
        writeln!(out, "{}", line)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::options::DEFAULT_TERMINAL_WIDTH;
    use crate::parse::guess_language::Language;
    use crate::syntax::{AtomKind, MatchKind, TokenKind};

    #[test]
    fn test_width_calculations() {
        let source_dims = SourceDimensions::new(
            DEFAULT_TERMINAL_WIDTH,
            1.into(),
            10.into(),
            1.into(),
            10.into(),
            9999,
            9999,
        );

        assert_eq!(source_dims.lhs_line_nums_width, 2);
        assert_eq!(source_dims.rhs_line_nums_width, 3);
    }

    #[test]
    fn test_format_missing_line_num() {
        let source_dims = SourceDimensions::new(
            DEFAULT_TERMINAL_WIDTH,
            1.into(),
            1.into(),
            1.into(),
            1.into(),
            9999,
            9999,
        );

        assert_eq!(
            format_missing_line_num(0.into(), &source_dims, Side::Left, false, true),
            ". ".dimmed().to_string()
        );
        assert_eq!(
            format_missing_line_num(0.into(), &source_dims, Side::Left, false, false),
            ". ".to_owned()
        );
    }

    #[test]
    fn test_format_missing_line_num_at_end() {
        let source_dims =
            SourceDimensions::new(80, 1.into(), 1.into(), 1.into(), 1.into(), 9999, 9999);

        assert_eq!(
            format_missing_line_num(1.into(), &source_dims, Side::Left, false, true),
            "  ".dimmed().to_string()
        );
        assert_eq!(
            format_missing_line_num(1.into(), &source_dims, Side::Left, false, false),
            "  ".to_owned()
        );
    }

    #[test]
    fn test_display_single_column() {
        // Basic smoke test.
        let res_lines = display_single_column(
            "foo.py",
            None,
            &FileFormat::SupportedLanguage(Language::Python),
            &["print(123)\n".to_owned()],
            Side::Right,
            &DisplayOptions::default(),
        );
        let res = res_lines.join("");
        assert!(res.len() > 10);
    }

    #[test]
    fn test_display_hunks() {
        // Simulate diffing:
        //
        // Old:
        // foo
        //
        // New:
        // bar
        let lhs_mps = [MatchedPos {
            kind: MatchKind::Novel {
                highlight: TokenKind::Atom(AtomKind::Normal),
            },
            pos: SingleLineSpan {
                line: 0.into(),
                start_col: 0,
                end_col: 3,
            },
        }];

        let rhs_mps = [MatchedPos {
            kind: MatchKind::Novel {
                highlight: TokenKind::Atom(AtomKind::Normal),
            },
            pos: SingleLineSpan {
                line: 0.into(),
                start_col: 0,
                end_col: 3,
            },
        }];

        let mut novel_lhs = DftHashSet::default();
        novel_lhs.insert(0.into());
        let mut novel_rhs = DftHashSet::default();
        novel_rhs.insert(0.into());

        let hunks = [Hunk {
            novel_lhs,
            novel_rhs,
            lines: vec![(Some(0.into()), Some(0.into()))],
        }];

        // Simple smoke test.
        print(
            &hunks,
            &DisplayOptions::default(),
            "foo-new.el",
            None,
            &FileFormat::SupportedLanguage(Language::EmacsLisp),
            "foo",
            "bar",
            &lhs_mps,
            &rhs_mps,
            &[],
        );
    }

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

fn second_unchanged(items: &[u32]) -> Option<u32> {
    let mut best = None;
    for item in items {
        if best.map_or(true, |b| *item > b) {
            best = Some(*item);
        }
    }
    best
}
";

    const ALPHA_RS: &str = "fn alpha(input: &[u8]) -> usize {
    let mut checksum = 0usize;
    for byte in input {
        checksum = checksum.wrapping_mul(31).wrapping_add(*byte as usize);
    }
    checksum % 65521
}
";

    const BETA_RS: &str = "fn beta(words: &[&str]) -> Vec<String> {
    let mut result = Vec::with_capacity(words.len());
    for word in words {
        let trimmed = word.trim().to_lowercase();
        if !trimmed.is_empty() {
            result.push(trimmed);
        }
    }
    result
}
";

    fn render_rs(
        lhs: &str,
        rhs: &str,
        display_options: &DisplayOptions,
    ) -> (String, Vec<MoveGroup>) {
        let path = crate::options::FileArgument::NamedPath("test.rs".into());
        let result = crate::diff_file_content(
            "test.rs",
            None,
            &path,
            &path,
            lhs,
            rhs,
            display_options,
            &crate::options::DiffOptions::default(),
            &[],
        );
        let out = render(
            &result.hunks,
            display_options,
            "test.rs",
            None,
            &result.file_format,
            lhs,
            rhs,
            &result.lhs_positions,
            &result.rhs_positions,
            &result.moves,
        );
        (out, result.moves)
    }

    fn moved_down() -> (String, String) {
        (
            format!("{MOVED_RS}\n{UNCHANGED_RS}"),
            format!("{UNCHANGED_RS}\n{MOVED_RS}"),
        )
    }

    fn strip_ansi(s: &str) -> String {
        let mut res = String::new();
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                for c in chars.by_ref() {
                    if c == 'm' {
                        break;
                    }
                }
            } else {
                res.push(c);
            }
        }
        res
    }

    fn banner_lines(out: &str) -> Vec<String> {
        strip_ansi(out)
            .lines()
            .filter(|l| l.contains("↷") || l.contains("↶"))
            .map(|l| l.to_owned())
            .collect()
    }

    #[test]
    fn test_single_column_move_banners() {
        let (lhs, rhs) = moved_down();
        let (out, moves) = render_rs(&lhs, &rhs, &DisplayOptions::default());
        assert_eq!(moves.len(), 1, "{out}");

        let lines: Vec<&str> = out.lines().collect();
        let lhs_banner = lines
            .iter()
            .position(|l| l.contains("↷"))
            .unwrap_or_else(|| panic!("{out}"));
        assert_eq!(
            lines[lhs_banner], "      ↷ moved to lines 20-26 (#1)",
            "{out}"
        );
        assert!(
            lines[lhs_banner + 1].starts_with(" 1  . fn moved_function"),
            "{out}"
        );

        let rhs_banner = lines
            .iter()
            .position(|l| l.contains("↶"))
            .unwrap_or_else(|| panic!("{out}"));
        assert_eq!(
            lines[rhs_banner], "      ↶ moved from lines 1-7 (#1)",
            "{out}"
        );
        assert!(
            lines[rhs_banner + 1].starts_with("   20 fn moved_function"),
            "{out}"
        );
        assert_eq!(banner_lines(&out).len(), 2, "{out}");
    }

    #[test]
    fn test_two_column_move_banners() {
        let lhs = format!("{MOVED_RS}\n{UNCHANGED_RS}");
        let rhs = format!(
            "{}\n{MOVED_RS}",
            UNCHANGED_RS.replace("count: usize", "limit: u64")
        );
        let opts = DisplayOptions {
            display_mode: DisplayMode::SideBySideShowBoth,
            ..DisplayOptions::default()
        };
        let (out, moves) = render_rs(&lhs, &rhs, &opts);
        assert_eq!(moves.len(), 1, "{out}");

        let lines: Vec<&str> = out.lines().collect();
        let lhs_i = lines
            .iter()
            .position(|l| l.contains("↷"))
            .unwrap_or_else(|| panic!("{out}"));
        assert_eq!(lines[lhs_i], "   ↷ moved to lines 20-26 (#1)", "{out}");
        assert!(
            lines[lhs_i + 1].starts_with(" 1 fn moved_function"),
            "{out}"
        );
        assert!(lines[lhs_i + 1].contains("   . "), "not two-column:\n{out}");

        let rhs_i = lines
            .iter()
            .position(|l| l.contains("↶"))
            .unwrap_or_else(|| panic!("{out}"));
        assert!(
            lines[rhs_i].starts_with("   ")
                && lines[rhs_i].ends_with("↶ moved from lines 1-7 (#1)"),
            "expected two-column RHS banner:\n{out}"
        );
        assert!(
            lines[rhs_i + 1].starts_with("   ")
                && lines[rhs_i + 1]
                    .trim_start()
                    .starts_with("20 fn moved_function"),
            "{out}"
        );
        assert_eq!(banner_lines(&out).len(), 2, "{out}");
    }

    #[test]
    fn test_swapped_functions_move_banners() {
        let lhs = format!("{ALPHA_RS}\n{BETA_RS}");
        let rhs = format!("{BETA_RS}\n{ALPHA_RS}");
        let (out, moves) = render_rs(&lhs, &rhs, &DisplayOptions::default());
        assert_eq!(moves.len(), 1, "{out}");

        let lines: Vec<&str> = out.lines().collect();
        let lhs_pos = lines
            .iter()
            .position(|l| l.contains("↷"))
            .unwrap_or_else(|| panic!("{out}"));
        let rhs_pos = lines
            .iter()
            .position(|l| l.contains("↶"))
            .unwrap_or_else(|| panic!("{out}"));
        assert_eq!(lines[lhs_pos], "      ↷ moved to lines 12-18 (#1)", "{out}");
        assert!(lines[lhs_pos + 1].contains("fn alpha"), "{out}");
        assert_eq!(lines[rhs_pos], "      ↶ moved from lines 1-7 (#1)", "{out}");
        assert!(lines[rhs_pos + 1].contains("fn alpha"), "{out}");
        assert_eq!(banner_lines(&out).len(), 2, "{out}");
    }

    #[test]
    fn test_two_column_banner_row_layout() {
        let source_dims = SourceDimensions::new(80, 1.into(), 1.into(), 1.into(), 1.into(), 30, 30);
        let mut out = Vec::new();
        write_two_column_banners(
            &mut out,
            &["↷ left".to_owned()],
            &["↶ right".to_owned()],
            &source_dims,
            &DisplayOptions::default(),
        )
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        let lhs_pad = " ".repeat(source_dims.lhs_content_display_width - "↷ left".width());
        assert_eq!(out, format!("  ↷ left{lhs_pad}    ↶ right\n"));

        let mut out = Vec::new();
        write_two_column_banners(
            &mut out,
            &["↷ left".to_owned()],
            &[],
            &source_dims,
            &DisplayOptions::default(),
        )
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out, "  ↷ left\n");

        let mut out = Vec::new();
        write_two_column_banners(
            &mut out,
            &[],
            &["↶ right".to_owned()],
            &source_dims,
            &DisplayOptions::default(),
        )
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        let lhs_blank = " ".repeat(2 + source_dims.lhs_content_display_width);
        assert_eq!(out, format!("{lhs_blank}    ↶ right\n"));
    }

    #[test]
    fn test_move_banners_plain_without_color() {
        let (lhs, rhs) = moved_down();
        let (out, _) = render_rs(&lhs, &rhs, &DisplayOptions::default());
        assert!(!out.contains('\x1b'), "{out:?}");
        assert!(out.contains("↷ moved to lines 20-26 (#1)"), "{out}");
    }

    #[test]
    fn test_move_banners_cyan_with_color() {
        let (lhs, rhs) = moved_down();

        // Dark background: bright cyan (96) + italic (3) on banners, bright cyan on
        // line numbers AND on moved code tokens themselves.
        let dark_opts = DisplayOptions {
            use_color: true,
            background_color: BackgroundColor::Dark,
            ..DisplayOptions::default()
        };
        let (dark_out, _) = render_rs(&lhs, &rhs, &dark_opts);
        assert!(
            dark_out.contains("\x1b[96;3m↷ moved to lines 20-26 (#1)\x1b[0m"),
            "missing dark cyan+italic banner:\n{dark_out:?}"
        );
        assert!(
            dark_out.contains("\x1b[96m 1 \x1b[0m"),
            "missing dark cyan moved line number:\n{dark_out:?}"
        );
        assert!(
            dark_out.contains("\x1b[96mfn moved_function\x1b[0m")
                || dark_out.contains("\x1b[96mfn\x1b[0m"),
            "missing dark cyan on moved code token:\n{dark_out:?}"
        );

        // Light background: normal cyan (36), never bright cyan (96).
        let light_opts = DisplayOptions {
            use_color: true,
            background_color: BackgroundColor::Light,
            ..DisplayOptions::default()
        };
        let (light_out, _) = render_rs(&lhs, &rhs, &light_opts);
        assert!(
            light_out.contains("\x1b[36;3m↷ moved to lines 20-26 (#1)\x1b[0m"),
            "missing light cyan+italic banner:\n{light_out:?}"
        );
        assert!(
            light_out.contains("\x1b[36mfn moved_function\x1b[0m")
                || light_out.contains("\x1b[36mfn\x1b[0m"),
            "missing light cyan on moved code token:\n{light_out:?}"
        );
        assert!(
            !light_out.contains("\x1b[96"),
            "unexpected bright cyan:\n{light_out:?}"
        );
    }

    #[test]
    fn test_move_banners_narrow_terminal() {
        let (lhs, rhs) = moved_down();

        // Single-column narrow width (24): gutter is 6 cols, leaving 18 cols so
        // the 27-col banner MUST wrap onto 2 lines.
        let sc_opts = DisplayOptions {
            terminal_width: 24,
            ..DisplayOptions::default()
        };
        let (sc_out, moves) = render_rs(&lhs, &rhs, &sc_opts);
        assert_eq!(moves.len(), 1);
        let sc_lines: Vec<&str> = sc_out.lines().collect();
        let b = sc_lines
            .iter()
            .position(|l| l.contains("↷"))
            .unwrap_or_else(|| panic!("{sc_out}"));
        assert_eq!(sc_lines[b], "      ↷ moved to lines", "{sc_out}");
        assert_eq!(sc_lines[b + 1], "      20-26 (#1)", "{sc_out}");
        assert!(sc_lines[b + 2].contains("fn moved_function"), "{sc_out}");
        assert!(sc_lines[b].width() <= 24 && sc_lines[b + 1].width() <= 24);
        assert_eq!(sc_lines[b], sc_lines[b].trim_end());
        assert_eq!(sc_lines[b + 1], sc_lines[b + 1].trim_end());

        // Two-column narrow width (40) with color off and on: every non-header
        // line must fit within `width` and banners must wrap onto >= 2 lines.
        for use_color in [false, true] {
            let tc_opts = DisplayOptions {
                terminal_width: 40,
                use_color,
                display_mode: DisplayMode::SideBySideShowBoth,
                ..DisplayOptions::default()
            };
            let (tc_out, moves) = render_rs(&lhs, &rhs, &tc_opts);
            assert_eq!(moves.len(), 1);
            let plain = strip_ansi(&tc_out);
            let lines: Vec<&str> = plain.lines().collect();
            for line in &lines {
                if !line.contains(" --- ") {
                    assert!(
                        line.width() <= 40,
                        "overflow (color={use_color}): {line:?}\n{plain}"
                    );
                }
            }
            let lhs_b = lines.iter().position(|l| l.contains("↷")).unwrap();
            assert!(
                !lines[lhs_b + 1].contains("fn moved_function"),
                "expected wrapped two-column banner:\n{plain}"
            );
            let unwrapped: String = plain.split_whitespace().collect();
            for side in [Side::Left, Side::Right] {
                let banner: String = style::format_move_banner(side, &moves[0])
                    .split_whitespace()
                    .collect();
                assert!(unwrapped.contains(&banner), "missing {banner}\n{plain}");
            }
        }
    }

    #[test]
    fn test_wrap_by_width_tiny() {
        assert_eq!(wrap_by_width("↷ ab", 0), vec!["↷", "a", "b"]);
        assert_eq!(wrap_by_width("↷ abc", 3), vec!["↷", "abc"]);
        assert_eq!(
            wrap_by_width("↷ moved to lines 1-7, edited (#1)", 24),
            vec!["↷ moved to lines 1-7,", "edited (#1)"]
        );
        assert_eq!(wrap_by_width("", 3), vec![""]);
    }

    #[test]
    fn test_no_moves_output_unchanged_by_banners() {
        let (lhs, rhs) = moved_down();
        let display_options = DisplayOptions {
            use_color: true,
            ..DisplayOptions::default()
        };
        let path = crate::options::FileArgument::NamedPath("test.rs".into());
        let diff_options = crate::options::DiffOptions {
            detect_moves: false,
            ..crate::options::DiffOptions::default()
        };
        let result = crate::diff_file_content(
            "test.rs",
            None,
            &path,
            &path,
            &lhs,
            &rhs,
            &display_options,
            &diff_options,
            &[],
        );
        assert!(result.moves.is_empty());
        let out = render(
            &result.hunks,
            &display_options,
            "test.rs",
            None,
            &result.file_format,
            &lhs,
            &rhs,
            &result.lhs_positions,
            &result.rhs_positions,
            &result.moves,
        );
        let plain = strip_ansi(&out);
        assert!(!plain.contains("moved to"), "{plain}");
        assert!(!plain.contains("moved from"), "{plain}");
        assert!(
            !out.contains("\x1b[96") && !out.contains("\x1b[36"),
            "{out:?}"
        );
        let plain_lines: Vec<&str> = plain.lines().collect();
        assert!(plain_lines[0].contains(" --- "), "{plain}");
        assert!(
            plain_lines[1].starts_with(" 1  . fn moved_function"),
            "{plain}"
        );

        let lhs_novel_num = apply_line_number_style(
            &format_line_num_padded(0.into(), 3),
            LineNumberStyle::Novel,
            Side::Left,
            &display_options,
        );
        let rhs_novel_num = apply_line_number_style(
            &format_line_num_padded(19.into(), 3),
            LineNumberStyle::Novel,
            Side::Right,
            &display_options,
        );
        assert!(out.contains(&lhs_novel_num), "{out:?}");
        assert!(out.contains(&rhs_novel_num), "{out:?}");
    }

    #[test]
    fn test_line_num_style_blank_line_in_move() {
        let empty_styles = DftHashMap::default();
        let unedited = [MoveGroup {
            id: 1,
            lhs_start: 1.into(),
            lhs_end: 5.into(),
            rhs_start: 10.into(),
            rhs_end: 14.into(),
            has_edits: false,
            matched_nodes: 20,
        }];
        let edited = [MoveGroup {
            has_edits: true,
            ..unedited[0]
        }];

        // Blank line inside an unedited move gets `Moved`; inside an edited
        // move (or outside any move) it falls back to `Novel`.
        assert_eq!(
            line_num_style(Some(3.into()), true, &empty_styles, &unedited, Side::Left),
            LineNumberStyle::Moved
        );
        assert_eq!(
            line_num_style(Some(12.into()), true, &empty_styles, &unedited, Side::Right),
            LineNumberStyle::Moved
        );
        assert_eq!(
            line_num_style(Some(3.into()), true, &empty_styles, &edited, Side::Left),
            LineNumberStyle::Novel
        );
        assert_eq!(
            line_num_style(Some(8.into()), true, &empty_styles, &unedited, Side::Left),
            LineNumberStyle::Novel
        );
        assert_eq!(
            line_num_style(Some(3.into()), false, &empty_styles, &unedited, Side::Left),
            LineNumberStyle::Unchanged
        );
    }

    #[test]
    fn test_matched_lines_index_matches_linear_scan() {
        let matched_lines: Vec<(Option<LineNumber>, Option<LineNumber>)> = vec![
            (Some(0.into()), Some(0.into())),
            (Some(1.into()), None),
            (Some(1.into()), None),
            (Some(2.into()), None),
            (None, Some(1.into())),
            (Some(3.into()), Some(2.into())),
            (None, Some(3.into())),
            (Some(4.into()), Some(4.into())),
        ];
        // Undersized initial capacities exercise the dynamic `resize` path.
        let index = MatchedLinesIndex::new(&matched_lines, 1, 1);

        let hunks = [
            Hunk {
                novel_lhs: [1.into(), 2.into()].into_iter().collect(),
                novel_rhs: DftHashSet::default(),
                lines: vec![],
            },
            Hunk {
                novel_lhs: DftHashSet::default(),
                novel_rhs: [3.into()].into_iter().collect(),
                lines: vec![],
            },
            Hunk {
                novel_lhs: [0.into(), 4.into()].into_iter().collect(),
                novel_rhs: [1.into()].into_iter().collect(),
                lines: vec![],
            },
        ];

        for num_ctx in 0..=3 {
            for hunk in &hunks {
                let expected = matched_lines_indexes_for_hunk(&matched_lines, hunk, num_ctx);
                assert_eq!(index.hunk_bounds(hunk, num_ctx), Some(expected));

                let slice = &matched_lines[expected.0..expected.1];
                let expected_lhs = slice.iter().rev().find_map(|(l, _)| *l);
                let expected_rhs = slice.iter().rev().find_map(|(_, r)| *r);
                assert_eq!(
                    index.last_lines_in_range(expected.0, expected.1),
                    (expected_lhs, expected_rhs)
                );
            }
        }

        // Empty / missing hunks return None, and empty / OOB ranges return (None, None).
        let empty_hunk = Hunk {
            novel_lhs: DftHashSet::default(),
            novel_rhs: DftHashSet::default(),
            lines: vec![],
        };
        let missing_hunk = Hunk {
            novel_lhs: [99.into()].into_iter().collect(),
            novel_rhs: DftHashSet::default(),
            lines: vec![],
        };
        assert_eq!(index.hunk_bounds(&empty_hunk, 3), None);
        assert_eq!(index.hunk_bounds(&missing_hunk, 3), None);
        assert_eq!(index.last_lines_in_range(3, 3), (None, None));
        assert_eq!(index.last_lines_in_range(4, 2), (None, None));
        assert_eq!(
            index.last_lines_in_range(0, matched_lines.len() + 1),
            (None, None)
        );
    }

    #[test]
    fn test_render_out_of_order_hunks_gutter_and_offset() {
        // 120-line file where Hunk 1 is at 3-digit line 105 (0-indexed 104) and
        // Hunk 2 is out-of-order back at 1-digit line 3 (0-indexed 2).
        let lhs_src: String = (0..120).map(|i| format!("line_{i}\n")).collect();
        let rhs_src: String = (0..120)
            .map(|i| match i {
                2 => "changed_early\n".to_owned(),
                104 => "changed_late\n".to_owned(),
                _ => format!("line_{i}\n"),
            })
            .collect();

        let make_pos = |line: u32, len: u32, novel: bool| MatchedPos {
            kind: if novel {
                crate::parse::syntax::MatchKind::Novel {
                    highlight: crate::parse::syntax::TokenKind::Atom(
                        crate::parse::syntax::AtomKind::Normal,
                    ),
                }
            } else {
                crate::parse::syntax::MatchKind::UnchangedToken {
                    highlight: crate::parse::syntax::TokenKind::Atom(
                        crate::parse::syntax::AtomKind::Normal,
                    ),
                    self_pos: vec![SingleLineSpan {
                        line: line.into(),
                        start_col: 0,
                        end_col: len,
                    }],
                    opposite_pos: vec![SingleLineSpan {
                        line: line.into(),
                        start_col: 0,
                        end_col: len,
                    }],
                }
            },
            pos: SingleLineSpan {
                line: line.into(),
                start_col: 0,
                end_col: len,
            },
        };

        let lhs_mps: Vec<MatchedPos> = (0..120u32)
            .map(|i| make_pos(i, format!("line_{i}").len() as u32, i == 2 || i == 104))
            .collect();
        let rhs_mps: Vec<MatchedPos> = (0..120u32)
            .map(|i| {
                let len = match i {
                    2 => "changed_early".len(),
                    104 => "changed_late".len(),
                    _ => format!("line_{i}").len(),
                } as u32;
                make_pos(i, len, i == 2 || i == 104)
            })
            .collect();

        let hunk_late = Hunk {
            novel_lhs: [104.into()].into_iter().collect(),
            novel_rhs: [104.into()].into_iter().collect(),
            lines: vec![(Some(104.into()), Some(104.into()))],
        };
        let hunk_early = Hunk {
            novel_lhs: [2.into()].into_iter().collect(),
            novel_rhs: [2.into()].into_iter().collect(),
            lines: vec![(Some(2.into()), Some(2.into()))],
        };

        let opts = DisplayOptions {
            num_context_lines: 1,
            ..DisplayOptions::default()
        };
        let out = render(
            &[hunk_late, hunk_early],
            &opts,
            "ooo.txt",
            None,
            &FileFormat::PlainText,
            &lhs_src,
            &rhs_src,
            &lhs_mps,
            &rhs_mps,
            &[],
        );

        // Both hunks must render, and the 1-digit line 3 in the second hunk
        // must be padded to 4 chars ("  3 ") because max visible line across
        // ALL hunks is 106 (3 digits + 1 space), not 4 from the last hunk.
        assert!(out.contains("105 line_104"), "{out}");
        assert!(out.contains("changed_late"), "{out}");
        let (_, early) = out
            .split_once("ooo.txt --- 2/2 --- ")
            .expect("expected 2/2 header");
        assert!(
            !early.contains("  1 line_0"),
            "out-of-order hunk leaked extra leading context:\n{out}"
        );
        assert!(
            early.contains("  2 line_1"),
            "out-of-order hunk lost leading context:\n{out}"
        );
        assert!(
            early.contains("  3 line_2"),
            "gutter width ignored earlier hunk:\n{out}"
        );
        assert!(
            early.contains("  4 line_3") && !early.contains("  5 line_4"),
            "out-of-order hunk trailing context boundary mismatch:\n{out}"
        );
        assert!(early.contains("changed_early"), "{out}");

        // Overlapping hunks: Hunk 1 at row 5 (`num_ctx = 3`) starts at row 2,
        // advancing `matched_lines_offset` to 2. Hunk 2 at row 4 has
        // `raw_start = 4 >= matched_lines_offset` and `4 - 3 = 1 < 2`, so
        // clamping to `matched_lines_offset` starts Hunk 2 at row 2 (`line_2`),
        // not row 1 (`line_1`).
        let h1 = Hunk {
            novel_lhs: [5.into()].into_iter().collect(),
            novel_rhs: [5.into()].into_iter().collect(),
            lines: vec![(Some(5.into()), Some(5.into()))],
        };
        let h2 = Hunk {
            novel_lhs: [4.into()].into_iter().collect(),
            novel_rhs: [4.into()].into_iter().collect(),
            lines: vec![(Some(4.into()), Some(4.into()))],
        };
        let overlap_out = render(
            &[h1, h2],
            &DisplayOptions {
                num_context_lines: 3,
                ..DisplayOptions::default()
            },
            "overlap.txt",
            None,
            &FileFormat::PlainText,
            &lhs_src,
            &rhs_src,
            &lhs_mps,
            &rhs_mps,
            &[],
        );
        let (_, hunk2) = overlap_out
            .split_once("overlap.txt --- 2/2 --- ")
            .expect("expected 2/2 header");
        assert!(hunk2.contains("line_2"), "{overlap_out}");
        assert!(
            !hunk2.contains("line_1"),
            "second hunk leaked pre-offset context:\n{overlap_out}"
        );
    }
}
