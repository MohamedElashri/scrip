use std::cell::RefCell;
use std::collections::BTreeSet;
use std::future::{Future, ready};
use std::pin::Pin;
use std::rc::Rc;

use glib::subclass::prelude::*;
use gtk::{gio, glib};
use sourceview::prelude::*;
use sourceview::subclass::prelude::*;
use sourceview::{CompletionCell, CompletionColumn, CompletionContext, CompletionProposal};

use crate::project_index::{Index, Kind, arguments, command};

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Provider(pub RefCell<Option<Rc<RefCell<Index>>>>);

    #[glib::object_subclass]
    impl ObjectSubclass for Provider {
        const NAME: &'static str = "ScripKeyCompletionProvider";
        type Type = super::Provider;
        type Interfaces = (sourceview::CompletionProvider,);
    }

    impl ObjectImpl for Provider {}

    impl CompletionProviderImpl for Provider {
        fn is_trigger(&self, iter: &gtk::TextIter, c: char) -> bool {
            matches!(c, '{' | ',') && at_cursor(&iter.buffer()).is_some()
        }

        fn populate(&self, context: &CompletionContext) -> Result<gio::ListModel, glib::Error> {
            let entries = gio::ListStore::new::<super::Proposal>();
            self.fill(context, &entries);
            Ok(entries.upcast())
        }

        fn populate_future(
            &self,
            context: &CompletionContext,
        ) -> Pin<Box<dyn Future<Output = Result<gio::ListModel, glib::Error>>>> {
            Box::pin(ready(self.populate(context)))
        }

        fn refilter(&self, context: &CompletionContext, model: &gio::ListModel) {
            if let Some(model) = model.downcast_ref::<gio::ListStore>() {
                self.fill(context, model);
            }
        }

        fn display(
            &self,
            _: &CompletionContext,
            proposal: &CompletionProposal,
            cell: &CompletionCell,
        ) {
            let Some(proposal) = proposal.downcast_ref::<super::Proposal>() else {
                return;
            };
            let value = proposal.imp().0.borrow();
            match cell.column() {
                CompletionColumn::TypedText => cell.set_text(Some(&value.0)),
                CompletionColumn::Comment | CompletionColumn::Details => {
                    cell.set_text(Some(&value.1))
                }
                _ => cell.set_text(None),
            }
        }

        fn activate(&self, context: &CompletionContext, proposal: &CompletionProposal) {
            let Some(proposal) = proposal.downcast_ref::<super::Proposal>() else {
                return;
            };
            let Some(buffer) = context.buffer() else {
                return;
            };
            let Some(at) = at_cursor(buffer.upcast_ref()) else {
                return;
            };
            let buf = proposal.imp().0.borrow();
            if buf.2 != Some(at.kind) {
                return;
            }
            buffer.begin_user_action();
            let (mut start, mut end) = (at.start, at.end);
            buffer.delete(&mut start, &mut end);
            buffer.insert(&mut start, &buf.0);
            buffer.place_cursor(&start);
            buffer.end_user_action();
        }
    }

    impl Provider {
        fn fill(&self, context: &CompletionContext, model: &gio::ListStore) {
            let objects = self.completions(context);
            model.splice(0, model.n_items(), &objects);
        }

        fn completions(&self, context: &CompletionContext) -> Vec<super::Proposal> {
            let Some(buffer) = context.buffer() else {
                return Vec::new();
            };
            let Some(at) = at_cursor(buffer.upcast_ref()) else {
                return Vec::new();
            };
            let index = self.0.borrow();
            let Some(index) = index.as_ref() else {
                return Vec::new();
            };
            let index = index.borrow();
            let prefix = at.prefix.to_lowercase();
            let mut seen = BTreeSet::new();
            let mut suggestions = index
                .symbols()
                .filter(|entry| {
                    entry.kind == at.kind
                        && entry.name.to_lowercase().starts_with(&prefix)
                        && seen.insert(&entry.name)
                })
                .collect::<Vec<_>>();
            suggestions.sort_unstable_by(|a, b| a.name.cmp(&b.name));
            suggestions
                .into_iter()
                .take(80)
                .map(|entry| {
                    let proposal: super::Proposal = glib::Object::new();
                    let detail = if entry.detail.is_empty() {
                        format!(
                            "{}:{}",
                            entry.location.path,
                            entry.location.line.unwrap_or(1)
                        )
                    } else {
                        entry.detail.clone()
                    };
                    proposal
                        .imp()
                        .0
                        .replace((entry.name.clone(), detail, Some(entry.kind)));
                    proposal
                })
                .collect()
        }
    }

    #[derive(Default)]
    pub struct Proposal(pub RefCell<(String, String, Option<Kind>)>);

    #[glib::object_subclass]
    impl ObjectSubclass for Proposal {
        const NAME: &'static str = "ScripKeyCompletionProposal";
        type Type = super::Proposal;
        type Interfaces = (sourceview::CompletionProposal,);
    }

    impl ObjectImpl for Proposal {}
    impl CompletionProposalImpl for Proposal {}
}

glib::wrapper! {
    pub struct Provider(ObjectSubclass<imp::Provider>) @implements sourceview::CompletionProvider;
}

glib::wrapper! {
    pub struct Proposal(ObjectSubclass<imp::Proposal>) @implements sourceview::CompletionProposal;
}

impl Provider {
    pub fn new(index: Rc<RefCell<Index>>) -> Self {
        let provider: Self = glib::Object::new();
        provider.imp().0.replace(Some(index));
        provider
    }
}

pub struct KeyRange {
    pub kind: Kind,
    pub prefix: String,
    pub start: gtk::TextIter,
    pub end: gtk::TextIter,
}

pub fn at_cursor(buffer: &gtk::TextBuffer) -> Option<KeyRange> {
    let cursor = buffer.iter_at_mark(&buffer.get_insert());
    let before = buffer.iter_at_offset((cursor.offset() - 4096).max(0));
    let input = buffer.text(&before, &cursor, false);
    let (kind, prefix) = reference(&input)?;
    let mut start = cursor;
    start.backward_chars(prefix.chars().count() as i32);
    let mut end = cursor;
    while !end.is_end() && end.offset() - cursor.offset() < 200 && key_character(end.char()) {
        end.forward_char();
    }
    Some(KeyRange {
        kind,
        prefix: prefix.into(),
        start,
        end,
    })
}

fn key_character(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, ':' | '_' | '-' | '.' | '/' | '+' | '@')
}

fn reference(input: &str) -> Option<(Kind, &str)> {
    fn escaped(text: &str, position: usize) -> bool {
        text[..position]
            .bytes()
            .rev()
            .take_while(|byte| *byte == b'\\')
            .count()
            % 2
            == 1
    }
    fn commented(text: &str) -> bool {
        let line = text.rsplit('\n').next().unwrap_or(text);
        line.match_indices('%')
            .any(|(position, _)| !escaped(line, position))
    }
    if commented(input) {
        return None;
    }
    for (at, _) in input.rmatch_indices('\\') {
        if escaped(input, at) || commented(&input[..at]) {
            continue;
        }
        let (command, tail) = command(&input[at + 1..]);
        let kind = match command {
            "cite" | "citep" | "citet" | "textcite" | "parencite" | "autocite" | "footcite"
            | "smartcite" | "Cite" | "Citep" | "Citet" | "Textcite" | "Parencite" | "nocite" => {
                Kind::Citation
            }
            "ref" | "eqref" | "pageref" | "autoref" | "cref" | "Cref" | "namecref" | "nameref"
            | "vref" => Kind::Label,
            _ => continue,
        };
        if let Some(value) = arguments(tail).strip_prefix('{')
            && value
                .chars()
                .all(|c| key_character(c) || c == ',' || c.is_whitespace())
        {
            let prefix = value.rsplit(',').next()?.trim_start();
            if prefix.chars().all(key_character) {
                return Some((kind, prefix));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_only_the_current_reference_key() {
        assert_eq!(
            reference(r"\textcite[see][p. 10]{first, second-"),
            Some((Kind::Citation, "second-"))
        );
        assert_eq!(reference("\\eqref{eq:δ"), Some((Kind::Label, "eq:δ")));
        assert_eq!(reference(r"\cite{done} prose"), None);
        assert_eq!(reference(r"% \cite{commented"), None);
        assert_eq!(reference(r"\\cite{literal"), None);
    }
}
