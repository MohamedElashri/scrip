use std::collections::{BTreeSet, HashSet};
use std::io::{Seek, Write};
use std::ops::Range;
use std::process::{Command, Stdio};

use gtk::prelude::*;

pub const TAG: &str = "scrip-misspelling";
pub const MAX_TEXT: usize = 1024 * 1024;

pub fn dictionary_code(value: &str) -> bool {
    value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub fn check(source: &str, dictionary: &str) -> Result<Vec<Range<i32>>, String> {
    let candidates = prose_words(source);
    let words: BTreeSet<_> = candidates.iter().map(|(word, _)| *word).collect();
    if words.is_empty() {
        return Ok(Vec::new());
    }
    let mut input = tempfile::tempfile().map_err(|error| error.to_string())?;
    for word in words {
        writeln!(input, "{word}").map_err(|error| error.to_string())?;
    }
    input.rewind().map_err(|error| error.to_string())?;
    let output = Command::new("enchant-2")
        .args(["-l", "-d", dictionary])
        .stdin(Stdio::from(input))
        .env("LC_ALL", "C.UTF-8")
        .output()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                "Install Enchant 2 to check spelling.".into()
            } else {
                error.to_string()
            }
        })?;
    if !output.status.success() {
        return Err(format!(
            "The spelling dictionary {dictionary} is unavailable."
        ));
    }
    let output = String::from_utf8_lossy(&output.stdout);
    let wrong = output.lines().collect::<HashSet<_>>();
    let mut ranges = Vec::new();
    let (mut previous, mut offset) = (0, 0);
    for (word, start) in candidates
        .into_iter()
        .filter(|(word, _)| wrong.contains(word))
    {
        offset += source[previous..start].chars().count() as i32;
        previous = start;
        ranges.push(offset..offset + word.chars().count() as i32);
        if ranges.len() == 2000 {
            break;
        }
    }
    Ok(ranges)
}

pub fn mark(buffer: &gtk::TextBuffer, ranges: &[Range<i32>]) {
    let tag = buffer.tag_table().lookup(TAG).unwrap_or_else(|| {
        let tag = gtk::TextTag::builder()
            .name(TAG)
            .underline(gtk::pango::Underline::Error)
            .build();
        buffer.tag_table().add(&tag);
        tag
    });
    let mut existing = Vec::new();
    let mut at = buffer.start_iter();
    let mut start = at.has_tag(&tag).then_some(at.offset());
    while at.forward_to_tag_toggle(Some(&tag)) {
        let offset = at.offset();
        if let Some(first) = start.take() {
            if first < offset {
                existing.push(first..offset);
            }
        } else {
            start = Some(offset);
        }
    }
    if let Some(first) = start
        && first < at.offset()
    {
        existing.push(first..at.offset());
    }
    let contains = |ranges: &[Range<i32>], range: &Range<i32>| {
        ranges
            .binary_search_by_key(&(range.start, range.end), |item| (item.start, item.end))
            .is_ok()
    };
    let removed = existing.iter().filter(|range| !contains(ranges, range));
    if removed.clone().count() > existing.len() / 2 {
        // A buffer or dictionary replacement can invalidate most of the tags.
        buffer.remove_tag(&tag, &buffer.start_iter(), &buffer.end_iter());
        existing.clear();
    } else {
        for range in removed {
            buffer.remove_tag(
                &tag,
                &buffer.iter_at_offset(range.start),
                &buffer.iter_at_offset(range.end),
            );
        }
    }
    for range in ranges.iter().filter(|range| !contains(&existing, range)) {
        buffer.apply_tag(
            &tag,
            &buffer.iter_at_offset(range.start),
            &buffer.iter_at_offset(range.end),
        );
    }
}

fn prose_words(source: &str) -> Vec<(&str, usize)> {
    let mut words = Vec::new();
    let mut rest = source;
    while let Some(character) = rest.chars().next() {
        let start = source.len() - rest.len();
        rest = &rest[character.len_utf8()..];
        match character {
            '%' => rest = rest.split_once('\n').map_or("", |(_, suffix)| suffix),
            '$' => {
                let (body, delimiter) = if let Some(after) = rest.strip_prefix('$') {
                    (after, "$$")
                } else {
                    (rest, "$")
                };
                rest = skip_math(body, delimiter);
            }
            '\\' => {
                let (command, tail) = crate::project_index::command(rest);
                rest = tail;
                if matches!(command, "[" | "(") {
                    rest = skip_math(rest, if command == "[" { "\\]" } else { "\\)" });
                } else if command == "verb" {
                    let body = rest.strip_prefix('*').unwrap_or(rest);
                    if let Some(delimiter) = body.chars().next() {
                        rest = body[delimiter.len_utf8()..]
                            .split_once(delimiter)
                            .map_or("", |(_, tail)| tail);
                    }
                } else if matches!(command, "begin" | "end") {
                    if let Some((environment, tail)) = argument(rest) {
                        rest = tail;
                        if command == "begin"
                            && matches!(
                                environment.trim_end_matches('*'),
                                "equation"
                                    | "align"
                                    | "alignat"
                                    | "gather"
                                    | "multline"
                                    | "flalign"
                                    | "displaymath"
                                    | "math"
                                    | "verbatim"
                                    | "lstlisting"
                                    | "minted"
                                    | "comment"
                                    | "tikzpicture"
                            )
                        {
                            rest = rest
                                .split_once(&format!("\\end{{{environment}}}"))
                                .map_or("", |(_, tail)| tail);
                        }
                    }
                } else if (command.contains("cite")
                    || command.contains("Cite")
                    || command.ends_with("ref")
                    || command.ends_with("Ref")
                    || matches!(
                        command,
                        "label"
                            | "url"
                            | "href"
                            | "input"
                            | "include"
                            | "subfile"
                            | "usepackage"
                            | "documentclass"
                            | "includegraphics"
                            | "bibliography"
                            | "addbibresource"
                            | "path"
                            | "bibliographystyle"
                            | "pagestyle"
                            | "thispagestyle"
                            | "usefont"
                            | "setmainfont"
                            | "gls"
                            | "acrshort"
                            | "acrlong"
                    ))
                    && let Some((_, tail)) = argument(rest)
                {
                    rest = tail;
                }
            }
            c if c.is_alphabetic() => {
                let len = rest
                    .char_indices()
                    .find(|(_, ch)| !(ch.is_alphabetic() || matches!(ch, '\'' | '’')))
                    .map_or(rest.len(), |(offset, _)| offset);
                let word = source[start..start + c.len_utf8() + len].trim_end_matches(['\'', '’']);
                if word.chars().count() > 1 {
                    words.push((word, start));
                }
                rest = &rest[len..];
            }
            _ => {}
        }
    }
    words
}

fn argument(rest: &str) -> Option<(&str, &str)> {
    crate::project_index::group(crate::project_index::arguments(rest), b'{', b'}')
}

fn skip_math<'a>(mut rest: &'a str, delimiter: &str) -> &'a str {
    while let Some(offset) = rest.find(delimiter) {
        let escaped = rest[..offset]
            .bytes()
            .rev()
            .take_while(|&byte| byte == b'\\')
            .count()
            % 2
            == 1;
        rest = &rest[offset + delimiter.len()..];
        if !escaped {
            return rest;
        }
    }
    ""
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spells_prose_and_leaves_latex_syntax_out_of_the_dictionary() {
        let source = r"Café \emph{ordinary prose} $notmath$ \cite[look]{bibkey}
% commentword
\begin{align}skipme\end{align} \href{https://example.net}{words here}";
        let checked = prose_words(source)
            .into_iter()
            .map(|(word, _)| word)
            .collect::<Vec<_>>();
        assert_eq!(checked, ["Café", "ordinary", "prose", "words", "here"]);
    }
}
