use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{json, Value};
use unicode_width::UnicodeWidthStr;

const MOVED_RS: &str = r#"fn moved_function(values: &[i64]) -> i64 {
    let mut total = 0;
    for value in values {
        total += value * 2 + 1;
    }
    total
}
"#;

const UNCHANGED_RS: &str = r#"fn first_unchanged(name: &str, count: usize) -> String {
    let mut parts = Vec::new();
    for index in 0..count {
        parts.push(format!("{}-{}", name, index));
    }
    let joined = parts.join(",");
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
"#;

const COMMENTED_RS: &str = r#"fn describe_status(code: u16) -> String {
    // Translate the numeric status code into a friendly human readable message for the user
    let label = match code {
        200 => "request completed successfully without any problems at all",
        404 => "the requested resource could not be found on this server",
        _ => "an unexpected error happened while handling the incoming request",
    };
    format!("{}: {}", code, label)
}
"#;

static FIXTURE_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    dir: PathBuf,
    lhs: PathBuf,
    rhs: PathBuf,
}

impl Fixture {
    fn new(ext: &str, lhs: &str, rhs: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "difft-moves-{}-{}",
            std::process::id(),
            FIXTURE_COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&dir).unwrap();
        let lhs_path = dir.join(format!("before.{ext}"));
        let rhs_path = dir.join(format!("after.{ext}"));
        fs::write(&lhs_path, lhs).unwrap();
        fs::write(&rhs_path, rhs).unwrap();
        Fixture {
            dir,
            lhs: lhs_path,
            rhs: rhs_path,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn find_runner() -> Option<String> {
    for (key, value) in std::env::vars() {
        if key.starts_with("CARGO_TARGET_") && key.ends_with("_RUNNER") && !value.is_empty() {
            return Some(value);
        }
    }
    None
}

fn difft_command() -> Command {
    let mut cmd;
    let path = assert_cmd::cargo_bin!("difft");
    if let Some(runner) = find_runner() {
        let mut runner = runner.split_whitespace();
        cmd = Command::new(runner.next().unwrap());
        for arg in runner {
            cmd.arg(arg);
        }
        cmd.arg(path);
    } else {
        cmd = Command::new(path);
    }
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("DFT_") {
            cmd.env_remove(key);
        }
    }
    cmd.env("DFT_WIDTH", "200");
    cmd
}

fn run_paths(lhs: &str, rhs: &str, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let output = difft_command()
        .args(args)
        .arg(lhs)
        .arg(rhs)
        .envs(envs.iter().copied())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("panicked"), "difft panicked:\n{stderr}");
    output
}

fn run(ext: &str, lhs: &str, rhs: &str, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let fixture = Fixture::new(ext, lhs, rhs);
    run_paths(
        fixture.lhs.to_str().unwrap(),
        fixture.rhs.to_str().unwrap(),
        args,
        envs,
    )
}

fn success_stdout(output: Output) -> String {
    assert!(
        output.status.success(),
        "difft failed with {:?}:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn stdout(ext: &str, lhs: &str, rhs: &str, args: &[&str], envs: &[(&str, &str)]) -> String {
    success_stdout(run(ext, lhs, rhs, args, envs))
}

fn plain(ext: &str, lhs: &str, rhs: &str, args: &[&str]) -> String {
    let mut all_args = vec!["--color=never"];
    all_args.extend_from_slice(args);
    stdout(ext, lhs, rhs, &all_args, &[])
}

fn colored(ext: &str, lhs: &str, rhs: &str, args: &[&str]) -> String {
    let mut all_args = vec!["--color=always"];
    all_args.extend_from_slice(args);
    stdout(ext, lhs, rhs, &all_args, &[])
}

fn json_output(ext: &str, lhs: &str, rhs: &str, args: &[&str]) -> Value {
    let mut all_args = vec!["--display=json"];
    all_args.extend_from_slice(args);
    let out = stdout(ext, lhs, rhs, &all_args, &[("DFT_UNSTABLE", "yes")]);
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("invalid JSON ({e}):\n{out}"))
}

fn json_changes(file: &Value) -> Vec<&Value> {
    file["chunks"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|chunk| chunk.as_array().into_iter().flatten())
        .flat_map(|line| ["lhs", "rhs"].into_iter().filter_map(move |s| line.get(s)))
        .flat_map(|side| side["changes"].as_array().into_iter().flatten())
        .collect()
}

fn json_side_changes<'a>(file: &'a Value, side: &str) -> Vec<&'a Value> {
    file["chunks"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|chunk| chunk.as_array().into_iter().flatten())
        .filter_map(|line| line.get(side))
        .flat_map(|s| s["changes"].as_array().into_iter().flatten())
        .collect()
}

fn is_fg_color_code(p: &str) -> bool {
    matches!(p.parse::<u8>(), Ok(30..=37 | 90..=97))
}

fn find_styled_span(
    s: &str,
    required_codes: &[&str],
    mut predicate: impl FnMut(&str) -> bool,
) -> bool {
    let mut rest = s;
    let mut active: Vec<&str> = Vec::new();
    while !rest.is_empty() {
        if let Some(idx) = rest.find("\x1b[") {
            let text = &rest[..idx];
            if !text.is_empty()
                && required_codes.iter().all(|c| active.contains(c))
                && predicate(text)
            {
                return true;
            }
            rest = &rest[idx + 2..];
            let Some(end) = rest.find(|c: char| c.is_ascii_alphabetic()) else {
                break;
            };
            if rest.as_bytes()[end] == b'm' {
                let params = &rest[..end];
                if params.is_empty() || params == "0" {
                    active.clear();
                } else {
                    for p in params.split(';') {
                        match p {
                            "" | "0" => active.clear(),
                            "39" => active.retain(|c| !is_fg_color_code(c)),
                            "22" => active.retain(|c| *c != "1" && *c != "2"),
                            "23" => active.retain(|c| *c != "3"),
                            "24" => active.retain(|c| *c != "4"),
                            _ => {
                                if is_fg_color_code(p) {
                                    active.retain(|c| !is_fg_color_code(c));
                                }
                                if !active.contains(&p) {
                                    active.push(p);
                                }
                            }
                        }
                    }
                }
            }
            rest = &rest[end + 1..];
        } else {
            if required_codes.iter().all(|c| active.contains(c)) && predicate(rest) {
                return true;
            }
            break;
        }
    }
    false
}

/// Returns true if `s` contains a styled text span whose active SGR parameters
/// include every code in `required_codes` and whose literal text contains `token`.
fn has_styled_token(s: &str, token: &str, required_codes: &[&str]) -> bool {
    find_styled_span(s, required_codes, |text| text.contains(token))
}

/// Returns true if `s` contains a styled text span whose active SGR parameters
/// include every code in `required_codes` and whose literal text equals `token`
/// exactly (preventing e.g. line number `"23 "` from matching token `"3"`).
fn has_exact_styled_token(s: &str, token: &str, required_codes: &[&str]) -> bool {
    find_styled_span(s, required_codes, |text| text == token)
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn has_sgr(s: &str, codes: &[&str]) -> bool {
    let mut rest = s;
    while let Some(idx) = rest.find("\x1b[") {
        rest = &rest[idx + 2..];
        let Some(end) = rest.find(|c: char| c.is_ascii_alphabetic()) else {
            break;
        };
        if rest.as_bytes()[end] == b'm'
            && rest[..end].split(';').any(|param| codes.contains(&param))
        {
            return true;
        }
        rest = &rest[end + 1..];
    }
    false
}

fn has_cyan(s: &str) -> bool {
    has_sgr(s, &["36", "96"])
}

fn has_red(s: &str) -> bool {
    has_sgr(s, &["31", "91"])
}

fn has_green(s: &str) -> bool {
    has_sgr(s, &["32", "92"])
}

fn line_of(src: &str, needle: &str) -> usize {
    src.lines()
        .position(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("{needle:?} not found"))
        + 1
}

fn assert_move_banners(out: &str) {
    assert!(
        out.contains("↷ moved to "),
        "missing LHS move banner:\n{out}"
    );
    assert!(
        out.contains("↶ moved from "),
        "missing RHS move banner:\n{out}"
    );
}

fn assert_no_move_banners(out: &str) {
    assert!(!out.contains("moved to"), "unexpected move banner:\n{out}");
    assert!(
        !out.contains("moved from"),
        "unexpected move banner:\n{out}"
    );
}

fn moved_down(moved: &str) -> (String, String) {
    (
        format!("{MOVED_RS}\n{UNCHANGED_RS}"),
        format!("{UNCHANGED_RS}\n{moved}"),
    )
}

fn edited_moved_rs() -> String {
    MOVED_RS
        .replace("value * 2 + 1", "value * 3 + 1")
        .replace("    total\n}", "    total -= 1;\n    total\n}")
}

#[test]
fn rust_function_moved_exact() {
    let (lhs, rhs) = moved_down(MOVED_RS);
    let lhs_start = line_of(&lhs, "fn moved_function");
    let rhs_start = line_of(&rhs, "fn moved_function");

    let out = plain("rs", &lhs, &rhs, &[]);
    assert!(
        out.contains(&format!(
            "↷ moved to lines {}-{} (#1)",
            rhs_start,
            rhs_start + 6
        )),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "↶ moved from lines {}-{} (#1)",
            lhs_start,
            lhs_start + 6
        )),
        "{out}"
    );
    assert_eq!(out.matches("↷ moved to ").count(), 1, "{out}");
    assert_eq!(out.matches("↶ moved from ").count(), 1, "{out}");
    assert!(!out.contains(", edited"), "{out}");

    let out = colored("rs", &lhs, &rhs, &[]);
    assert!(
        has_styled_token(&out, "↷ moved to", &["96", "3"]),
        "move banner not styled cyan+italic:\n{out:?}"
    );
    let moved_fn_lines: Vec<&str> = out
        .lines()
        .filter(|l| strip_ansi(l).contains("fn moved_function"))
        .collect();
    assert_eq!(moved_fn_lines.len(), 2, "{out:?}");
    for line in moved_fn_lines {
        assert!(
            has_styled_token(line, "moved_function", &["96"]),
            "moved code token not styled cyan:\n{line:?}"
        );
        assert!(
            !has_red(line) && !has_green(line),
            "pure moved line should not be red/green:\n{line:?}"
        );
    }
    assert_move_banners(&strip_ansi(&out));

    let out = colored("rs", &lhs, &rhs, &["--detect-moves=off"]);
    assert!(!has_cyan(&out), "cyan without move detection:\n{out:?}");
}

#[test]
fn rust_functions_swapped() {
    let alpha = r#"fn alpha(input: &[u8]) -> usize {
    let mut checksum = 0usize;
    for byte in input {
        checksum = checksum.wrapping_mul(31).wrapping_add(*byte as usize);
    }
    checksum % 65521
}
"#;
    let beta = r#"fn beta(words: &[&str]) -> Vec<String> {
    let mut result = Vec::with_capacity(words.len());
    for word in words {
        let trimmed = word.trim().to_lowercase();
        if !trimmed.is_empty() {
            result.push(trimmed);
        }
    }
    result
}
"#;
    let lhs = format!("{alpha}\n{beta}");
    let rhs = format!("{beta}\n{alpha}");

    let out = plain("rs", &lhs, &rhs, &[]);
    assert_move_banners(&out);
    assert!(out.contains("↷ moved to lines 12-18 (#1)"), "{out}");
    assert!(out.contains("↶ moved from lines 1-7 (#1)"), "{out}");
    assert!(!out.contains(", edited"), "{out}");
    let file = json_output("rs", &lhs, &rhs, &[]);
    assert_eq!(file["moves"].as_array().unwrap().len(), 1, "{file}");
}

#[test]
fn rust_function_moved_with_line_edit() {
    let (lhs, rhs) = moved_down(&edited_moved_rs());

    let out = plain("rs", &lhs, &rhs, &[]);
    assert!(out.contains("↷ moved to lines 20-27, edited (#1)"), "{out}");
    assert!(out.contains("↶ moved from lines 1-7, edited (#1)"), "{out}");
    assert_eq!(out.matches("↷ moved to ").count(), 1, "{out}");
    assert_eq!(out.matches("↶ moved from ").count(), 1, "{out}");

    let out = colored("rs", &lhs, &rhs, &[]);
    assert!(
        has_styled_token(&out, "moved_function", &["96"]),
        "moved code token not styled cyan:\n{out:?}"
    );
    assert!(
        has_exact_styled_token(&out, "2", &["91"]),
        "removed token '2' not styled red:\n{out:?}"
    );
    assert!(
        has_exact_styled_token(&out, "3", &["92"]) && has_styled_token(&out, "-=", &["92"]),
        "added edit tokens not styled green:\n{out:?}"
    );

    let file = json_output("rs", &lhs, &rhs, &[]);
    assert_eq!(file["moves"].as_array().unwrap().len(), 1, "{file}");
    assert_eq!(file["moves"][0]["id"], 1, "{file}");
    assert_eq!(file["moves"][0]["edited"], true, "{file}");

    let lhs_unmoved: Vec<&str> = json_side_changes(&file, "lhs")
        .into_iter()
        .filter(|c| c.get("move_id").is_none())
        .map(|c| c["content"].as_str().unwrap())
        .collect();
    let rhs_unmoved: Vec<&str> = json_side_changes(&file, "rhs")
        .into_iter()
        .filter(|c| c.get("move_id").is_none())
        .map(|c| c["content"].as_str().unwrap())
        .collect();
    assert_eq!(lhs_unmoved, vec!["2"], "{file}");
    assert_eq!(rhs_unmoved, vec!["3", "total", "-=", "1", ";"], "{file}");
    assert!(
        json_side_changes(&file, "lhs")
            .iter()
            .any(|c| c["move_id"] == 1 && c["content"] == "moved_function"),
        "{file}"
    );
    assert!(
        json_side_changes(&file, "rhs")
            .iter()
            .any(|c| c["move_id"] == 1 && c["content"] == "moved_function"),
        "{file}"
    );
}

#[test]
fn rust_function_moved_with_variable_rename() {
    let (lhs, rhs) = moved_down(&MOVED_RS.replace("total", "sum"));

    let out = plain("rs", &lhs, &rhs, &[]);
    assert!(out.contains("↷ moved to lines 20-26, edited (#1)"), "{out}");
    assert!(out.contains("↶ moved from lines 1-7, edited (#1)"), "{out}");
    assert_eq!(out.matches("↷ moved to ").count(), 1, "{out}");
    assert_eq!(out.matches("↶ moved from ").count(), 1, "{out}");

    let file = json_output("rs", &lhs, &rhs, &[]);
    assert_eq!(file["moves"].as_array().unwrap().len(), 1, "{file}");
    let lhs_unmoved: Vec<&str> = json_side_changes(&file, "lhs")
        .into_iter()
        .filter(|c| c.get("move_id").is_none())
        .map(|c| c["content"].as_str().unwrap())
        .collect();
    let rhs_unmoved: Vec<&str> = json_side_changes(&file, "rhs")
        .into_iter()
        .filter(|c| c.get("move_id").is_none())
        .map(|c| c["content"].as_str().unwrap())
        .collect();
    assert_eq!(lhs_unmoved, vec!["total", "total", "total"], "{file}");
    assert_eq!(rhs_unmoved, vec!["sum", "sum", "sum"], "{file}");
    assert!(
        json_side_changes(&file, "rhs")
            .iter()
            .any(|c| c["move_id"] == 1 && c["content"] == "moved_function"),
        "{file}"
    );
}

#[test]
fn rust_function_moved_with_pub_visibility() {
    let (lhs, rhs) = moved_down(&MOVED_RS.replace("fn moved_function", "pub fn moved_function"));

    let out = plain("rs", &lhs, &rhs, &[]);
    assert!(out.contains("↷ moved to lines 20-26, edited (#1)"), "{out}");
    assert!(out.contains("↶ moved from lines 1-7, edited (#1)"), "{out}");
    assert_eq!(out.matches("↷ moved to ").count(), 1, "{out}");
    assert_eq!(out.matches("↶ moved from ").count(), 1, "{out}");

    let file = json_output("rs", &lhs, &rhs, &[]);
    assert_eq!(file["moves"].as_array().unwrap().len(), 1, "{file}");
    let unmoved: Vec<&str> = json_changes(&file)
        .into_iter()
        .filter(|c| c.get("move_id").is_none())
        .map(|c| c["content"].as_str().unwrap())
        .collect();
    assert_eq!(unmoved, vec!["pub"], "{file}");
    assert!(
        json_side_changes(&file, "rhs")
            .iter()
            .any(|c| c["move_id"] == 1 && c["content"] == "fn"),
        "{file}"
    );
    assert!(
        json_side_changes(&file, "rhs")
            .iter()
            .any(|c| c["move_id"] == 1 && c["content"] == "moved_function"),
        "{file}"
    );
}

#[test]
fn python_extract_block_into_helper() {
    let lhs = r#"def process_order(order, inventory):
    if order is None:
        raise ValueError("order is required")
    if not order.items:
        raise ValueError("order has no items")
    for item in order.items:
        if item.sku not in inventory:
            raise KeyError(item.sku)
    total = sum(item.price * item.quantity for item in order.items)
    order.total = round(total, 2)
    return order


def format_receipt(order, currency="EUR"):
    lines = [f"Order {order.identifier}"]
    for item in order.items:
        lines.append(f"{item.quantity} x {item.name}: {item.price:.2f} {currency}")
    lines.append(f"Total: {order.total:.2f} {currency}")
    return "\n".join(lines)
"#;
    let rhs = r#"def process_order(order, inventory):
    validate_order(order, inventory)
    total = sum(item.price * item.quantity for item in order.items)
    order.total = round(total, 2)
    return order


def validate_order(order, inventory):
    if order is None:
        raise ValueError("order is required")
    if not order.items:
        raise ValueError("order has no items")
    for item in order.items:
        if item.sku not in inventory:
            raise KeyError(item.sku)


def format_receipt(order, currency="EUR"):
    lines = [f"Order {order.identifier}"]
    for item in order.items:
        lines.append(f"{item.quantity} x {item.name}: {item.price:.2f} {currency}")
    lines.append(f"Total: {order.total:.2f} {currency}")
    return "\n".join(lines)
"#;

    let out = plain("py", lhs, rhs, &[]);
    assert_move_banners(&out);
    assert!(out.contains("↷ moved to lines 9-15 (#1)"), "{out}");
    assert!(out.contains("↶ moved from lines 2-8 (#1)"), "{out}");
}

#[test]
fn typescript_sibling_statements_moved() {
    let lhs = r#"export function buildReport(records: Entry[], title: string): string {
  const header = createHeader(records.length, `Quarterly report: ${title}`);
  const active = records.filter((entry) => entry.active && entry.amount > 0);
  const total = active.reduce((sum, entry) => sum + entry.amount, 0);
  const lines: string[] = [];
  for (const record of records) {
    const marker = record.active ? "*" : "-";
    lines.push(`${marker} ${record.name}: ${record.amount.toFixed(2)}`);
  }
  lines.sort((left, right) => left.localeCompare(right));
  const footer = renderFooter(lines.length, new Date().toISOString());
  return [header, ...lines, footer, String(total)].join("\n");
}
"#;
    let rhs = r#"export function buildReport(records: Entry[], title: string): string {
  const lines: string[] = [];
  for (const record of records) {
    const marker = record.active ? "*" : "-";
    lines.push(`${marker} ${record.name}: ${record.amount.toFixed(2)}`);
  }
  lines.sort((left, right) => left.localeCompare(right));
  const footer = renderFooter(lines.length, new Date().toISOString());
  const header = createHeader(records.length, `Quarterly report: ${title}`);
  const active = records.filter((entry) => entry.active && entry.amount > 0);
  const total = active.reduce((sum, entry) => sum + entry.amount, 0);
  return [header, ...lines, footer, String(total)].join("\n");
}
"#;

    let out = plain("ts", lhs, rhs, &[]);
    assert_move_banners(&out);
    assert!(out.contains("↷ moved to lines 9-11 (#1)"), "{out}");
    assert!(out.contains("↶ moved from lines 2-4 (#1)"), "{out}");
}

#[test]
fn go_reindented_move() {
    let lhs = "package main

import (
\t\"fmt\"
\t\"strings\"
)

func Collect(items []string) int {
\tcount := 0
\tfor _, item := range items {
\t\tif strings.HasPrefix(item, \"#\") {
\t\t\tcontinue
\t\t}
\t\tcount += len(strings.TrimSpace(item))
\t}
\treturn count
}

func Report(name string, values []int, enabled bool) {
\theader := fmt.Sprintf(\"report for %s with %d values\", name, len(values))
\tfmt.Println(header)
\tfor index, value := range values {
\t\tfmt.Printf(\"%d: %d\\n\", index, value*value)
\t}
\tif enabled {
\t\tfmt.Println(\"detailed mode enabled\")
\t}
}
";
    let rhs = "package main

import (
\t\"fmt\"
\t\"strings\"
)

func Collect(items []string) int {
\tcount := 0
\treturn count
}

func Report(name string, values []int, enabled bool) {
\theader := fmt.Sprintf(\"report for %s with %d values\", name, len(values))
\tfmt.Println(header)
\tfor index, value := range values {
\t\tfmt.Printf(\"%d: %d\\n\", index, value*value)
\t}
\tif enabled {
\t\tfmt.Println(\"detailed mode enabled\")
\t\tfor _, item := range items {
\t\t\tif strings.HasPrefix(item, \"#\") {
\t\t\t\tcontinue
\t\t\t}
\t\t\tcount += len(strings.TrimSpace(item))
\t\t}
\t}
}
";

    let out = plain("go", lhs, rhs, &[]);
    assert!(out.contains("↷ moved to lines 21-26 (#1)"), "{out}");
    assert!(out.contains("↶ moved from lines 10-15 (#1)"), "{out}");
    assert_eq!(out.matches("↷ moved to ").count(), 1, "{out}");
    assert_eq!(out.matches("↶ moved from ").count(), 1, "{out}");
    assert!(!out.contains(", edited"), "{out}");
}

#[test]
fn moved_comment_and_string_word_edit() {
    // Edit one word inside the `//` comment AND one word inside a string literal
    // to exercise both `MovedReplacedComment` and `MovedReplacedString`.
    let lhs = format!("{COMMENTED_RS}\n{UNCHANGED_RS}");
    let rhs = format!(
        "{UNCHANGED_RS}\n{}",
        COMMENTED_RS
            .replace("friendly", "concise")
            .replace("successfully", "cleanly")
    );

    for args in [
        &[][..],
        &["--display=inline"][..],
        &["--display=side-by-side-show-both"][..],
    ] {
        let out = plain("rs", &lhs, &rhs, args);
        assert!(
            out.contains("↷ moved to lines 20-28, edited (#1)"),
            "{args:?}:\n{out}"
        );
        assert!(
            out.contains("↶ moved from lines 1-9, edited (#1)"),
            "{args:?}:\n{out}"
        );
        assert_eq!(out.matches("↷ moved to ").count(), 1, "{args:?}:\n{out}");
        assert_eq!(out.matches("↶ moved from ").count(), 1, "{args:?}:\n{out}");

        let col = colored("rs", &lhs, &rhs, args);
        assert!(
            has_exact_styled_token(&col, "friendly", &["91", "3", "4"]),
            "removed comment word missing red+italic+underline ({args:?}):\n{col:?}"
        );
        assert!(
            has_exact_styled_token(&col, "concise", &["92", "3", "4"]),
            "added comment word missing green+italic+underline ({args:?}):\n{col:?}"
        );
        assert!(
            has_exact_styled_token(&col, "successfully", &["91", "4"]),
            "removed string word missing red+underline ({args:?}):\n{col:?}"
        );
        assert!(
            has_exact_styled_token(&col, "cleanly", &["92", "4"]),
            "added string word missing green+underline ({args:?}):\n{col:?}"
        );
        assert!(
            has_styled_token(&col, "Translate", &["96", "3"]),
            "unchanged moved comment word missing cyan+italic ({args:?}):\n{col:?}"
        );
        // `completed` appears only in the edited string literal of `COMMENTED_RS`.
        assert!(
            has_styled_token(&col, "completed", &["96"]),
            "unchanged moved string word missing cyan ({args:?}):\n{col:?}"
        );
    }

    let file = json_output("rs", &lhs, &rhs, &[]);
    assert_eq!(file["moves"].as_array().unwrap().len(), 1, "{file}");
    let all = json_changes(&file);
    for novel_word in ["friendly", "concise", "successfully", "cleanly"] {
        assert!(
            all.iter()
                .any(|c| c.get("move_id").is_none() && c["content"] == novel_word),
            "expected {novel_word:?} to have move_id=None:\n{file}"
        );
    }
    for moved_word in ["Translate", "status", "completed", "problems"] {
        assert!(
            all.iter().any(|c| c["move_id"] == 1
                && c["content"]
                    .as_str()
                    .is_some_and(|s| s.contains(moved_word))),
            "expected {moved_word:?} to have move_id=1:\n{file}"
        );
    }
}

#[test]
fn negative_copied_function_not_a_move() {
    let lhs = format!("{MOVED_RS}\n{UNCHANGED_RS}");
    let rhs = format!("{MOVED_RS}\n{UNCHANGED_RS}\n{MOVED_RS}");

    assert_no_move_banners(&plain("rs", &lhs, &rhs, &[]));
    let file = json_output("rs", &lhs, &rhs, &[]);
    assert!(file.get("moves").is_none(), "{file}");
}

#[test]
fn negative_in_place_edit_not_a_move() {
    let rewritten = r#"fn moved_function(values: &[i64]) -> i64 {
    values.iter().map(|value| value * 2 + 1).sum()
}
"#;
    let lhs = format!("{MOVED_RS}\n{UNCHANGED_RS}");
    let rhs = format!("{rewritten}\n{UNCHANGED_RS}");

    assert_no_move_banners(&plain("rs", &lhs, &rhs, &[]));
}

#[test]
fn negative_tiny_token_not_a_move() {
    let lhs = format!(
        "fn first_value() -> i32 {{\n    return 0;\n}}\n\n{UNCHANGED_RS}\nfn second_value() -> i32 {{\n    let fallback = 42;\n}}\n"
    );
    let rhs = format!(
        "fn first_value() -> i32 {{\n}}\n\n{UNCHANGED_RS}\nfn second_value() -> i32 {{\n    let fallback = 42;\n    return 0;\n}}\n"
    );

    assert_no_move_banners(&plain("rs", &lhs, &rhs, &[]));
}

#[test]
fn detect_moves_off_flag_and_env() {
    let (lhs, rhs) = moved_down(MOVED_RS);

    assert_move_banners(&plain("rs", &lhs, &rhs, &["--detect-moves=on"]));
    assert_no_move_banners(&plain("rs", &lhs, &rhs, &["--detect-moves=off"]));
    assert_no_move_banners(&success_stdout(run(
        "rs",
        &lhs,
        &rhs,
        &["--color=never"],
        &[("DFT_DETECT_MOVES", "off")],
    )));

    let file = json_output("rs", &lhs, &rhs, &["--detect-moves=off"]);
    assert!(file.get("moves").is_none(), "{file}");
    assert!(
        json_changes(&file)
            .iter()
            .all(|c| c.get("move_id").is_none()),
        "{file}"
    );

    let out = success_stdout(run(
        "rs",
        &lhs,
        &rhs,
        &["--display=json"],
        &[("DFT_UNSTABLE", "yes"), ("DFT_DETECT_MOVES", "off")],
    ));
    assert!(!out.contains("\"moves\""), "{out}");
}

#[test]
fn inline_display_mode_moves() {
    let (lhs, rhs) = moved_down(&edited_moved_rs());

    let out = plain("rs", &lhs, &rhs, &["--display=inline"]);
    assert!(out.contains("↷ moved to lines 20-27, edited (#1)"), "{out}");
    assert!(out.contains("↶ moved from lines 1-7, edited (#1)"), "{out}");
    assert_eq!(out.matches("↷ moved to ").count(), 1, "{out}");
    assert_eq!(out.matches("↶ moved from ").count(), 1, "{out}");

    // Verify inline banner column aligns with `fn moved_function` on the next line.
    let lines: Vec<&str> = out.lines().collect();
    let lhs_b = lines.iter().position(|l| l.contains("↷")).unwrap();
    let rhs_b = lines.iter().position(|l| l.contains("↶")).unwrap();
    assert_eq!(
        lines[lhs_b].find('↷'),
        lines[lhs_b + 1].find("fn moved_function"),
        "{out}"
    );
    assert_eq!(
        lines[rhs_b].find('↶'),
        lines[rhs_b + 1].find("fn moved_function"),
        "{out}"
    );

    let col = colored("rs", &lhs, &rhs, &["--display=inline"]);
    assert!(
        has_styled_token(&col, "moved_function", &["96"]),
        "moved code token not styled cyan in inline mode:\n{col:?}"
    );
    assert!(
        has_styled_token(&col, "↷ moved to", &["96", "3"]),
        "inline move banner not styled cyan+italic:\n{col:?}"
    );
    assert!(
        has_exact_styled_token(&col, "2", &["91"]),
        "removed edit token not styled red in inline mode:\n{col:?}"
    );
    assert!(
        has_exact_styled_token(&col, "3", &["92"]) && has_styled_token(&col, "-=", &["92"]),
        "added edit tokens not styled green in inline mode:\n{col:?}"
    );
}

#[test]
fn side_by_side_narrow_terminal_no_panic() {
    let lhs = format!("{COMMENTED_RS}\n{UNCHANGED_RS}");
    let rhs = format!(
        "{UNCHANGED_RS}\n{}",
        COMMENTED_RS.replace("friendly", "concise")
    );

    // Two-column narrow width (40): every non-header line fits <= 40 cols and
    // banners must wrap onto >= 2 lines while preserving full unwrapped text.
    for color in ["--color=never", "--color=always"] {
        let out = success_stdout(run(
            "rs",
            &lhs,
            &rhs,
            &[color, "--display=side-by-side-show-both"],
            &[("DFT_WIDTH", "40")],
        ));
        let plain = strip_ansi(&out);
        let lines: Vec<&str> = plain.lines().collect();
        for line in &lines {
            if !line.contains(" --- ") {
                assert!(
                    line.width() <= 40,
                    "overflow at width 40 ({color}): {line:?}\n{plain}"
                );
            }
        }
        let b = lines.iter().position(|l| l.contains("↷")).unwrap();
        assert!(
            !lines[b + 1].contains("fn describe_status"),
            "expected wrapped banner in two-column width 40 ({color}):\n{plain}"
        );
        let unwrapped: String = plain.split_whitespace().collect();
        assert!(
            unwrapped.contains("↷movedtolines20-28,edited(#1)"),
            "{plain}"
        );
        assert!(
            unwrapped.contains("↶movedfromlines1-9,edited(#1)"),
            "{plain}"
        );
    }

    // Single-column narrow width (24): banner + continuation lines fit <= 24 cols.
    let sc = success_stdout(run(
        "rs",
        &lhs,
        &rhs,
        &["--color=never"],
        &[("DFT_WIDTH", "24")],
    ));
    let sc_lines: Vec<&str> = sc.lines().collect();
    let b = sc_lines.iter().position(|l| l.contains("↷")).unwrap();
    let mut k = b;
    while k < sc_lines.len() && !sc_lines[k].contains("fn describe_status") {
        assert!(
            sc_lines[k].width() <= 24,
            "single-column banner overflow: {:?}\n{sc}",
            sc_lines[k]
        );
        k += 1;
    }
    assert!(k - b >= 2, "expected single-column banner to wrap:\n{sc}");
}

#[test]
fn exit_code_nonzero_for_pure_move() {
    let (lhs, rhs) = moved_down(MOVED_RS);

    let output = run("rs", &lhs, &rhs, &["--exit-code", "--color=never"], &[]);
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_move_banners(&stdout);
    assert!(!stdout.contains(", edited"), "{stdout}");

    let output = run("rs", &lhs, &lhs, &["--exit-code", "--color=never"], &[]);
    assert_eq!(output.status.code(), Some(0));
}

#[test]
fn json_output_move_schema_and_ranges() {
    let (lhs, rhs) = moved_down(MOVED_RS);
    let lhs_start = line_of(&lhs, "fn moved_function") - 1;
    let rhs_start = line_of(&rhs, "fn moved_function") - 1;

    let file = json_output("rs", &lhs, &rhs, &[]);
    assert_eq!(
        file["moves"],
        json!([{
            "id": 1,
            "edited": false,
            "lhs": { "start": lhs_start, "end": lhs_start + 6 },
            "rhs": { "start": rhs_start, "end": rhs_start + 6 },
        }]),
        "{file}"
    );
    let lhs_changes = json_side_changes(&file, "lhs");
    let rhs_changes = json_side_changes(&file, "rhs");
    assert!(!lhs_changes.is_empty() && !rhs_changes.is_empty(), "{file}");
    assert!(lhs_changes.iter().all(|c| c["move_id"] == 1), "{file}");
    assert!(rhs_changes.iter().all(|c| c["move_id"] == 1), "{file}");

    let (lhs, rhs) = moved_down(&edited_moved_rs());
    let rhs_start = line_of(&rhs, "fn moved_function") - 1;
    let file = json_output("rs", &lhs, &rhs, &[]);
    assert_eq!(
        file["moves"],
        json!([{
            "id": 1,
            "edited": true,
            "lhs": { "start": lhs_start, "end": lhs_start + 6 },
            "rhs": { "start": rhs_start, "end": rhs_start + 7 },
        }]),
        "{file}"
    );
    let lhs_unmoved: Vec<&str> = json_side_changes(&file, "lhs")
        .into_iter()
        .filter(|c| c.get("move_id").is_none())
        .map(|c| c["content"].as_str().unwrap())
        .collect();
    let rhs_unmoved: Vec<&str> = json_side_changes(&file, "rhs")
        .into_iter()
        .filter(|c| c.get("move_id").is_none())
        .map(|c| c["content"].as_str().unwrap())
        .collect();
    assert_eq!(lhs_unmoved, vec!["2"], "{file}");
    assert_eq!(rhs_unmoved, vec!["3", "total", "-=", "1", ";"], "{file}");
    assert!(
        json_changes(&file).iter().any(|c| c["move_id"] == 1),
        "{file}"
    );

    let rhs = MOVED_RS.replace("value * 2 + 1", "value * 2 + 7");
    let file = json_output("rs", MOVED_RS, &rhs, &[]);
    assert_eq!(file["status"], "changed", "{file}");
    assert!(file.get("moves").is_none(), "{file}");
    assert!(
        json_changes(&file)
            .iter()
            .all(|c| c.get("move_id").is_none()),
        "{file}"
    );
}

#[test]
fn sample_files_slow_and_javascript_real_world() {
    let out = success_stdout(run_paths(
        "sample_files/slow_1.rs",
        "sample_files/slow_2.rs",
        &["--color=never"],
        &[],
    ));
    assert!(out.contains("↷ moved to lines 357-360 (#1)"), "{out}");
    assert!(out.contains("↶ moved from lines 17-20 (#1)"), "{out}");
    assert_eq!(out.matches("↷ moved to ").count(), 1, "{out}");
    assert_eq!(out.matches("↶ moved from ").count(), 1, "{out}");

    for (lhs, rhs) in [
        ("sample_files/load_1.js", "sample_files/load_2.js"),
        (
            "sample_files/whitespace_1.tsx",
            "sample_files/whitespace_2.tsx",
        ),
        ("sample_files/julia_1.jl", "sample_files/julia_2.jl"),
    ] {
        let out = success_stdout(run_paths(lhs, rhs, &["--color=never"], &[]));
        assert_no_move_banners(&out);
    }

    let css = success_stdout(run_paths(
        "sample_files/css_1.css",
        "sample_files/css_2.css",
        &["--color=never"],
        &[],
    ));
    assert!(css.contains("↷ moved to lines 7-10, edited (#1)"), "{css}");
    assert!(css.contains("↶ moved from lines 3-5, edited (#1)"), "{css}");
    assert_eq!(css.matches("↷ moved to ").count(), 1, "{css}");
    assert_eq!(css.matches("↶ moved from ").count(), 1, "{css}");
}

#[test]
fn python_all_edited_three_way_swap_no_symmetry_panic() {
    let lhs = "\
def alpha(x):
    result = x * 2
    return result

def beta(items):
    total = 0
    for item in items:
        total += item
    return total

def gamma(a, b):
    if a > b:
        return a - b
    return b - a
";
    let rhs = "\
def gamma(a, b):
    if a > b:
        return a - b
    if a == b:
        return 1
    return b - a

def alpha(x):
    result = x * 3
    return result

def beta(items):
    total = 1
    for item in items:
        total += item
    return total
";

    let out = plain("py", lhs, rhs, &[]);
    assert!(out.contains("↷ moved to lines 1-6, edited (#1)"), "{out}");
    assert!(
        out.contains("↶ moved from lines 11-14, edited (#1)"),
        "{out}"
    );
    assert_eq!(out.matches("↷ moved to ").count(), 1, "{out}");
    assert_eq!(out.matches("↶ moved from ").count(), 1, "{out}");
}

#[test]
fn copy_and_edit_original_not_a_move() {
    let edited = MOVED_RS
        .replace("value * 2 + 1", "value * 5 + 9")
        .replace("let mut total = 0;", "let mut total = 10;");
    let lhs = format!("{MOVED_RS}\n{UNCHANGED_RS}");
    let rhs = format!("{edited}\n{UNCHANGED_RS}\n{MOVED_RS}");

    let out = plain("rs", &lhs, &rhs, &[]);
    assert_no_move_banners(&out);
    let file = json_output("rs", &lhs, &rhs, &[]);
    assert!(file.get("moves").is_none(), "{file}");
}

#[test]
fn out_of_order_hunks_context_zero_and_json_no_panic() {
    // Two unchanged anchors surrounding a two-sided novel gap with an extra blank
    // line on LHS forces out-of-order hunks under `--context=0` and JSON (the
    // LHS hunk advances alignment past the RHS hunk's start row), exercising
    // out-of-order hunk resolution without panicking or dropping chunks.
    let anchor_a = r#"fn anchor_a(name: &str, count: usize) -> String {
    let mut parts = Vec::new();
    for index in 0..count {
        parts.push(format!("{}-{}", name, index));
    }
    parts.join(",").to_uppercase()
}
"#;
    let anchor_b = r#"fn anchor_b(items: &[u32]) -> Option<u32> {
    let mut best = None;
    for item in items {
        if best.map_or(true, |b| *item > b) {
            best = Some(*item);
        }
    }
    best
}
"#;
    let f1 = r#"fn compute_product(items: &[i64]) -> i64 {
    let mut prod = 1;
    for x in items {
        prod *= x + 3;
    }
    prod
}
"#;
    let f2 = r#"fn format_status(flag: bool) -> &'static str {
    if flag {
        "enabled"
    } else {
        "disabled"
    }
}
"#;
    let f2_edited = f2.replace("\"disabled\"", "\"paused\"");
    let lhs = format!("{f1}\n{anchor_a}\n\n{f2}\n{anchor_b}");
    let rhs = format!("{anchor_a}\n{f1}\n{anchor_b}\n{f2_edited}");

    for args in [&["--context=0"][..], &[][..]] {
        let out = plain("rs", &lhs, &rhs, args);
        assert!(
            out.contains("↷ moved to lines 9-15 (#1)"),
            "{args:?}:\n{out}"
        );
        assert!(
            out.contains("↶ moved from lines 1-7 (#1)"),
            "{args:?}:\n{out}"
        );
        assert!(
            out.contains("↷ moved to lines 27-33, edited (#2)"),
            "{args:?}:\n{out}"
        );
        assert!(
            out.contains("↶ moved from lines 18-24, edited (#2)"),
            "{args:?}:\n{out}"
        );
        assert_eq!(out.matches("↷ moved to ").count(), 2, "{args:?}:\n{out}");
        assert_eq!(out.matches("↶ moved from ").count(), 2, "{args:?}:\n{out}");
    }

    let file = json_output("rs", &lhs, &rhs, &[]);
    assert_eq!(
        file["moves"],
        json!([
            {"id": 1, "edited": false, "lhs": {"start": 0, "end": 6}, "rhs": {"start": 8, "end": 14}},
            {"id": 2, "edited": true, "lhs": {"start": 17, "end": 23}, "rhs": {"start": 26, "end": 32}},
        ]),
        "{file}"
    );
    let chunks = file["chunks"].as_array().unwrap();
    assert_eq!(chunks.len(), 4, "{file}");
    assert!(
        chunks.iter().all(|c| !c.as_array().unwrap().is_empty()),
        "{file}"
    );
    let fallback_chunk = chunks[2].as_array().unwrap();
    assert_eq!(fallback_chunk.len(), 7, "{file}");
    assert_eq!(fallback_chunk[0]["rhs"]["line_number"], 8, "{file}");
    assert_eq!(
        fallback_chunk.last().unwrap()["rhs"]["line_number"],
        14,
        "{file}"
    );
    assert!(
        fallback_chunk[0]["rhs"]["changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["move_id"] == 1 && c["content"] == "compute_product"),
        "{file}"
    );
    let rhs_changes = json_side_changes(&file, "rhs");
    assert!(
        rhs_changes
            .iter()
            .any(|c| c["move_id"] == 1 && c["content"] == "compute_product"),
        "{file}"
    );
    assert!(
        rhs_changes
            .iter()
            .any(|c| c["move_id"] == 2 && c["content"] == "format_status"),
        "{file}"
    );
    assert!(
        rhs_changes
            .iter()
            .any(|c| c.get("move_id").is_none() && c["content"] == "\"paused\""),
        "{file}"
    );
}

#[test]
fn light_background_move_colors() {
    let (lhs, rhs) = moved_down(MOVED_RS);
    let light = colored("rs", &lhs, &rhs, &["--background=light"]);
    // Light background uses normal cyan (SGR 36), never bright cyan (96),
    // on both move banners and moved code tokens.
    assert!(
        !has_sgr(&light, &["96"]),
        "unexpected bright cyan in light mode:\n{light:?}"
    );
    assert!(
        has_styled_token(&light, "↷ moved to", &["36", "3"]),
        "missing light cyan+italic banner:\n{light:?}"
    );
    assert!(
        has_styled_token(&light, "moved_function", &["36"]),
        "missing light cyan on moved code token:\n{light:?}"
    );
    assert_move_banners(&strip_ansi(&light));

    let dark = colored("rs", &lhs, &rhs, &["--background=dark"]);
    assert!(
        !has_sgr(&dark, &["36"]),
        "unexpected normal cyan in dark mode:\n{dark:?}"
    );
    assert!(
        has_styled_token(&dark, "moved_function", &["96"]),
        "missing dark bright-cyan on moved code token:\n{dark:?}"
    );
}

#[test]
fn move_spanning_multiple_hunks_announced_once() {
    // A long run of blank lines inside a moved function splits each side's
    // moved body across separate hunks (2 on LHS + 2 on RHS = 4 total); the
    // banner must still appear only once per side across hunks.
    let split_fn = "fn big_moved(items: &[i64]) -> i64 {\n    let mut total = items.len() as i64;\n\n\n\n\n\n\n\n\n    total += 1;\n    total\n}\n";
    let lhs = format!("{split_fn}\n{UNCHANGED_RS}");
    let rhs = format!("{UNCHANGED_RS}\n{split_fn}");

    for args in [&[][..], &["--display=inline"][..], &["--context=0"][..]] {
        let out = plain("rs", &lhs, &rhs, args);
        assert!(
            out.contains(" --- 1/4 --- ") && out.contains(" --- 4/4 --- "),
            "expected 4 hunks (2 per side) for {args:?}:\n{out}"
        );
        let hunks: Vec<&str> = out.split(" --- Rust").collect();
        assert_eq!(
            hunks.len(),
            5,
            "expected 4 hunk headers for {args:?}:\n{out}"
        );
        assert!(
            hunks[1].contains("fn big_moved") && !hunks[1].contains("total += 1;"),
            "{out}"
        );
        assert!(
            hunks[2].contains("total += 1;") && !hunks[2].contains("fn big_moved"),
            "{out}"
        );
        assert!(
            hunks[3].contains("fn big_moved") && !hunks[3].contains("total += 1;"),
            "{out}"
        );
        assert!(
            hunks[4].contains("total += 1;") && !hunks[4].contains("fn big_moved"),
            "{out}"
        );
        assert_eq!(out.matches("↷ moved to ").count(), 1, "{args:?}:\n{out}");
        assert_eq!(out.matches("↶ moved from ").count(), 1, "{args:?}:\n{out}");
    }
}
