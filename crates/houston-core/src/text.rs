//! Text measured in terminal cells, preserving Unicode grapheme clusters.
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub fn width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Shorten to at most `w` cells, including the ellipsis, without splitting emoji
/// sequences or a letter from its combining accents.
pub fn clip(s: &str, w: usize) -> String {
    if w == 0 {
        return String::new();
    }
    if width(s) <= w {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for grapheme in s.graphemes(true) {
        let cells = width(grapheme);
        if used + cells > w - 1 {
            break;
        }
        out.push_str(grapheme);
        used += cells;
    }
    out.push('…');
    out
}

/// Display the end of an append-only edit, reserving a cell for its caret.
/// The full value remains unchanged; clipping never splits a grapheme.
pub fn edit_line(s: &str, w: usize) -> String {
    if w == 0 { return String::new(); }
    if width(s) < w { return format!("{s}▌"); }
    if w == 1 { return "▌".into(); }
    let mut used = 0;
    let mut start = s.len();
    for (index, grapheme) in s.grapheme_indices(true).rev() {
        let cells = width(grapheme);
        if used + cells > w - 2 { break; }
        used += cells;
        start = index;
    }
    format!("…{}▌", &s[start..])
}

/// Make untrusted text safe to print on one terminal line.
///
/// The one sanitizer for text Houston did not write: transcript titles and
/// prompts (which often carry pasted ANSI), status-line segments, and plugin
/// output. It removes, in one pass:
///
/// - **Whole escape sequences**, 7-bit (`ESC [ … m`, `ESC ] … BEL`) and 8-bit
///   (U+009B CSI, U+009D OSC, …). Dropping only the ESC is the classic leak: the
///   terminal no longer interprets the sequence but `[31m` prints as text.
/// - **C0 and C1 controls** and DEL. A tab becomes a space so words stay apart;
///   a newline becomes a space too, because the output is ONE line (a CR is
///   simply dropped, so CR LF is one space, not two).
/// - **Bidi controls**, Unicode's `Bidi_Control` set (U+061C, U+200E–U+200F,
///   U+202A–U+202E, U+2066–U+2069),
///   which can make a title render in an order that hides what it says.
///
/// An unterminated sequence eats the rest of the input rather than leaking its
/// tail. Nothing is trimmed and nothing is truncated: that is the caller's call.
pub fn sanitize_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.peek().copied() {
                // String sequences (OSC, DCS, SOS, PM, APC): up to BEL or ST.
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    chars.next();
                    skip_string(&mut chars);
                }
                // CSI: introducer, parameters/intermediates, one final byte.
                Some('[') => {
                    chars.next();
                    skip_csi(&mut chars);
                }
                // ESC + intermediates + final (e.g. `ESC ( B`, charset select).
                Some(p) if ('\u{20}'..='\u{2f}').contains(&p) => {
                    while chars.peek().is_some_and(|p| ('\u{20}'..='\u{2f}').contains(p)) {
                        chars.next();
                    }
                    chars.next();
                }
                // Any other two-character escape.
                Some(_) => {
                    chars.next();
                }
                // A trailing lone ESC: nothing left to drop.
                None => {}
            },
            // 8-bit forms of the same sequences.
            '\u{9b}' => skip_csi(&mut chars),
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => skip_string(&mut chars),
            '\t' | '\n' => out.push(' '),
            c if is_control(c) || is_bidi_control(c) => {}
            c => out.push(c),
        }
    }
    out
}

/// `sanitize_line` applied line by line, keeping the line breaks — for a prompt
/// shown as a paragraph. Each line is sanitized on its own, so an unterminated
/// sequence cannot swallow the lines after it.
pub fn sanitize_text(s: &str) -> String {
    s.lines().map(sanitize_line).collect::<Vec<_>>().join("\n")
}

fn is_control(c: char) -> bool {
    let n = c as u32;
    n < 0x20 || (0x7f..=0x9f).contains(&n)
}

fn is_bidi_control(c: char) -> bool {
    // Exactly Unicode's Bidi_Control property, the marks (ALM, LRM, RLM) included.
    matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Skip a CSI body: parameters/intermediates in 0x20..=0x3f, then a final byte.
fn skip_csi(chars: &mut std::iter::Peekable<std::str::Chars>) {
    while chars.peek().is_some_and(|p| ('\u{20}'..='\u{3f}').contains(p)) {
        chars.next();
    }
    chars.next();
}

/// Skip a string-sequence body up to its terminator: BEL, 8-bit ST (U+009C), or
/// ESC `\`. A backslash NOT after ESC is payload — treating it as a terminator
/// would leak the rest of the sequence as text.
fn skip_string(chars: &mut std::iter::Peekable<std::str::Chars>) {
    loop {
        match chars.next() {
            Some('\u{7}' | '\u{9c}') | None => break,
            Some('\u{1b}') => {
                if chars.peek() == Some(&'\\') {
                    chars.next();
                }
                break;
            }
            Some(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_line_removes_whole_sequences_c1_and_bidi() {
        // Whole 7-bit sequences, with no `[31m` left behind.
        assert_eq!(sanitize_line("\u{1b}[31mred\u{1b}[0m"), "red");
        assert_eq!(sanitize_line("\u{1b}[38;5;196mdeep\u{1b}[m"), "deep");
        assert_eq!(sanitize_line("x\u{1b}]0;pwned\u{7}y"), "xy");
        assert_eq!(sanitize_line("x\u{1b}]8;;https://evil\u{1b}\\link\u{1b}]8;;\u{1b}\\y"), "xlinky");
        assert_eq!(sanitize_line("x\u{1b}]0;c:\\path\u{7}y"), "xy");
        assert_eq!(sanitize_line("a\u{1b}(Bb\u{1b}7c"), "abc");
        assert_eq!(sanitize_line("ok\u{1b}[38;5;"), "ok");
        assert_eq!(sanitize_line("done\u{1b}"), "done");
        // 8-bit C1 forms: U+009B is a CSI on its own, U+009D an OSC.
        assert_eq!(sanitize_line("a\u{9b}31mb"), "ab");
        assert_eq!(sanitize_line("a\u{9d}0;title\u{9c}b"), "ab");
        assert_eq!(sanitize_line("a\u{9d}0;title\u{7}b"), "ab");
        assert_eq!(sanitize_line("a\u{85}b\u{80}c"), "abc");
        // Bidi overrides and isolates go; ordinary RTL text stays.
        assert_eq!(sanitize_line("ab\u{202e}cd\u{202c}\u{2066}e\u{2069}"), "abcde");
        // The marks are Bidi_Control too: plugin spans relied on them going.
        assert_eq!(sanitize_line("a\u{200e}b\u{200f}c\u{61c}d"), "abcd");
        assert_eq!(sanitize_line("שלום"), "שלום");
        // C0 and DEL go; whitespace controls become spaces.
        assert_eq!(sanitize_line("a\u{7}b\u{7f}c\td\ne\rf"), "abc d ef");
        // Printable glyphs survive.
        assert_eq!(sanitize_line("⇄ 3p·1q 👩‍💻"), "⇄ 3p·1q 👩‍💻");
    }

    #[test]
    fn sanitize_text_keeps_lines_and_contains_damage_per_line() {
        assert_eq!(sanitize_text("one\u{1b}[1m\ntwo\u{1b}]0;x"), "one\ntwo");
        assert_eq!(sanitize_text("open\u{1b}]0;\nnext"), "open\nnext");
    }

    #[test]
    fn edits_keep_the_caret_and_complete_suffix_graphemes() {
        assert_eq!(edit_line("abc", 4), "abc▌");
        assert_eq!(edit_line("abcdef", 5), "…def▌");
        assert_eq!(edit_line("prefix👩‍💻", 4), "…👩‍💻▌");
        assert_eq!(edit_line("prefixe\u{301}", 3), "…e\u{301}▌");
        for value in ["long value", "日本語", "prefix👩‍💻", "e\u{301}cole"] {
            for cells in 0..30 {
                let shown = edit_line(value, cells);
                assert!(width(&shown) <= cells);
                assert!(cells == 0 || shown.ends_with('▌'));
            }
        }
    }

    #[test]
    fn clipping_fits_cells_and_preserves_graphemes() {
        assert_eq!(clip("short", 10), "short");
        assert_eq!(clip("0123456789", 5), "0123…");
        assert_eq!(clip("échéance très longue", 6), "échéa…");
        assert_eq!(clip("日本語のタイトル", 4), "日…");
        assert_eq!(clip("e\u{301}cole", 3), "e\u{301}c…");
        assert_eq!(clip("👩‍💻 coding", 3), "👩‍💻…");
        for s in ["abc", "日本語のタイトル", "👩‍💻 coding", "e\u{301}cole"] {
            for w in 0..20 {
                assert!(width(&clip(s, w)) <= w);
            }
        }
        assert_eq!(clip("abc", 0), "");
    }
}
