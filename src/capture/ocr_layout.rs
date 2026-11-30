#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Language {
    SimplifiedChinese,
    English,
}

pub(super) fn language_rank(tag: &str) -> Option<(Language, u8)> {
    let tag = tag.to_ascii_lowercase();
    match tag.as_str() {
        "zh-hans-cn" | "zh-cn" => Some((Language::SimplifiedChinese, 0)),
        "zh-hans" => Some((Language::SimplifiedChinese, 1)),
        "zh-sg" => Some((Language::SimplifiedChinese, 2)),
        "en-us" => Some((Language::English, 0)),
        "en" => Some((Language::English, 1)),
        tag if tag.starts_with("zh-hans-") => Some((Language::SimplifiedChinese, 2)),
        tag if tag.starts_with("en-") => Some((Language::English, 2)),
        _ => None,
    }
}

pub(super) fn fit_dimensions(width: usize, height: usize, maximum: usize) -> (usize, usize) {
    let longest = width.max(height);
    if longest <= maximum {
        (width, height)
    } else {
        (
            (width * maximum / longest).max(1),
            (height * maximum / longest).max(1),
        )
    }
}

#[derive(Clone, Copy)]
pub(super) struct Bounds {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

pub(super) struct Line {
    pub text: String,
    pub bounds: Option<Bounds>,
}

fn same_line(first: &Line, second: &Line) -> bool {
    let (Some(a), Some(b)) = (first.bounds, second.bounds) else {
        return first.text == second.text;
    };
    let height = (a.bottom - a.top).min(b.bottom - b.top);
    let width = (a.right - a.left).min(b.right - b.left);
    let overlap_y = a.bottom.min(b.bottom) - a.top.max(b.top);
    let overlap_x = a.right.min(b.right) - a.left.max(b.left);
    height > 0.0 && width > 0.0 && overlap_y >= 0.5 * height && overlap_x >= 0.5 * width
}

fn contains_han(text: &str) -> bool {
    text.chars().any(|character| {
        matches!(character, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{323af}')
    })
}

pub(super) fn merge_lines(chinese: Vec<Line>, english: Vec<Line>) -> Vec<Line> {
    let mut chinese: Vec<_> = chinese
        .into_iter()
        .filter(|line| {
            contains_han(&line.text) || !english.iter().any(|other| same_line(line, other))
        })
        .collect();
    let english = english
        .into_iter()
        .filter(|line| {
            !chinese
                .iter()
                .any(|other| contains_han(&other.text) && same_line(other, line))
        })
        .collect::<Vec<_>>();
    chinese.extend(english);
    chinese.sort_by(|a, b| match (a.bounds, b.bounds) {
        (Some(a), Some(b)) => a.top.total_cmp(&b.top).then(a.left.total_cmp(&b.left)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    chinese
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_windows_language_variants() {
        assert_eq!(
            language_rank("zh-Hans-SG"),
            Some((Language::SimplifiedChinese, 2))
        );
        assert_eq!(language_rank("en-GB"), Some((Language::English, 2)));
        assert_eq!(language_rank("zh-Hant-TW"), None);
    }

    #[test]
    fn preserves_shape_when_a_large_window_exceeds_the_ocr_limit() {
        assert_eq!(fit_dimensions(5120, 2880, 4096), (4096, 2304));
        assert_eq!(fit_dimensions(1, 8192, 4096), (1, 4096));
        assert_eq!(fit_dimensions(800, 600, 4096), (800, 600));
    }

    #[test]
    fn combines_bilingual_results_without_dropping_another_column() {
        let line = |text: &str, x: f32, y: f32, w: f32| Line {
            text: text.to_owned(),
            bounds: Some(Bounds {
                left: x,
                top: y,
                right: x + w,
                bottom: y + 18.0,
            }),
        };
        let chinese = vec![
            line("项目 ScreenTrace", 0.0, 0.0, 150.0),
            line("Status Surnmary", 0.0, 28.0, 138.0),
        ];
        let english = vec![
            line("J5 ScreenTrace", 4.0, 1.0, 142.0),
            line("Next Steps", 240.0, 2.0, 100.0),
            line("Status Summary", 0.0, 29.0, 142.0),
        ];
        let merged: Vec<_> = merge_lines(chinese, english)
            .into_iter()
            .map(|line| line.text)
            .collect();
        assert_eq!(merged, ["项目 ScreenTrace", "Next Steps", "Status Summary"]);
    }
}
