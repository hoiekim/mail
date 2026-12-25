//! Search highlights, as Postgres' `ts_headline` cut them.
//!
//! The search asked Postgres for `ts_headline('english', field, query,
//! 'StartSel=<em>, StopSel=</em>, MaxWords=50, MinWords=10')` of the subject
//! and the text. The database's `headline` marks the same words but cuts
//! another fragment and keeps stored markup, so it is used here only to find
//! which words of a field the search matched, and the fragment is cut in Rust
//! the way Postgres cut it:
//!
//! - [`marked`] asks the database for the whole field with every matched
//!   word between private marks, one pair of marks per word of the value, so
//!   that a fragment can be made to cover every word of the value, as a
//!   Postgres "cover" did;
//! - [`highlight`] reads the marks back and cuts the fragment: the best
//!   cover, grown to at least 10 words and cut to at most 50, its ends on
//!   matches or on words of more than three bytes that are no numbers where
//!   it can, its matches in `<em>`.
//!
//! Stored markup never reaches a highlight as markup. A complete tag, as
//! Postgres' parser read one (`<b>`, `</script>`, `<!-- … -->`), is blanked
//! to one space as Postgres blanked it, and any other `<` that could open a
//! tag (one before a letter, `/`, `!` or `?`, or one ending the fragment) is
//! blanked too, where Postgres would have kept it. The only `<em>` in a
//! highlight is one put there for a match.
//!
//! Words are runs of letters and digits, as the database cuts them, where
//! Postgres' parser read an address, a URL or a hyphenated word as one
//! token: so the counts that decide a fragment's ends differ for those.

use hoie_database_client::{call, col, val, Expr, Func};

/// The most words a fragment holds, and the fewest it is grown to:
/// `MaxWords` and `MinWords` as the search set them.
const MAX_WORDS: usize = 50;
const MIN_WORDS: usize = 10;

/// A fragment does not end on a word of this many bytes or fewer, nor on a
/// number, unless it is a match: `ShortWord`'s default.
const SHORT_WORD: usize = 3;

/// How many words of a field the database marks at most: its `headline`
/// limit. A longer field is marked, and cut, within its first ones.
const MARKED_WORDS: i64 = 10_000;

/// Pairs of marks: the words of a value past the eighth share the last.
const LAYERS: usize = 8;

/// The marks are Unicode noncharacters, which no text is meant to carry:
/// U+FDD0 and U+FDD1 around a match of the first word of the value, U+FDD2
/// and U+FDD3 of the second, and so on. Any of U+FDD0 to U+FDEF in a field
/// is dropped from its highlight, and a stored pair around a word reads as a
/// match: an `<em>` of ours, never markup of the sender's.
const FIRST_MARK: u32 = 0xFDD0;
const LAST_MARK: u32 = 0xFDEF;

/// Put after the field, so that the database's excerpt, which ends on a
/// word, keeps whatever follows the field's last word: a stop word, so
/// never marked, after U+FDEF, so never part of the field's last word.
const END: &str = "\u{FDEF}a";

fn start_mark(layer: usize) -> String {
    char::from_u32(FIRST_MARK + 2 * layer as u32).map(String::from).unwrap_or_default()
}

fn stop_mark(layer: usize) -> String {
    char::from_u32(FIRST_MARK + 2 * layer as u32 + 1).map(String::from).unwrap_or_default()
}

/// The words of a search value, as the database cuts them, each once (case
/// aside), grouped into at most [`LAYERS`] layers: one word each, the last
/// holding the rest.
fn layers(search_term: &str) -> Vec<Vec<String>> {
    let mut words: Vec<String> = Vec::new();
    for word in search_term.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty()) {
        if !words.iter().any(|seen| seen.to_lowercase() == word.to_lowercase()) {
            words.push(word.to_string());
        }
    }
    let mut layers: Vec<Vec<String>> = Vec::new();
    for word in words {
        match layers.len() {
            n if n < LAYERS => layers.push(vec![word]),
            _ => layers[LAYERS - 1].push(word),
        }
    }
    layers
}

/// A layer's words, each followed by a space: put before the field, so that
/// the database's excerpt starts with them, and shows whether it looks for
/// them at all.
fn prefix(layer: &[String]) -> String {
    layer.iter().map(|word| format!("{word} ")).collect()
}

/// `column` with each word `search_term` matches between marks, for
/// [`highlight`]; `None` for a value without words, which matches nothing.
pub fn marked(column: &str, search_term: &str) -> Option<Expr> {
    let layers = layers(search_term);
    if layers.is_empty() {
        return None;
    }
    let mut marked = call(Func::Concat, [col(column), val(END)]);
    for (i, layer) in layers.iter().enumerate() {
        let input = call(Func::Concat, [val(prefix(layer)), marked]);
        marked = call(
            Func::Headline,
            [
                input,
                val(layer.join(" ")),
                val("english"),
                val(start_mark(i)),
                val(stop_mark(i)),
                val(MARKED_WORDS),
                val(MARKED_WORDS),
            ],
        );
    }
    Some(marked)
}

/// Where each marked word starts in `marked` without its marks, and which
/// layers marked it.
fn unmark(marked: &str) -> (String, Vec<(usize, u8)>) {
    let mut text = String::with_capacity(marked.len());
    let mut marks = Vec::new();
    let mut pending = 0u8;
    for c in marked.chars() {
        let code = c as u32;
        if (FIRST_MARK..=LAST_MARK).contains(&code) {
            let mark = (code - FIRST_MARK) as usize;
            if mark.is_multiple_of(2) && mark / 2 < LAYERS {
                pending |= 1 << (mark / 2);
            }
            continue;
        }
        if pending != 0 {
            let starts_word = c.is_alphanumeric() && !text.chars().next_back().is_some_and(char::is_alphanumeric);
            if starts_word {
                marks.push((text.len(), pending));
            }
            pending = 0;
        }
        text.push(c);
    }
    (text, marks)
}

fn mark_at(marks: &[(usize, u8)], at: usize) -> u8 {
    marks.binary_search_by_key(&at, |(start, _)| *start).map_or(0, |i| marks[i].1)
}

/// The highlight of a field the search matched: the fragment Postgres'
/// `ts_headline` cut, from the field as [`marked`] returned it. `None` when
/// the fragment holds no match.
pub fn highlight(marked: &str, search_term: &str) -> Option<String> {
    let layers = layers(search_term);
    let (mut text, marks) = unmark(marked);
    if marked.ends_with(END) {
        // The stop word of `END`; its mark was dropped with the others.
        text.pop();
    }
    let prefixes: String = layers.iter().rev().map(|layer| prefix(layer)).collect();
    let field = text.strip_prefix(prefixes.as_str())?;
    // A layer counts when the database looks for its words at all: when it
    // marked one of them in the prefix. A stop word it does not.
    let mut required = 0u8;
    let mut at = 0;
    for (i, layer) in layers.iter().enumerate().rev() {
        for word in layer {
            if mark_at(&marks, at) & (1 << i) != 0 {
                required |= 1 << i;
            }
            at += word.len() + 1;
        }
    }
    let marks: Vec<(usize, u8)> =
        marks.into_iter().filter(|(start, _)| *start >= prefixes.len()).map(|(start, mask)| (start - prefixes.len(), mask)).collect();
    let tokens = tokens(field, &marks);
    let (from, to) = fragment(&tokens, required)?;
    let shown = &tokens[from..=to];
    shown.iter().any(Token::is_match).then(|| render(field, shown))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    /// A run of letters and digits, with the layers that marked it.
    Word { mask: u8, short_or_number: bool },
    /// Anything else between words and tags.
    Space,
    /// A tag as Postgres' parser read one, shown as one space.
    Tag,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Token {
    start: usize,
    end: usize,
    kind: Kind,
}

impl Token {
    fn is_word(&self) -> bool {
        matches!(self.kind, Kind::Word { .. })
    }

    fn is_match(&self) -> bool {
        matches!(self.kind, Kind::Word { mask, .. } if mask != 0)
    }

    fn mask(&self) -> u8 {
        match self.kind {
            Kind::Word { mask, .. } => mask,
            _ => 0,
        }
    }

    /// Not a place for a fragment to end: anything but a word, or a short
    /// word or a number, unless it is a match.
    fn bad_end(&self) -> bool {
        match self.kind {
            Kind::Word { mask, short_or_number } => mask == 0 && short_or_number,
            _ => true,
        }
    }
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C)
}

/// Inside a tag, after its name: until `>`, through quoted values.
fn tag_rest(bytes: &[u8], mut at: usize) -> Option<usize> {
    loop {
        match *bytes.get(at)? {
            b'>' => return Some(at + 1),
            quote @ (b'\'' | b'"') => {
                at += 1;
                loop {
                    match *bytes.get(at)? {
                        b'\\' => {
                            bytes.get(at + 1)?;
                            at += 2;
                        }
                        byte if byte == quote => {
                            at += 1;
                            break;
                        }
                        _ => at += 1,
                    }
                }
            }
            byte if byte.is_ascii_alphanumeric() || is_space(byte) || b"=-_#/:.&?%~".contains(&byte) => at += 1,
            _ => return None,
        }
    }
}

/// A tag's name, then `>`, `/>` or the rest of the tag.
fn tag_name(bytes: &[u8], mut at: usize) -> Option<usize> {
    loop {
        match *bytes.get(at)? {
            b'/' => return (*bytes.get(at + 1)? == b'>').then_some(at + 2),
            b'>' => return Some(at + 1),
            byte if is_space(byte) => return tag_rest(bytes, at + 1),
            byte if byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'-' | b'_' | b'.') => at += 1,
            _ => return None,
        }
    }
}

/// Where the tag Postgres' parser read at `at` ends, if one starts there:
/// `<name …>`, `</name …>`, `<name/>`, `<!-- … -->`, `<!DOCTYPE …>` and
/// `<?xml …>`. `last_comment_close` is where the text's last `-->` starts.
fn tag_end(bytes: &[u8], at: usize, last_comment_close: Option<usize>) -> Option<usize> {
    match *bytes.get(at + 1)? {
        b'/' => bytes.get(at + 2)?.is_ascii_alphabetic().then(|| tag_name(bytes, at + 3))?,
        b'!' => match *bytes.get(at + 2)? {
            b'-' if *bytes.get(at + 3)? == b'-' => {
                let from = at + 4;
                if last_comment_close? < from {
                    return None;
                }
                let close = bytes[from..].windows(3).position(|run| run == b"-->")?;
                Some(from + close + 3)
            }
            b'D' | b'd' => tag_rest(bytes, at + 3),
            _ => None,
        },
        b'?' => (*bytes.get(at + 2)? == b'x').then(|| tag_rest(bytes, at + 3))?,
        byte if byte.is_ascii_alphabetic() => tag_name(bytes, at + 2),
        _ => None,
    }
}

/// Whether the tag in `tag` starts (`Some(true)`) or ends (`Some(false)`) a
/// `script` or `style` element, whose content Postgres' parser read as no
/// words.
fn script_or_style(tag: &[u8]) -> Option<bool> {
    let (opens, name) = match tag.strip_prefix(b"</") {
        Some(name) => (false, name),
        None => (true, &tag[1..]),
    };
    let length = name.iter().take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'-' | b'_' | b'.')).count();
    let after = *name.get(length)?;
    let named = |wanted: &str| name[..length].eq_ignore_ascii_case(wanted.as_bytes());
    ((after == b'>' || is_space(after)) && (named("script") || named("style"))).then_some(opens)
}

/// The field cut into words, runs of anything else, and tags.
fn tokens(field: &str, marks: &[(usize, u8)]) -> Vec<Token> {
    let bytes = field.as_bytes();
    let last_comment_close = field.rfind("-->");
    let tag_at = |at: usize| (bytes[at] == b'<').then(|| tag_end(bytes, at, last_comment_close)).flatten();
    let mut tokens = Vec::new();
    let mut ignoring = false;
    let mut at = 0;
    while at < field.len() {
        if let Some(end) = tag_at(at) {
            if let Some(opens) = script_or_style(&bytes[at..end]) {
                ignoring = opens;
            }
            tokens.push(Token { start: at, end, kind: Kind::Tag });
            at = end;
            continue;
        }
        let rest = &field[at..];
        let first = rest.chars().next().unwrap_or(' ');
        if first.is_alphanumeric() && !ignoring {
            let end = at + rest.find(|c: char| !c.is_alphanumeric()).unwrap_or(rest.len());
            let word = &field[at..end];
            let short_or_number = word.len() <= SHORT_WORD || word.bytes().all(|byte| byte.is_ascii_digit());
            tokens.push(Token { start: at, end, kind: Kind::Word { mask: mark_at(marks, at), short_or_number } });
            at = end;
            continue;
        }
        let mut end = at + first.len_utf8();
        while let Some(c) = field[end..].chars().next() {
            if (c.is_alphanumeric() && !ignoring) || (c == '<' && tag_at(end).is_some()) {
                break;
            }
            end += c.len_utf8();
        }
        tokens.push(Token { start: at, end, kind: Kind::Space });
        at = end;
    }
    tokens
}

/// Postgres' covers: the shortest runs of tokens that hold a word of each
/// `required` layer, starting and ending on such words, in order of their
/// ends, each next one starting after the last one's start.
fn covers(tokens: &[Token], required: u8) -> Vec<(usize, usize)> {
    let at: Vec<Vec<usize>> = (0..LAYERS)
        .filter(|layer| required & (1 << layer) != 0)
        .map(|layer| (0..tokens.len()).filter(|&i| tokens[i].mask() & (1 << layer) != 0).collect())
        .collect();
    let mut covers = Vec::new();
    if at.is_empty() {
        return covers;
    }
    let mut from = 0;
    loop {
        let mut end = 0;
        for found in &at {
            match found.get(found.partition_point(|&i| i < from)) {
                Some(&i) => end = end.max(i),
                None => return covers,
            }
        }
        let start = at.iter().map(|found| found[found.partition_point(|&i| i <= end) - 1]).min().unwrap_or(end);
        covers.push((start, end));
        from = start + 1;
    }
}

/// The first and last token of the fragment: `mark_hl_words` of Postgres'
/// default parser, for MaxWords 50, MinWords 10 and ShortWord 3. `None` for
/// a field with no tokens. Tokens other than words are never counted and
/// never a good end, so each step over a run of them is taken at once.
fn fragment(tokens: &[Token], required: u8) -> Option<(usize, usize)> {
    let n = tokens.len();
    if n == 0 {
        return None;
    }
    // The first word at or after each token (`n` for none), and the last at
    // or before it.
    let mut next_word = vec![n; n + 1];
    for i in (0..n).rev() {
        next_word[i] = if tokens[i].is_word() { i } else { next_word[i + 1] };
    }
    let mut prev_word = vec![None; n];
    let mut last = None;
    for (i, token) in tokens.iter().enumerate() {
        if token.is_word() {
            last = Some(i);
        }
        prev_word[i] = last;
    }
    let interesting = |i: usize| usize::from(tokens[i].is_match());
    let bad_end = |i: usize| tokens[i].bad_end();
    // (start, end, interesting words, whether it holds its whole cover)
    let mut best: Option<(usize, usize, usize, bool)> = None;
    for (p, q) in covers(tokens, required) {
        // The cover's words, up to MaxWords.
        let (mut words, mut matches) = (0, 0);
        let (mut start, mut end) = (p, p);
        let mut i = p;
        while i <= q && words < MAX_WORDS {
            words += 1;
            matches += interesting(i);
            end = i;
            i = next_word[i + 1];
        }
        if words < MAX_WORDS {
            // Room to grow: on to a good end past MinWords, or to the end.
            let mut i = q;
            loop {
                if i > q {
                    words += 1;
                    matches += interesting(i);
                }
                end = i;
                if (!bad_end(i) && words >= MIN_WORDS) || words >= MAX_WORDS {
                    break;
                }
                i = next_word[i + 1];
                if i == n {
                    end = n - 1;
                    break;
                }
            }
            if words < MIN_WORDS {
                // The text ended first: grow to the left.
                let mut i = p;
                start = loop {
                    let Some(before) = i.checked_sub(1).and_then(|before| prev_word[before]) else { break 0 };
                    i = before;
                    words += 1;
                    matches += interesting(i);
                    if words >= MAX_WORDS || (!bad_end(i) && words >= MIN_WORDS) {
                        break i;
                    }
                };
            }
        } else {
            // Full: give back words from the end until it ends well. Postgres
            // starts at the token after the last word, or at the cover's end.
            let mut i = (end + 1).min(q);
            while words > MIN_WORDS && bad_end(i) {
                if tokens[i].is_word() {
                    words -= 1;
                    end = i - 1;
                    i -= 1;
                } else {
                    i = prev_word[i].unwrap_or(p);
                    end = i;
                }
            }
        }
        let whole_cover = start <= p && end >= q;
        let better = match best {
            None => true,
            Some((_, best_end, best_matches, best_whole)) => {
                whole_cover && !best_whole
                    || whole_cover == best_whole
                        && (matches > best_matches || matches == best_matches && !bad_end(end) && bad_end(best_end))
            }
        };
        if better {
            best = Some((start, end, matches, whole_cover));
        }
    }
    Some(match best {
        Some((start, end, ..)) => (start, end),
        None => {
            // No cover: the first MinWords words.
            let (mut words, mut end) = (0, 0);
            for (i, token) in tokens.iter().enumerate() {
                if words >= MIN_WORDS {
                    break;
                }
                words += usize::from(token.is_word());
                end = i;
            }
            (0, end)
        }
    })
}

/// The fragment's text: tags as a space, matches in `<em>`, and a `<` that
/// could open a tag blanked.
fn render(field: &str, shown: &[Token]) -> String {
    let mut out = String::new();
    let fragment_end = shown.last().map_or(0, |token| token.end);
    for token in shown {
        let text = &field[token.start..token.end];
        match token.kind {
            Kind::Tag => out.push(' '),
            Kind::Word { mask, .. } if mask != 0 => {
                out.push_str("<em>");
                out.push_str(text);
                out.push_str("</em>");
            }
            Kind::Word { .. } => out.push_str(text),
            Kind::Space => {
                for (i, c) in text.char_indices() {
                    let at = token.start + i + 1;
                    let opens = c == '<'
                        && (at >= fragment_end
                            || field[at..]
                                .chars()
                                .next()
                                .is_some_and(|next| next.is_ascii_alphabetic() || matches!(next, '/' | '!' | '?')));
                    out.push(if opens { ' ' } else { c });
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Words the tests' stand-in for the database does not look for.
    const STOP_WORDS: [&str; 8] = ["a", "the", "with", "more", "for", "is", "of", "and"];

    /// What the database returns for [`marked`], for words that match only
    /// themselves (case aside), and the field marked whole.
    fn marked_as_the_database_would(field: &str, search_term: &str) -> String {
        let mut text = format!("{field}{END}");
        for (i, layer) in layers(search_term).iter().enumerate() {
            let input = format!("{}{text}", prefix(layer));
            let mut out = String::new();
            let mut word = String::new();
            let flush = |word: &mut String, out: &mut String| {
                let wanted = !STOP_WORDS.contains(&word.to_lowercase().as_str())
                    && layer.iter().any(|w| w.to_lowercase() == word.to_lowercase());
                if wanted {
                    out.push_str(&start_mark(i));
                    out.push_str(word);
                    out.push_str(&stop_mark(i));
                } else {
                    out.push_str(word);
                }
                word.clear();
            };
            for c in input.chars() {
                if c.is_alphanumeric() {
                    word.push(c);
                } else {
                    flush(&mut word, &mut out);
                    out.push(c);
                }
            }
            flush(&mut word, &mut out);
            text = out;
        }
        text
    }

    fn shown(field: &str, search_term: &str) -> Option<String> {
        highlight(&marked_as_the_database_would(field, search_term), search_term)
    }

    #[test]
    fn a_short_field_is_shown_whole_with_what_follows_its_last_word() {
        assert_eq!(shown("Quarterly invoice", "invoice").as_deref(), Some("Quarterly <em>invoice</em>"));
        assert_eq!(
            shown("Please find the invoice attached.", "invoice").as_deref(),
            Some("Please find the <em>invoice</em> attached.")
        );
        assert_eq!(shown("Hello plain\nSecond line\n", "second").as_deref(), Some("Hello plain\n<em>Second</em> line\n"));
        assert_eq!(shown("  ...lead in: invoice", "invoice").as_deref(), Some("  ...lead in: <em>invoice</em>"));
        assert_eq!(shown("Mango MANGO mangos", "mango").as_deref(), Some("<em>Mango</em> <em>MANGO</em> mangos"));
    }

    #[test]
    fn no_match_in_the_field_is_no_highlight() {
        assert_eq!(shown("Hello there", "scully"), None);
        assert_eq!(shown("", "scully"), None);
        // A value of stop words only looks for nothing.
        assert_eq!(shown("the end", "the"), None);
    }

    #[test]
    fn a_long_field_is_cut_from_the_best_match_to_ten_words() {
        let field = format!("{}needle {}", "filler ".repeat(100), "filler ".repeat(100));
        assert_eq!(shown(&field, "needle").as_deref(), Some(&*format!("<em>needle</em>{}", " filler".repeat(9))));
        let field = "papaya ".repeat(200);
        assert_eq!(shown(&field, "papaya").as_deref(), Some(&*["<em>papaya</em>"; 10].join(" ")));
        // Of two places, the one with more matches.
        let words = |n: usize| (0..n).map(|i| format!("word{i}")).collect::<Vec<_>>().join(" ");
        let field = format!("{} needle {} needle needle {}", words(30), words(30), words(30));
        assert_eq!(
            shown(&field, "needle").as_deref(),
            Some("<em>needle</em> <em>needle</em> word0 word1 word2 word3 word4 word5 word6 word7")
        );
        // Near the end, it grows to the left.
        let field = format!("{} needle end", words(30));
        assert_eq!(
            shown(&field, "needle").as_deref(),
            Some("word22 word23 word24 word25 word26 word27 word28 word29 <em>needle</em> end")
        );
    }

    #[test]
    fn a_fragment_ends_on_a_long_word_or_a_match() {
        assert_eq!(shown("needle a b c d e f g h été x y z", "needle").as_deref(), Some("<em>needle</em> a b c d e f g h été"));
        assert_eq!(
            shown("needle a b c d e f g h abc x y z", "needle").as_deref(),
            Some("<em>needle</em> a b c d e f g h abc x y z")
        );
        assert_eq!(
            shown("needle a b c d e f g h 1234 x y z", "needle").as_deref(),
            Some("<em>needle</em> a b c d e f g h 1234 x y z")
        );
        assert_eq!(
            shown("one two three needle 12 345 6789 a, b. c! words words words words", "needle").as_deref(),
            Some("<em>needle</em> 12 345 6789 a, b. c! words words words")
        );
    }

    #[test]
    fn a_fragment_covers_every_word_of_the_value_within_fifty_words() {
        let mut words: Vec<String> = (0..80).map(|i| format!("w{i}")).collect();
        words[5] = "papaw".into();
        words[30] = "pawpaw".into();
        words[70] = "paw".into();
        // Cut to fifty words, then back to the last match: Postgres ends a
        // full fragment on a match before a short word.
        let expected = format!("<em>papaw</em> {} <em>pawpaw</em>", words[6..30].join(" "));
        assert_eq!(shown(&words.join(" "), "papaw pawpaw paw").as_deref(), Some(&*expected));
        let long = |n: usize| (0..n).map(|i| format!("word{i}")).collect::<Vec<_>>().join(" ");
        let shown_words = shown(&format!("papaw {} pawpaw end", long(240)), "papaw pawpaw").unwrap();
        assert_eq!(shown_words.split(' ').count(), 50);
        assert!(shown_words.starts_with("<em>papaw</em> word0 "));
        // Without every word, there is no cover: the first ten words.
        assert_eq!(
            shown(&format!("{} needle {}", long(30), long(30)), "needle zebra").as_deref(),
            None,
            "the first ten words hold no match"
        );
        assert_eq!(shown("needle one two three", "needle zebra").as_deref(), Some("<em>needle</em> one two three"));
    }

    #[test]
    fn stored_markup_is_blanked_never_passed_on() {
        assert_eq!(shown("<script>alert(1)</script> lychee", "lychee").as_deref(), Some(" alert(1)  <em>lychee</em>"));
        assert_eq!(
            shown("body with <em>lychee</em> & <b>more</b>", "lychee").as_deref(),
            Some("body with  <em>lychee</em>  &  more ")
        );
        assert_eq!(
            shown("x <a title=\"<b>\">lychee</a> <!-- c --> <?xml v?> <!DOCTYPE h> <x:y-z.w> <br/>", "lychee").as_deref(),
            Some("x  <em>lychee</em>           ")
        );
        // Not a tag to Postgres, but a `<` before a letter or at the end
        // could open one: blanked.
        assert_eq!(shown("a < b lychee <b", "lychee").as_deref(), Some("a < b <em>lychee</em>  b"));
        assert_eq!(
            shown("x <img src=x onerror=alert(1) lychee", "lychee").as_deref(),
            Some("x  img src=x onerror=alert(1) <em>lychee</em>")
        );
        assert_eq!(shown("x <a title=é>lychee", "lychee").as_deref(), Some("x  a title=é><em>lychee</em>"));
        assert_eq!(shown("lychee </b", "lychee").as_deref(), Some("<em>lychee</em>  /b"));
        assert_eq!(shown("lychee <", "lychee").as_deref(), Some("<em>lychee</em>  "));
        assert_eq!(shown("lychee <!-- never closed", "lychee").as_deref(), Some("<em>lychee</em>  !-- never closed"));
        // A word inside a tag or a script is no match.
        assert_eq!(shown("<lychee> here", "lychee"), None);
        assert_eq!(shown("<script>lychee</script> x", "lychee"), None);
        // Whatever is stored, the only markup is the match's own `<em>`.
        for field in ["<em>lychee</em>", "<em >lychee", "</em\n>lychee", "lychee<em", "<<em>>lychee", "<</em>lychee<!", "<?lychee"] {
            let fragment = shown(field, "lychee").unwrap();
            assert_eq!(fragment.matches("<em>").count(), 1, "{field}: {fragment}");
            let bare = fragment.replace("<em>", "").replace("</em>", "");
            let opens = |(at, c): (usize, char)| {
                c == '<' && bare[at + 1..].chars().next().is_none_or(|next| next.is_ascii_alphabetic() || "/!?".contains(next))
            };
            assert!(!bare.char_indices().any(opens), "{field}: {fragment}");
        }
    }

    #[test]
    fn marks_in_the_stored_text_are_dropped() {
        let field = "lychee \u{FDD0}x\u{FDD1} y\u{FDEF}";
        assert_eq!(shown(field, "lychee").as_deref(), Some("<em>lychee</em> <em>x</em> y"));
    }

    #[test]
    fn the_words_of_a_value_are_layered_eight_at_most() {
        assert_eq!(layers("Zebra / invoice, zebra!"), vec![vec!["Zebra".to_string()], vec!["invoice".to_string()]]);
        assert!(layers("\0 !! /").is_empty());
        assert!(marked("text", "!!").is_none());
        let many = layers("a1 a2 a3 a4 a5 a6 a7 a8 a9 a10");
        assert_eq!(many.len(), LAYERS);
        assert_eq!(many[LAYERS - 1], ["a8", "a9", "a10"]);
        let field = "a10 z a1";
        assert_eq!(shown(field, "a1 a2 a3 a4 a5 a6 a7 a8 a9 a10").as_deref(), Some("<em>a10</em> z <em>a1</em>"));
    }

    #[test]
    fn a_field_cut_short_by_the_database_keeps_what_it_has() {
        // No end mark: the database stopped within the field.
        let marked = format!("{}needle and more", prefix(&["needle".to_string()]).replace("needle", "\u{FDD0}needle\u{FDD1}"));
        let marked = marked.replacen("needle and", "\u{FDD0}needle\u{FDD1} and", 1);
        assert_eq!(highlight(&marked, "needle").as_deref(), Some("<em>needle</em> and more"));
        // Not what [`marked`] asked for: no highlight.
        assert_eq!(highlight("something else", "needle"), None);
    }
}
