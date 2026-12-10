//! Inline, or "unified" diff display.

use line_numbers::LineNumber;

use crate::constants::Side;
use crate::diff::moves::{MoveGroup, MoveId};
use crate::display::context::{
    calculate_after_context, calculate_before_context, opposite_positions,
};
use crate::display::hunks::{extract_lines, Hunk};
use crate::display::style::{self, apply_colors, apply_line_number_color, LineNumberStyle};
use crate::hash::{DftHashMap, DftHashSet};
use crate::lines::{format_line_num, format_line_num_padded, split_on_newlines, MaxLine};
use crate::options::DisplayOptions;
use crate::parse::syntax::MatchedPos;
use crate::summary::FileFormat;

pub(crate) fn print(
    lhs_src: &str,
    rhs_src: &str,
    display_options: &DisplayOptions,
    lhs_mps: &[MatchedPos],
    rhs_mps: &[MatchedPos],
    hunks: &[Hunk],
    display_path: &str,
    extra_info: &Option<String>,
    file_format: &FileFormat,
    moves: &[MoveGroup],
) {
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

    let lhs_colored_lines: Vec<_> = lhs_colored_lines
        .into_iter()
        .map(|line| style::replace_tabs(&line, display_options.tab_width))
        .collect();
    let rhs_colored_lines: Vec<_> = rhs_colored_lines
        .into_iter()
        .map(|line| style::replace_tabs(&line, display_options.tab_width))
        .collect();

    let opposite_to_lhs = opposite_positions(lhs_mps);
    let opposite_to_rhs = opposite_positions(rhs_mps);

    // Calculate the maximum line number width for alignment and context.
    let lhs_max_line = lhs_src.max_line();
    let rhs_max_line = rhs_src.max_line();
    let lhs_line_nums_width = format_line_num(lhs_max_line).len();
    let rhs_line_nums_width = format_line_num(rhs_max_line).len();

    let lhs_line_styles = style::line_number_styles(lhs_mps);
    let rhs_line_styles = style::line_number_styles(rhs_mps);
    let mut announced_lhs: DftHashSet<MoveId> = DftHashSet::default();
    let mut announced_rhs: DftHashSet<MoveId> = DftHashSet::default();

    for (i, hunk) in hunks.iter().enumerate() {
        println!(
            "{}",
            style::header(
                display_path,
                extra_info.as_ref(),
                i + 1,
                hunks.len(),
                file_format,
                display_options
            )
        );

        let hunk_lines = extract_lines(hunk);

        let before_lines = calculate_before_context(
            &hunk_lines,
            &opposite_to_lhs,
            &opposite_to_rhs,
            display_options.num_context_lines as usize,
        );
        let after_lines = calculate_after_context(
            &[&before_lines[..], &hunk_lines[..]].concat(),
            &opposite_to_lhs,
            &opposite_to_rhs,
            lhs_max_line,
            rhs_max_line,
            display_options.num_context_lines as usize,
        );

        for (lhs_line, _) in before_lines {
            if let Some(lhs_line) = lhs_line {
                print!(
                    "{}   {}",
                    apply_line_number_color(
                        &format_line_num_padded(lhs_line, lhs_line_nums_width),
                        false,
                        Side::Left,
                        display_options,
                    ),
                    lhs_colored_lines[lhs_line.as_usize()]
                );
            }
        }

        for (lhs_line, _) in &hunk_lines {
            if let Some(lhs_line) = lhs_line {
                for banner in move_banners(
                    moves,
                    *lhs_line,
                    Side::Left,
                    &mut announced_lhs,
                    lhs_line_nums_width,
                    display_options,
                ) {
                    println!("{}", banner);
                }
                let line_style = hunk_line_style(
                    *lhs_line,
                    hunk.novel_lhs.contains(lhs_line),
                    &lhs_line_styles,
                );
                print!(
                    "{}   {}",
                    style::apply_line_number_style(
                        &format_line_num_padded(*lhs_line, lhs_line_nums_width),
                        line_style,
                        Side::Left,
                        display_options,
                    ),
                    lhs_colored_lines[lhs_line.as_usize()]
                );
            }
        }
        for (_, rhs_line) in &hunk_lines {
            if let Some(rhs_line) = rhs_line {
                for banner in move_banners(
                    moves,
                    *rhs_line,
                    Side::Right,
                    &mut announced_rhs,
                    rhs_line_nums_width,
                    display_options,
                ) {
                    println!("{}", banner);
                }
                let line_style = hunk_line_style(
                    *rhs_line,
                    hunk.novel_rhs.contains(rhs_line),
                    &rhs_line_styles,
                );
                print!(
                    "   {}{}",
                    style::apply_line_number_style(
                        &format_line_num_padded(*rhs_line, rhs_line_nums_width),
                        line_style,
                        Side::Right,
                        display_options,
                    ),
                    rhs_colored_lines[rhs_line.as_usize()]
                );
            }
        }

        for (_, rhs_line) in &after_lines {
            if let Some(rhs_line) = rhs_line {
                print!(
                    "   {}{}",
                    apply_line_number_color(
                        &format_line_num_padded(*rhs_line, rhs_line_nums_width),
                        false,
                        Side::Right,
                        display_options,
                    ),
                    rhs_colored_lines[rhs_line.as_usize()]
                );
            }
        }
        println!();
    }
}

fn hunk_line_style(
    line: LineNumber,
    is_novel: bool,
    line_styles: &DftHashMap<LineNumber, LineNumberStyle>,
) -> LineNumberStyle {
    if !is_novel {
        LineNumberStyle::Unchanged
    } else {
        line_styles
            .get(&line)
            .copied()
            .unwrap_or(LineNumberStyle::Novel)
    }
}

/// Banners for move groups containing `line` that haven't been
/// announced yet, indented to the code column.
fn move_banners(
    moves: &[MoveGroup],
    line: LineNumber,
    side: Side,
    announced: &mut DftHashSet<MoveId>,
    line_nums_width: usize,
    display_options: &DisplayOptions,
) -> Vec<String> {
    let padding = " ".repeat(line_nums_width + 3);
    let mut banners = vec![];
    for g in moves {
        if g.contains(side, line) && announced.insert(g.id) {
            banners.push(format!(
                "{}{}",
                padding,
                style::style_move_banner(&style::format_move_banner(side, g), display_options)
            ));
        }
    }
    banners
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group() -> MoveGroup {
        MoveGroup {
            id: 1,
            lhs_start: 0.into(),
            lhs_end: 2.into(),
            rhs_start: 9.into(),
            rhs_end: 11.into(),
            has_edits: false,
            matched_nodes: 10,
        }
    }

    #[test]
    fn test_move_banner_aligned_with_code() {
        let display_options = DisplayOptions::default();
        let moves = [group()];
        let mut announced = DftHashSet::default();

        let width = format_line_num(12.into()).len();
        let banners = move_banners(
            &moves,
            9.into(),
            Side::Right,
            &mut announced,
            width,
            &display_options,
        );
        let code_line = format!(
            "   {}{}",
            format_line_num_padded(10.into(), width),
            "fn foo() {}"
        );

        assert_eq!(
            banners,
            vec!["      ↶ moved from lines 1-3 (#1)".to_owned()]
        );
        assert_eq!(banners[0].find('↶'), code_line.find('f'));
    }

    #[test]
    fn test_move_banner_announced_once_per_side() {
        let display_options = DisplayOptions::default();
        let moves = [group()];
        let mut announced_lhs = DftHashSet::default();

        let lhs_first = move_banners(
            &moves,
            0.into(),
            Side::Left,
            &mut announced_lhs,
            2,
            &display_options,
        );
        let lhs_second = move_banners(
            &moves,
            1.into(),
            Side::Left,
            &mut announced_lhs,
            2,
            &display_options,
        );
        let lhs_outside = move_banners(
            &moves,
            5.into(),
            Side::Left,
            &mut DftHashSet::default(),
            2,
            &display_options,
        );

        assert_eq!(
            lhs_first,
            vec!["     ↷ moved to lines 10-12 (#1)".to_owned()]
        );
        assert!(lhs_second.is_empty());
        assert!(lhs_outside.is_empty());

        // Right side tracks its own announcement independently.
        let mut announced_rhs = DftHashSet::default();
        let rhs_first = move_banners(
            &moves,
            9.into(),
            Side::Right,
            &mut announced_rhs,
            2,
            &display_options,
        );
        let rhs_second = move_banners(
            &moves,
            10.into(),
            Side::Right,
            &mut announced_rhs,
            2,
            &display_options,
        );
        let rhs_outside = move_banners(
            &moves,
            0.into(),
            Side::Right,
            &mut DftHashSet::default(),
            2,
            &display_options,
        );
        assert_eq!(
            rhs_first,
            vec!["     ↶ moved from lines 1-3 (#1)".to_owned()]
        );
        assert!(rhs_second.is_empty());
        assert!(rhs_outside.is_empty());
    }

    #[test]
    fn test_move_banner_color() {
        let moves = [group()];
        let never = DisplayOptions::default();
        let dark = DisplayOptions {
            use_color: true,
            background_color: crate::display::style::BackgroundColor::Dark,
            ..DisplayOptions::default()
        };
        let light = DisplayOptions {
            use_color: true,
            background_color: crate::display::style::BackgroundColor::Light,
            ..DisplayOptions::default()
        };

        let plain = move_banners(
            &moves,
            0.into(),
            Side::Left,
            &mut DftHashSet::default(),
            2,
            &never,
        );
        let dark_colored = move_banners(
            &moves,
            0.into(),
            Side::Left,
            &mut DftHashSet::default(),
            2,
            &dark,
        );
        let light_colored = move_banners(
            &moves,
            0.into(),
            Side::Left,
            &mut DftHashSet::default(),
            2,
            &light,
        );

        assert!(!plain[0].contains('\x1b'));
        assert_eq!(
            dark_colored[0],
            "     \x1b[96;3m↷ moved to lines 10-12 (#1)\x1b[0m"
        );
        assert_eq!(
            light_colored[0],
            "     \x1b[36;3m↷ moved to lines 10-12 (#1)\x1b[0m"
        );
    }

    #[test]
    fn test_hunk_line_style() {
        let mut line_styles = DftHashMap::default();
        line_styles.insert(LineNumber(1), LineNumberStyle::Moved);
        line_styles.insert(LineNumber(2), LineNumberStyle::Novel);

        let style_of = |line: u32, is_novel| hunk_line_style(line.into(), is_novel, &line_styles);
        assert_eq!(style_of(1, false), LineNumberStyle::Unchanged);
        assert_eq!(style_of(1, true), LineNumberStyle::Moved);
        assert_eq!(style_of(2, true), LineNumberStyle::Novel);
        assert_eq!(style_of(99, true), LineNumberStyle::Novel);
        assert_eq!(style_of(99, false), LineNumberStyle::Unchanged);
    }
}
