use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path};

use hlatex::model::Location;
use rustix::fs::{Mode, OFlags, open, openat};

pub(crate) const MAX_FILE: usize = 2 * 1024 * 1024;
const MAX_SCAN: usize = 32 * 1024 * 1024;
const MAX_TITLE: usize = 200;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Heading(u8),
    Label,
    Citation,
    Include,
}

#[derive(Clone, Debug)]
pub struct Symbol {
    pub name: String,
    pub detail: String,
    pub location: Location,
    pub kind: Kind,
}

#[derive(Default)]
pub struct Index {
    files: BTreeMap<String, Vec<Symbol>>,
}

impl Index {
    pub fn scan(directory: &Path, paths: &[String]) -> Self {
        let mut index = Self::default();
        let Ok(root) = open(
            directory,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        ) else {
            return index;
        };
        let mut remaining = MAX_SCAN;
        for path in paths {
            if remaining == 0 {
                break;
            }
            if let Some(text) = read_source(&root, path, remaining.min(MAX_FILE)) {
                remaining -= text.len();
                index.update(path, &text);
            }
        }
        index
    }

    pub fn update(&mut self, path: &str, text: &str) {
        let symbols = if text.len() > MAX_FILE {
            Vec::new()
        } else if path.ends_with(".bib") {
            bibliography(path, text)
        } else {
            latex(path, text)
        };
        self.files.insert(path.into(), symbols);
    }

    pub fn merge_scan(&mut self, scanned: Self, edited: &BTreeSet<String>) {
        self.files.retain(|path, _| edited.contains(path));
        for (path, file) in scanned.files {
            if !edited.contains(&path) {
                self.files.insert(path, file);
            }
        }
    }

    pub(crate) fn merge_updates(&mut self, parsed: Self, mut current: impl FnMut(&str) -> bool) {
        self.files
            .extend(parsed.files.into_iter().filter(|(path, _)| current(path)));
    }

    pub fn symbols(&self) -> impl Iterator<Item = &Symbol> {
        self.files
            .values()
            .flatten()
            .filter(|entry| entry.kind != Kind::Include)
    }

    pub fn outline(&self, root: &str) -> Vec<&Symbol> {
        let mut elements = Vec::new();
        let mut visited = BTreeSet::new();
        let mut pending = vec![(root, 0)];
        while let Some((path, offset)) = pending.pop() {
            if offset == 0 && !visited.insert(path) {
                continue;
            }
            if let Some(entry) = self.files.get(path).and_then(|file| file.get(offset)) {
                pending.push((path, offset + 1));
                match entry.kind {
                    Kind::Heading(_) => elements.push(entry),
                    Kind::Include => {
                        if let Some((resolved, _)) = self.files.get_key_value(&entry.name) {
                            pending.push((resolved, 0));
                        } else if let Some(parent) = Path::new(path).parent()
                            && let Some(relative) = parent.join(&entry.name).to_str()
                            && let Some((resolved, _)) = self.files.get_key_value(relative)
                        {
                            pending.push((resolved, 0));
                        }
                    }
                    _ => {}
                }
            }
        }
        for (path, entries) in &self.files {
            if !visited.contains(path.as_str()) {
                elements.extend(
                    entries
                        .iter()
                        .filter(|entry| matches!(entry.kind, Kind::Heading(_))),
                );
            }
        }
        elements
    }
}

pub(crate) fn read_source(root: &rustix::fd::OwnedFd, path: &str, limit: usize) -> Option<String> {
    let mut components = Path::new(path).components().peekable();
    let mut parent = None;
    while let Some(Component::Normal(name)) = components.next() {
        let fd = parent.as_ref().unwrap_or(root);
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        if components.peek().is_some() {
            parent = Some(openat(fd, name, flags | OFlags::DIRECTORY, Mode::empty()).ok()?);
        } else {
            let file = File::from(openat(fd, name, flags, Mode::empty()).ok()?);
            let info = file.metadata().ok()?;
            if !info.is_file() || info.len() > limit as u64 {
                return None;
            }
            let mut text = String::new();
            file.take(limit as u64 + 1).read_to_string(&mut text).ok()?;
            return (text.len() <= limit && !text.contains('\0')).then_some(text);
        }
    }
    None
}

#[derive(Default)]
struct Position {
    offset: usize,
    line: u32,
    column: u32,
}

impl Position {
    fn location(&mut self, path: &str, text: &str, offset: usize) -> Location {
        for character in text[self.offset..offset].chars() {
            if character == '\n' {
                self.line += 1;
                self.column = 0;
            } else {
                self.column += 1;
            }
        }
        self.offset = offset;
        Location {
            path: path.into(),
            line: Some(self.line + 1),
            column: Some(self.column + 1),
        }
    }
}

fn compact(text: &str, limit: usize) -> String {
    text.split_whitespace()
        .flat_map(|word| std::iter::once(' ').chain(word.chars()))
        .skip(1)
        .take(limit)
        .collect()
}

fn skip_space(mut input: &str) -> &str {
    loop {
        input = input.trim_start();
        let Some(comment) = input.strip_prefix('%') else {
            return input;
        };
        input = comment.split_once('\n').map_or("", |(_, suffix)| suffix);
    }
}

pub(super) fn group(input: &str, open: u8, close: u8) -> Option<(&str, &str)> {
    if input.as_bytes().first() != Some(&open) {
        return None;
    }
    let mut depth = 1;
    let mut braces = 0;
    let mut escape = false;
    let mut comment = false;
    for (offset, byte) in input.bytes().enumerate().skip(1) {
        if comment {
            comment = byte != b'\n';
        } else if escape {
            escape = false;
        } else if byte == b'\\' {
            escape = true;
        } else if byte == b'%' {
            comment = true;
        } else if open == b'[' && byte == b'{' {
            braces += 1;
        } else if open == b'[' && byte == b'}' {
            braces = i32::max(braces - 1, 0);
        } else if braces == 0 && byte == open {
            depth += 1;
        } else if braces == 0 && byte == close {
            depth -= 1;
            if depth == 0 {
                return Some((&input[1..offset], &input[offset + 1..]));
            }
        }
    }
    None
}

pub(super) fn arguments(mut rest: &str) -> &str {
    rest = skip_space(rest.strip_prefix('*').unwrap_or(rest));
    while let Some((_, tail)) = group(rest, b'[', b']') {
        rest = skip_space(tail);
    }
    rest
}

pub(super) fn command(input: &str) -> (&str, &str) {
    let end = input.bytes().take_while(u8::is_ascii_alphabetic).count();
    if end == 0 {
        let width = input.chars().next().map_or(0, char::len_utf8);
        input.split_at(width)
    } else {
        input.split_at(end)
    }
}

fn latex(path: &str, text: &str) -> Vec<Symbol> {
    let mut symbols = Vec::new();
    let mut position = Position::default();
    let mut rest = text;
    while let Some(offset) = rest.find(['\\', '%']) {
        rest = &rest[offset..];
        let at = text.len() - rest.len();
        if rest.starts_with('%') {
            rest = rest.split_once('\n').map_or("", |(_, suffix)| suffix);
            continue;
        }
        let (name, tail) = command(&rest[1..]);
        rest = tail;
        if name == "verb" {
            let body = tail.strip_prefix('*').unwrap_or(tail);
            if let Some(delimiter) = body.chars().next().filter(|c| !c.is_whitespace()) {
                rest = body[delimiter.len_utf8()..]
                    .split_once(delimiter)
                    .map_or("", |(_, suffix)| suffix);
            }
            continue;
        }
        let kind = match name {
            "part" => Kind::Heading(0),
            "chapter" => Kind::Heading(1),
            "section" => Kind::Heading(2),
            "subsection" => Kind::Heading(3),
            "subsubsection" => Kind::Heading(4),
            "paragraph" | "subparagraph" => Kind::Heading(5),
            "label" => Kind::Label,
            "bibitem" => Kind::Citation,
            "input" | "include" | "subfile" => Kind::Include,
            "begin" => {
                if let Some((environment, suffix)) = group(arguments(tail), b'{', b'}')
                    && matches!(
                        environment,
                        "verbatim" | "verbatim*" | "lstlisting" | "minted" | "comment"
                    )
                {
                    let end = format!("\\end{{{environment}}}");
                    rest = suffix
                        .split_once(&end)
                        .map_or("", |(_, remainder)| remainder);
                }
                continue;
            }
            _ => continue,
        };
        let input = arguments(tail);
        let (value, suffix) = if input.starts_with('{') {
            let Some(group) = group(input, b'{', b'}') else {
                break;
            };
            group
        } else if kind == Kind::Include {
            let end = input
                .find(|c: char| c.is_whitespace() || c == '%')
                .unwrap_or(input.len());
            input.split_at(end)
        } else {
            continue;
        };
        rest = suffix;
        let mut value = compact(value, MAX_TITLE);
        if value.is_empty() {
            continue;
        }
        if kind == Kind::Include {
            value = value.trim_start_matches("./").to_owned();
            if !value.ends_with(".tex") {
                value.push_str(".tex");
            }
        }
        symbols.push(Symbol {
            name: value,
            detail: String::new(),
            location: position.location(path, text, at),
            kind,
        });
    }
    symbols
}

fn bibliography(path: &str, text: &str) -> Vec<Symbol> {
    let mut symbols = Vec::new();
    let mut position = Position::default();
    let mut rest = text;
    while let Some(offset) = rest.find(['@', '%']) {
        rest = &rest[offset..];
        let at = text.len() - rest.len();
        if rest.starts_with('%') {
            rest = rest.split_once('\n').map_or("", |(_, suffix)| suffix);
            continue;
        }
        let (entry, tail) = command(&rest[1..]);
        rest = tail;
        let input = tail.trim_start();
        let Some(close) = input.as_bytes().first().and_then(|open| match open {
            b'{' => Some(b'}'),
            b'(' => Some(b')'),
            _ => None,
        }) else {
            continue;
        };
        let (body, suffix) = bib_value(input, close).unwrap_or((&input[1..], ""));
        rest = suffix;
        if matches!(
            entry.to_ascii_lowercase().as_str(),
            "comment" | "preamble" | "string" | ""
        ) {
            continue;
        }
        let Some((key, fields)) = body.split_once(',') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || key.len() > MAX_TITLE || key.contains(char::is_whitespace) {
            continue;
        }
        symbols.push(Symbol {
            name: key.into(),
            detail: bib_details(fields),
            location: position.location(path, text, at),
            kind: Kind::Citation,
        });
    }
    symbols
}

fn bib_value(input: &str, close: u8) -> Option<(&str, &str)> {
    let mut depth = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (offset, byte) in input.bytes().enumerate().skip(1) {
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'\\' => escaped = true,
            b'"' if depth == 0 && close != b'"' => quoted = !quoted,
            b'{' => depth += 1,
            byte if byte == close && depth == 0 && !quoted => {
                return Some((&input[1..offset], &input[offset + 1..]));
            }
            b'}' => depth = i32::max(depth - 1, 0),
            _ => {}
        }
    }
    None
}

fn bib_details(mut input: &str) -> String {
    let (mut title, mut author, mut year) = ("", "", "");
    while let Some((field, value)) = input.split_once('=') {
        let field = field.trim_matches(|c: char| c == ',' || c.is_whitespace());
        let value = value.trim_start();
        let (text, rest) = match value.as_bytes().first() {
            Some(b'{') => bib_value(value, b'}'),
            Some(b'"') => bib_value(value, b'"'),
            _ => Some(value.split_once(',').unwrap_or((value, ""))),
        }
        .unwrap_or(("", ""));
        if field.eq_ignore_ascii_case("title") {
            title = text;
        } else if field.eq_ignore_ascii_case("author") {
            author = text.split(" and ").next().unwrap_or(text);
        } else if field.eq_ignore_ascii_case("year") || field.eq_ignore_ascii_case("date") {
            year = text;
        }
        input = rest;
    }
    [compact(author, 60), compact(year, 12), compact(title, 130)]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outlines_included_sources_and_ignores_comments_and_literals() {
        let mut index = Index::default();
        index.update(
            "main.tex",
            r"\chapter{Start}
% \section{Comment}
\input{chapter}
\verb|\section{Literal}|
\section*[Short]{Final {title}}\label{sec:final}",
        );
        index.update("chapter.tex", "\\section{Included}");
        assert_eq!(
            index
                .outline("main.tex")
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            ["Start", "Included", "Final {title}"]
        );
        assert_eq!(
            index
                .symbols()
                .find(|e| e.kind == Kind::Label)
                .unwrap()
                .location
                .line,
            Some(5)
        );
    }

    #[test]
    fn indexes_bibliography_keys_and_details() {
        let entries = bibliography(
            "sources.bib",
            r#"@comment{Ignore, title={Text}}
@article{alpha-2025,author={Ada and Bea}, title="A {nested} title", year=2025}
@book(beta, title={A book, with punctuation})"#,
        );
        assert_eq!(entries[0].name, "alpha-2025");
        assert_eq!(entries[0].detail, "Ada · 2025 · A {nested} title");
        assert_eq!(entries[1].name, "beta");
    }
}
