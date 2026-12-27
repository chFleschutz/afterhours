//! What people and sessions say on a PR, short enough to read it in the window.

/// How much of a text is kept, in characters.
const LONGEST: usize = 600;

/// Something said on an open PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remark {
    /// The file a review thread is about. A plain comment and a review as a whole have none.
    pub path: Option<String>,
    /// Login of the author (`ghost` for a deleted account). Sessions post as the owner.
    pub author: String,
    /// The beginning of the text, as GitHub shows it (Markdown).
    pub text: String,
    pub url: String,
}

/// The beginning of `text` as GitHub shows it: without HTML comments, and cut after a whole word.
pub(super) fn beginning(text: &str) -> String {
    let text = shown(text);
    let text = text.trim();
    let Some((end, next)) = text.char_indices().nth(LONGEST) else {
        return text.to_owned();
    };
    let cut = &text[..end];
    let word = match next.is_whitespace() {
        true => None,
        false => cut.rfind(char::is_whitespace),
    };
    format!("{}…", cut[..word.unwrap_or(end)].trim_end())
}

/// `text` without its HTML comments. One inside code is code, and one without an end is text.
fn shown(text: &str) -> String {
    let mut shown = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(['`', '<']) {
        shown.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            let Some(end) = comment.find("-->") else {
                break;
            };
            rest = &comment[end + "-->".len()..];
            continue;
        }
        let end = match rest.starts_with('`') {
            true => code(rest),
            false => "<".len(),
        };
        shown.push_str(&rest[..end]);
        rest = &rest[end..];
    }
    shown.push_str(rest);
    shown
}

/// How far the code goes that `text` begins with: to the next run of as many backticks. Where
/// none follows, the backticks are only themselves.
fn code(text: &str) -> usize {
    let ticks = |text: &str| text.len() - text.trim_start_matches('`').len();
    let open = ticks(text);
    let mut at = open;
    while let Some(next) = text[at..].find('`') {
        at += next;
        let close = ticks(&text[at..]);
        at += close;
        if close == open {
            return at;
        }
    }
    open
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin;

    #[test]
    fn a_text_is_shown_without_its_comments() {
        let marked = format!("The lock is held.\r\n\r\n{}", plugin::MARK);
        for (text, shown) in [
            (marked.as_str(), "The lock is held."),
            ("<!-- for\nmachines -->\nRead this", "Read this"),
            ("a <!-- x --> b <!-- y -->c", "a  b c"),
            // The text of a finding about such a comment.
            ("Write `<!-- x -->` here", "Write `<!-- x -->` here"),
            (
                "```html\n<!-- x -->\n```\n<!-- y -->",
                "```html\n<!-- x -->\n```",
            ),
            ("`` a ` <!-- x --> `` b", "`` a ` <!-- x --> `` b"),
            ("a ` b <!-- x -->", "a ` b"),
            ("`<!--` never ends: <!-- so", "`<!--` never ends: <!-- so"),
            ("if a < b && c > d", "if a < b && c > d"),
            (plugin::MARK, ""),
            ("", ""),
        ] {
            assert_eq!(beginning(text), shown, "{text:?}");
        }
    }

    #[test]
    fn a_long_text_ends_after_a_whole_word() {
        let words = "größer ".repeat(200);
        let cut = beginning(&words);
        assert!(cut.chars().count() <= LONGEST + 1);
        assert!(cut.ends_with("größer…"), "{cut}");

        let fits = "x".repeat(LONGEST);
        assert_eq!(beginning(&fits), fits);
        // A word that ends at the limit stays whole.
        assert_eq!(beginning(&format!("{fits} y")), format!("{fits}…"));
        // One word that is longer than all there is place for.
        assert_eq!(beginning(&"x".repeat(LONGEST + 1)), format!("{fits}…"));
        // What nobody sees takes no place.
        let hidden = format!("<!-- {} -->{fits}", "y".repeat(LONGEST));
        assert_eq!(beginning(&hidden), fits);
    }
}
