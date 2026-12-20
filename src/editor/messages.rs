//! Messages, drawn from `ext_messages`.
//!
//! With the extension on, Neovim draws no message area at all: it sends `msg_show` and
//! expects the client to place the lines. What arrives is a stream of line fragments —
//! `append` continues the last line (`:echon`), `replace_last` replaces the message the
//! previous event added — so this keeps messages, each of which may grow to several lines.

use crate::bridge::MessageId;
use crate::bridge::MessageKind;
use crate::bridge::StyledContent;

/// One message: the kind Neovim gave it and the lines it has grown to.
#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub kind: MessageKind,
    pub lines: Vec<StyledContent>,
    /// The name Neovim knows this message by, when it re-sends itself with new text.
    pub id: Option<MessageId>,
}

/// The messages a client has to show, oldest first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Messages {
    messages: Vec<Message>,
    /// Whether what is shown is Neovim's history rather than live messages.
    ///
    /// `:messages` sends its whole history and then nothing else happens: no prompt waits
    /// for the user under `ext_messages`, so the client has to decide when the reading is
    /// done. This is what says a key press should take it away.
    paging: bool,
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
        id: Option<MessageId>,
    ) {
        // A message arriving over `:messages` replaces the history it interrupts: the
        // history was there to be read, and a message means the reading is over.
        if self.paging {
            self.messages.clear();
            self.paging = false;
        }
        self.add(kind, content, replace_last, append, id);
    }

    /// Replaces the band with Neovim's message history, as `:messages` asks.
    ///
    /// The entries are the same fragments `msg_show` sends, `append` and all, so they are
    /// joined the same way and land as the lines a pager would have printed.
    pub fn history(&mut self, entries: Vec<(MessageKind, StyledContent, bool)>) {
        self.messages.clear();
        for (kind, content, append) in entries {
            self.add(kind, content, false, append, None);
        }
        self.paging = true;
    }

    fn add(
        &mut self,
        kind: MessageKind,
        content: StyledContent,
        replace_last: bool,
        append: bool,
        id: Option<MessageId>,
    ) {
        let lines = split_lines(content);
        if lines.is_empty() {
            return;
        }

        // A message that names itself replaces the one showing under that name, wherever it
        // is: a progress message reports itself this way instead of printing a line per
        // update, and two of them can be updating at once.
        if let Some(id) = &id
            && let Some(named) =
                self.messages.iter_mut().find(|message| message.id.as_ref() == Some(id))
        {
            named.kind = kind;
            if append {
                continue_lines(named, lines);
            } else {
                named.lines = lines;
            }
            return;
        }

        if replace_last && !self.messages.is_empty() {
            let last = self.messages.last_mut().unwrap();
            last.kind = kind;
            last.lines = lines;
            return;
        }

        if append && !self.messages.is_empty() {
            continue_lines(self.messages.last_mut().unwrap(), lines);
            return;
        }

        self.messages.push(Message { kind, lines, id });
    }

    /// Drops everything, as `msg_clear` asks.
    pub fn clear(&mut self) {
        self.messages.clear();
        self.paging = false;
    }

    /// Whether `:messages` is what is on screen.
    pub fn paging(&self) -> bool { self.paging }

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

/// Continues a message with more fragments: the first joins the line being written, the rest
/// start new lines of the same message.
fn continue_lines(message: &mut Message, mut lines: Vec<StyledContent>) {
    let mut first = lines.remove(0);
    match message.lines.last_mut() {
        Some(line) => {
            line.append(&mut first);
            // `:echon` appends once per redraw, so the runs are merged or a long line would
            // end up with a chunk per character batch.
            merge_runs(line);
        }
        None => message.lines.push(first),
    }
    message.lines.append(&mut lines);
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

    fn id(name: &str) -> MessageId { MessageId::Text(name.to_string()) }

    #[test]
    fn messages_keep_the_order_they_arrived_in() {
        let mut messages = Messages::default();
        messages.show(MessageKind::Echo, text("first"), false, false, None);
        messages.show(MessageKind::Error, text("second"), false, false, None);

        assert_eq!(2, messages.visible(10).len());
        assert_eq!(&text("second"), messages.visible(10)[1]);
    }

    #[test]
    fn append_continues_the_last_line() {
        let mut messages = Messages::default();
        messages.show(MessageKind::Echo, text("Hel"), false, false, None);
        messages.show(MessageKind::Echo, text("lo"), false, true, None);

        let visible = messages.visible(10);
        assert_eq!(1, visible.len());
        assert_eq!(&text("Hello"), visible[0]);
    }

    #[test]
    fn replace_last_replaces_the_whole_message() {
        let mut messages = Messages::default();
        messages.show(MessageKind::Echo, text("one"), false, false, None);
        messages.show(MessageKind::Echo, text("two"), false, false, None);
        messages.show(MessageKind::Error, text("three"), true, false, None);

        let visible = messages.visible(10);
        assert_eq!(2, visible.len());
        assert_eq!(&text("one"), visible[0]);
        assert_eq!(&text("three"), visible[1]);
    }

    #[test]
    fn a_fragment_with_newlines_becomes_several_lines() {
        let mut messages = Messages::default();
        messages.show(MessageKind::Echo, text("a\nb\nc"), false, false, None);

        let visible = messages.visible(10);
        assert_eq!(3, visible.len());
        assert_eq!(&text("b"), visible[1]);
    }

    #[test]
    fn only_the_newest_lines_are_visible() {
        let mut messages = Messages::default();
        for line in ["one", "two", "three"] {
            messages.show(MessageKind::Echo, text(line), false, false, None);
        }

        let visible = messages.visible(2);
        assert_eq!(2, visible.len());
        assert_eq!(&text("three"), visible[1]);
    }

    #[test]
    fn a_named_message_replaces_the_one_showing_under_that_name() {
        let mut messages = Messages::default();
        messages.show(MessageKind::Echo, text("first"), false, false, None);
        messages.show(MessageKind::Echo, text("reading 1%"), false, false, Some(id("progress")));
        messages.show(MessageKind::Echo, text("reading 40%"), false, false, Some(id("progress")));
        messages.show(MessageKind::Echo, text("checking 0%"), false, false, Some(id("checking")));

        // Four events, three messages: the second progress update replaced the first, in the
        // place it already had, and the second named message is a message of its own.
        let visible = messages.visible(10);
        assert_eq!(3, visible.len());
        assert_eq!(&text("reading 40%"), visible[1]);
        assert_eq!(&text("checking 0%"), visible[2]);
    }

    #[test]
    fn a_named_message_that_appends_grows_the_one_it_names() {
        let mut messages = Messages::default();
        messages.show(MessageKind::Echo, text("done"), false, false, None);
        messages.show(MessageKind::Echo, text("read "), false, false, Some(id("progress")));
        messages.show(MessageKind::Echo, text("120 lines"), false, true, Some(id("progress")));

        let visible = messages.visible(10);
        assert_eq!(2, visible.len());
        assert_eq!(&text("read 120 lines"), visible[1]);
    }

    #[test]
    fn history_is_shown_as_a_pager_until_something_takes_it_away() {
        let mut messages = Messages::default();
        messages.show(MessageKind::Echo, text("live"), false, false, None);

        messages.history(vec![
            (MessageKind::Echo, text("first"), false),
            (MessageKind::Echo, text("second"), false),
        ]);

        // The history is what is on screen now, and it says so: that is what a key press
        // ends.
        assert!(messages.paging());
        let visible = messages.visible(10);
        assert_eq!(2, visible.len());
        assert_eq!(&text("first"), visible[0]);
        assert_eq!(&text("second"), visible[1]);

        // A new message means the reading is over, and `msg_clear` does the same.
        messages.show(MessageKind::Error, text("next"), false, false, None);
        assert!(!messages.paging());
        assert_eq!(&text("next"), messages.visible(10)[0]);

        messages.history(vec![(MessageKind::Echo, text("first"), false)]);
        assert!(messages.paging());
        messages.clear();
        assert!(!messages.paging());
        assert!(messages.is_empty());
    }

    #[test]
    fn a_history_entry_that_appends_continues_the_line_before_it() {
        let mut messages = Messages::default();
        messages.history(vec![
            (MessageKind::Echo, text("write "), false),
            (MessageKind::Echo, text("main.py"), true),
        ]);

        let visible = messages.visible(10);
        assert_eq!(1, visible.len());
        assert_eq!(&text("write main.py"), visible[0]);
    }

    #[test]
    fn clear_empties_the_list() {
        let mut messages = Messages::default();
        messages.show(MessageKind::Echo, text("gone"), false, false, None);
        messages.clear();

        assert!(messages.is_empty());
        assert!(messages.visible(10).is_empty());
    }
}
