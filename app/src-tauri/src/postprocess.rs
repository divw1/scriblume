//! Turns raw OCR text into the output file. Pure: no I/O.

use unicode_properties::{GeneralCategory, GeneralCategoryGroup, UnicodeGeneralCategory};

/// Joins lines that the handwriting broke mid-sentence, leaving list items, headers and blank
/// lines alone. Ported from the retired Python CLI's `merge_lines_into_sentences()`, quirks
/// included: "10. ten" is not a numbered item, and a capitalised next line is still merged.
/// `tests/fixtures/postprocess.json` holds the expected behaviour; edit it by hand to change it.
pub fn merge_lines(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut sentence: Vec<&str> = Vec::new();
    for line in text.split('\n') {
        let line = line.trim_matches(is_py_space);
        if line.is_empty() {
            flush(&mut out, &mut sentence);
            out.push(String::new());
        } else if starts_own_line(line) {
            flush(&mut out, &mut sentence);
            out.push(line.to_string());
        } else {
            sentence.push(line);
            if line.ends_with(['.', '!', '?', ':', ';']) {
                flush(&mut out, &mut sentence);
            }
        }
    }
    flush(&mut out, &mut sentence);
    out.join("\n")
}

/// Marks the lines of raw OCR text that are `printed` (the model's list, one per line), so that
/// `merge_lines` leaves them alone. A line that is all printed becomes a heading. One that only
/// starts with printed text is a label with its value. Plain text only gets blank lines around them.
pub fn mark_printed(text: &str, printed: &str, format: Format) -> String {
    let mut items: Vec<&str> = printed
        .lines()
        .map(|item| {
            item.trim_start_matches(|c| is_py_space(c) || matches!(c, '-' | '•' | '*' | '#'))
                .trim_end_matches(|c| is_py_space(c) || c == ':')
        })
        .filter(|item| {
            let sentence = item.ends_with(['.', ',', ';']);
            *item != "NONE" && !sentence && item.chars().any(char::is_alphanumeric)
        })
        .collect();
    // Longest first, so that "Date" can't take the line of "Date of birth".
    items.sort_by_key(|item| std::cmp::Reverse(item.len()));

    let lines: Vec<&str> = text.lines().map(|l| l.trim_matches(is_py_space)).collect();
    // How much of each line is printed, in bytes. Each item marks one line.
    let mut marked: Vec<Option<usize>> = vec![None; lines.len()];
    for item in items {
        let find = |matches: &dyn Fn(&str) -> bool| {
            (0..lines.len()).find(|&i| marked[i].is_none() && matches(lines[i]))
        };
        let labels = |line: &str| {
            line.strip_prefix(item)
                .is_some_and(|value| value.starts_with(|c| is_py_space(c) || c == ':'))
        };
        if let Some(i) = find(&|line| line == item).or_else(|| find(&labels)) {
            marked[i] = Some(item.len());
        }
    }

    let mut out: Vec<String> = Vec::new();
    let mut after_marked = false;
    for (line, mark) in lines.into_iter().zip(marked) {
        let gap = (mark.is_some() || after_marked) && !line.is_empty();
        if gap && out.last().is_some_and(|last| !last.is_empty()) {
            out.push(String::new());
        }
        after_marked = mark.is_some();
        out.push(match mark {
            Some(length) if format == Format::Markdown => match line.split_at(length) {
                (heading, "") => format!("## {heading}"),
                (label, value) => format!("**{label}**{value}"),
            },
            _ => line.to_owned(),
        });
    }
    out.join("\n")
}

fn flush(out: &mut Vec<String>, sentence: &mut Vec<&str>) {
    if !sentence.is_empty() {
        out.push(sentence.join(" "));
        sentence.clear();
    }
}

/// List items, headers, arrows and circled numbers, which are never merged.
fn starts_own_line(line: &str) -> bool {
    let mut chars = line.chars();
    let (Some(first), second, third) = (chars.next(), chars.next(), chars.next()) else {
        return false;
    };
    let marker = matches!(first, '#' | '-' | '*' | '•' | '→');
    let numbered = is_py_digit(first) && matches!(second, Some('.' | ')'));
    let lettered = is_py_alpha(first) && matches!(second, Some('.' | ')')) && third == Some(' ');
    let circled = ('\u{2460}'..='\u{2473}').contains(&first); // ①–⑳
    marker || numbered || lettered || circled
}

// Python's character classes, which differ from Rust's std ones (`char::is_whitespace`,
// `is_numeric`, `is_alphabetic` all accept more). The fixtures cover the differences.

/// `str.isspace()`: Unicode White_Space plus the ASCII separators U+001C–U+001F.
fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `str.isalpha()`: general category L*. Rust's `is_alphabetic` adds marks, letter numbers (Ⅳ)
/// and symbols like ⓐ.
fn is_py_alpha(c: char) -> bool {
    c.general_category_group() == GeneralCategoryGroup::Letter
}

/// `str.isdigit()`: decimal digits (Nd) plus the characters with Numeric_Type=Digit, listed in
/// `DIGIT_NOT_ND`. Rust's `is_numeric` adds fractions, Roman numerals and the like.
fn is_py_digit(c: char) -> bool {
    c.general_category() == GeneralCategory::DecimalNumber
        || DIGIT_NOT_ND.iter().any(|r| r.contains(&c))
}

/// Numeric_Type=Digit characters outside Nd (superscripts, circled digits, …), from Python 3.12.
const DIGIT_NOT_ND: [std::ops::RangeInclusive<char>; 20] = [
    '\u{b2}'..='\u{b3}',
    '\u{b9}'..='\u{b9}',
    '\u{1369}'..='\u{1371}',
    '\u{19da}'..='\u{19da}',
    '\u{2070}'..='\u{2070}',
    '\u{2074}'..='\u{2079}',
    '\u{2080}'..='\u{2089}',
    '\u{2460}'..='\u{2468}',
    '\u{2474}'..='\u{247c}',
    '\u{2488}'..='\u{2490}',
    '\u{24ea}'..='\u{24ea}',
    '\u{24f5}'..='\u{24fd}',
    '\u{24ff}'..='\u{24ff}',
    '\u{2776}'..='\u{277e}',
    '\u{2780}'..='\u{2788}',
    '\u{278a}'..='\u{2792}',
    '\u{10a40}'..='\u{10a43}',
    '\u{10e60}'..='\u{10e68}',
    '\u{11052}'..='\u{1105a}',
    '\u{1f100}'..='\u{1f10a}',
];

/// One page's OCR result.
pub enum PageText {
    /// Text that has already been through `merge_lines` (and maybe edited by the user).
    Done(String),
    Failed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum Format {
    Markdown,
    Text,
}

pub struct OutputOptions {
    pub format: Format,
    /// YAML frontmatter and a title heading. Markdown only.
    pub frontmatter: bool,
}

pub struct Meta {
    /// The PDF's file name without extension.
    pub title: String,
    /// The PDF's file name.
    pub source: String,
    /// `YYYY-MM-DD`.
    pub created: String,
    /// The model that did the OCR.
    pub ocr_method: String,
}

/// Builds the output file from the pages, laid out as the old Python CLI did. Page text is used as is:
/// merging happens once per page, before this, so the user's edits are not merged again. Only its
/// headings go one level down when there are page headings above them.
///
/// One deliberate difference from the old CLI besides `tags` and `ocr_method`: frontmatter values are
/// quoted, so file names like `Meeting: plan` or `#ideas` still give valid YAML.
pub fn assemble(pages: &[PageText], opts: &OutputOptions, meta: &Meta) -> String {
    let several = pages.len() > 1;
    let body = pages
        .iter()
        .enumerate()
        .map(|(i, page)| {
            let n = i + 1;
            let text = match page {
                PageText::Done(text) => text.clone(),
                PageText::Failed => format!("<!-- page {n}: OCR failed -->"),
            };
            match opts.format {
                Format::Markdown if several => {
                    let lines = text.split('\n').map(|line| {
                        let heading = line.trim_start_matches('#').starts_with(' ');
                        let deeper = if heading && line.starts_with('#') {
                            "#"
                        } else {
                            ""
                        };
                        format!("{deeper}{line}")
                    });
                    let text = lines.collect::<Vec<_>>().join("\n");
                    format!("## Page {n}\n\n{text}")
                }
                Format::Markdown => text,
                Format::Text => format!("--- Page {n} ---\n{text}"),
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n");

    if opts.format == Format::Markdown && opts.frontmatter {
        let Meta {
            title,
            source,
            created,
            ocr_method,
        } = meta;
        format!(
            "---\ntitle: {}\nsource: {}\ncreated: {created}\n\
             tags: [handwritten, ocr]\nocr_method: {}\n---\n\n\
             # {title}\n\n{body}",
            yaml_string(title),
            yaml_string(source),
            yaml_string(ocr_method),
        )
    } else {
        body
    }
}

/// A YAML double-quoted scalar, so any file name reads back as the same string.
fn yaml_string(s: &str) -> String {
    let mut out = String::from('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_lines_matches_fixtures() {
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/postprocess.json")).unwrap();
        let mut failures = Vec::new();
        for case in fixtures.as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let got = merge_lines(case["input"].as_str().unwrap());
            let want = case["expected"].as_str().unwrap();
            if got != want {
                failures.push(format!("{name}:\n  want {want:?}\n  got  {got:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn printed_lines_become_headings_and_labels() {
        let text = "Date 1.2.2026\nMood: 5 / 5\n\nGrateful for\n\nBest thing\na walk in\nthe park\n\
            Notes\nNotes from the call";
        let printed = "- Date\nMood\n/\nGrateful for\nBest thing\nNotes\nOther";
        let marked = |format| merge_lines(&mark_printed(text, printed, format));
        assert_eq!(
            marked(Format::Markdown),
            "**Date** 1.2.2026\n\n**Mood**: 5 / 5\n\n## Grateful for\n\n## Best thing\n\n\
             a walk in the park\n\n## Notes\n\nNotes from the call"
        );
        assert_eq!(
            marked(Format::Text),
            "Date 1.2.2026\n\nMood: 5 / 5\n\nGrateful for\n\nBest thing\n\n\
             a walk in the park\n\nNotes\n\nNotes from the call"
        );
    }

    #[test]
    fn each_printed_item_marks_one_line() {
        for (text, printed, expected) in [
            (
                "Date of birth 1.1.\nDate 2.2.",
                "Date\nDate of birth",
                "**Date of birth** 1.1.\n\n**Date** 2.2.",
            ),
            (
                "To do call\nTo do write\nTo do",
                "To do\nTo do\nTo do",
                "**To do** call\n\n**To do** write\n\n## To do",
            ),
            ("Work\n\n- gym\nWork", "Work", "## Work\n\n- gym\nWork"),
            (
                "Date:1.2.\nMood:",
                "Date:\nMood:",
                "**Date**:1.2.\n\n**Mood**:",
            ),
        ] {
            assert_eq!(mark_printed(text, printed, Format::Markdown), expected);
        }
    }

    #[test]
    fn other_lines_stay_as_they_are() {
        let text = "Dates are nice\n\n\nWrite three things.\nNONE";
        for printed in [
            "",
            "NONE",
            "Date",
            "Write three things.",
            "Dates are nice, really",
        ] {
            assert_eq!(mark_printed(text, printed, Format::Markdown), text);
        }
    }

    #[test]
    fn headings_go_below_page_headings() {
        let page = "## Plan\n\nGo. #tag\n#tag\n\n### Notes";
        assert_eq!(run(&[done(page)], Format::Markdown, false), page);
        assert_eq!(
            run(&[done(page), done("Two.")], Format::Markdown, false),
            "## Page 1\n\n### Plan\n\nGo. #tag\n#tag\n\n#### Notes\n\n## Page 2\n\nTwo."
        );
    }

    fn meta() -> Meta {
        Meta {
            title: "Notes".into(),
            source: "Notes.pdf".into(),
            created: "2026-12-20".into(),
            ocr_method: "qwen3-vl:8b-instruct".into(),
        }
    }

    fn run(pages: &[PageText], format: Format, frontmatter: bool) -> String {
        assemble(
            pages,
            &OutputOptions {
                format,
                frontmatter,
            },
            &meta(),
        )
    }

    fn done(text: &str) -> PageText {
        PageText::Done(text.into())
    }

    const FRONTMATTER: &str = "---\ntitle: \"Notes\"\nsource: \"Notes.pdf\"\ncreated: 2026-12-20\n\
        tags: [handwritten, ocr]\nocr_method: \"qwen3-vl:8b-instruct\"\n---\n\n# Notes\n\n";

    #[test]
    fn markdown_one_page_has_frontmatter_and_no_page_header() {
        let got = run(&[done("Hello.")], Format::Markdown, true);
        assert_eq!(got, format!("{FRONTMATTER}Hello."));
    }

    #[test]
    fn frontmatter_values_are_quoted_and_escaped() {
        let meta = Meta {
            title: "#Meeting: \"Q1\" \\ plan\n".into(),
            source: "[draft].pdf".into(),
            ..meta()
        };
        let opts = OutputOptions {
            format: Format::Markdown,
            frontmatter: true,
        };
        let got = assemble(&[done("Hi.")], &opts, &meta);
        assert!(
            got.contains("\ntitle: \"#Meeting: \\\"Q1\\\" \\\\ plan\\u000a\"\n"),
            "{got}"
        );
        assert!(got.contains("\nsource: \"[draft].pdf\"\n"), "{got}");
    }

    #[test]
    fn markdown_several_pages_get_page_headers() {
        let got = run(&[done("One."), done("Two.")], Format::Markdown, true);
        assert_eq!(
            got,
            format!("{FRONTMATTER}## Page 1\n\nOne.\n\n## Page 2\n\nTwo.")
        );
    }

    #[test]
    fn markdown_without_frontmatter_is_just_the_body() {
        assert_eq!(run(&[done("Hello.")], Format::Markdown, false), "Hello.");
        assert_eq!(
            run(&[done("One."), done("Two.")], Format::Markdown, false),
            "## Page 1\n\nOne.\n\n## Page 2\n\nTwo."
        );
    }

    #[test]
    fn text_uses_separators_and_ignores_frontmatter() {
        assert_eq!(
            run(&[done("One."), done("Two.")], Format::Text, true),
            "--- Page 1 ---\nOne.\n\n--- Page 2 ---\nTwo."
        );
        assert_eq!(
            run(&[done("Hello.")], Format::Text, true),
            "--- Page 1 ---\nHello."
        );
    }

    #[test]
    fn failed_page_leaves_a_marker() {
        assert_eq!(
            run(&[done("One."), PageText::Failed], Format::Markdown, false),
            "## Page 1\n\nOne.\n\n## Page 2\n\n<!-- page 2: OCR failed -->"
        );
        assert_eq!(
            run(&[PageText::Failed], Format::Markdown, true),
            format!("{FRONTMATTER}<!-- page 1: OCR failed -->")
        );
        assert_eq!(
            run(&[PageText::Failed, done("Two.")], Format::Text, false),
            "--- Page 1 ---\n<!-- page 1: OCR failed -->\n\n--- Page 2 ---\nTwo."
        );
    }
}
