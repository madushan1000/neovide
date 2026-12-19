//! Messages, drawn from `ext_messages`.
//!
//! With the extension on, Neovim draws no message area at all: it sends `msg_show` and
//! expects the client to place the lines. What arrives is a stream of line fragments —
//! `append` continues the last line (`:echon`), `replace_last` replaces the message the
//! previous event added — so this keeps messages, each of which may grow to several lines.

use crate::bridge::MessageKind;
use crate::bridge::StyledContent;

/// One message: the kind Neovim gave it and the lines it has grown to.
#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub kind: MessageKind,
    pub lines: Vec<StyledContent>,
}

/// The messages a client has to show, oldest first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Messages {
    messages: Vec<Message>,
}

impl Messages {
    /// Takes a `msg_show` payload.
    ///
    /// The content is one styled fragment; a fragment may itself carry newlines, which
    /// Neovim uses for messages it has already wrapped.
    pub fn show(
        &mut self,
        kind: MessageKind,
        content: StyledContent,
        replace_last: bool,
        append: bool,
    ) {
        let mut lines = split_lines(content);
        if lines.is_empty() {
            return;
        }

        if replace_last && !self.messages.is_empty() {
            let last = self.messages.last_mut().unwrap();
            last.kind = kind;
            last.lines.clear();
            last.lines.append(&mut lines);
            return;
        }

        if append && !self.messages.is_empty() {
            let last = self.messages.last_mut().unwrap();
            // The first fragment continues the line being written; the rest start new
            // ones, still as part of the same message.
            let mut first = lines.remove(0);
            match last.lines.last_mut() {
                Some(line) => {
                    line.append(&mut first);
                    // `:echon` appends once per redraw, so the runs are merged or a long
                    // line would end up with a chunk per character batch.
                    merge_runs(line);
                }
                None => last.lines.push(first),
            }
            last.lines.append(&mut lines);
            return;
        }

        self.messages.push(Message { kind, lines });
    }

    /// Drops everything, as `msg_clear` asks.
    pub fn clear(&mut self) { self.messages.clear(); }

    pub fn is_empty(&self) -> bool { self.messages.iter().all(|message| message.lines.is_empty()) }

    /// The visible lines, newest last, keeping at most `rows` of them.
    ///
    /// Neovim keeps the message area a few lines tall and lets older messages scroll off;
    /// showing the most recent lines is the same thing, at whatever height fits.
    pub fn visible(&self, rows: usize) -> Vec<&StyledContent> {
        let lines: Vec<&StyledContent> =
            self.messages.iter().flat_map(|message| message.lines.iter()).collect();
        let skip = lines.len().saturating_sub(rows);
        lines.into_iter().skip(skip).collect()
    }
}

/// Joins neighbouring runs that share an attribute.
fn merge_runs(line: &mut StyledContent) {
    let mut merged: StyledContent = Vec::with_capacity(line.len());
    for (attribute, text) in line.drain(..) {
        match merged.last_mut() {
            Some((last_attribute, last_text)) if *last_attribute == attribute => {
                last_text.push_str(&text);
            }
            _ => merged.push((attribute, text)),
        }
    }
    *line = merged;
}

/// Splits a styled fragment on the newlines inside it, one line per piece.
fn split_lines(content: StyledContent) -> Vec<StyledContent> {
    let mut lines: Vec<StyledContent> = vec![Vec::new()];
    for (attribute, text) in content {
        for (index, part) in text.split('\n').enumerate() {
            if index > 0 {
                lines.push(Vec::new());
            }
            if !part.is_empty() {
                lines.last_mut().unwrap().push((attribute, part.to_string()));
            }
        }
    }
    lines.retain(|line| !line.is_empty());
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(content: &str) -> StyledContent { vec![(0, content.to_string())] }

    #[test]
    fn messages_keep_the_order_they_arrived_in() {
        let mut messages = Messages::default();
        messages.show(MessageKind::Echo, text("first"), false, false);
        messages.show(MessageKind::Error, text("second"), false, false);

        assert_eq!(2, messages.visible(10).len());
        assert_eq!(&text("second"), messages.visible(10)[1]);
    }

    #[test]
    fn append_continues_the_last_line() {
        let mut messages = Messages::default();
        messages.show(MessageKind::Echo, text("Hel"), false, false);
        messages.show(MessageKind::Echo, text("lo"), false, true);

        let visible = messages.visible(10);
        assert_eq!(1, visible.len());
        assert_eq!(&text("Hello"), visible[0]);
    }

    #[test]
    fn replace_last_replaces_the_whole_message() {
        let mut messages = Messages::default();
        messages.show(MessageKind::Echo, text("one"), false, false);
        messages.show(MessageKind::Echo, text("two"), false, false);
        messages.show(MessageKind::Error, text("three"), true, false);

        let visible = messages.visible(10);
        assert_eq!(2, visible.len());
        assert_eq!(&text("one"), visible[0]);
        assert_eq!(&text("three"), visible[1]);
    }

    #[test]
    fn a_fragment_with_newlines_becomes_several_lines() {
        let mut messages = Messages::default();
        messages.show(MessageKind::Echo, text("a\nb\nc"), false, false);

        let visible = messages.visible(10);
        assert_eq!(3, visible.len());
        assert_eq!(&text("b"), visible[1]);
    }

    #[test]
    fn only_the_newest_lines_are_visible() {
        let mut messages = Messages::default();
        for line in ["one", "two", "three"] {
            messages.show(MessageKind::Echo, text(line), false, false);
        }

        let visible = messages.visible(2);
        assert_eq!(2, visible.len());
        assert_eq!(&text("three"), visible[1]);
    }

    #[test]
    fn clear_empties_the_list() {
        let mut messages = Messages::default();
        messages.show(MessageKind::Echo, text("gone"), false, false);
        messages.clear();

        assert!(messages.is_empty());
        assert!(messages.visible(10).is_empty());
    }
}
