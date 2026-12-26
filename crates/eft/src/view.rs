//! How `eft run` is shown: the box, or lines. The chat says what happened,
//! and each view shows it its own way.

use std::io;
use std::os::fd::RawFd;

use tui::{Fold, Print, Question, Style, Tui};

use crate::markdown::{Markdown, Piece};

/// What the box starts with, and a line you type after.
pub const PROMPT: &str = "❯ ";

/// What a piece of text is: in the box, each looks its own way, and an
/// empty line sets apart what is of another kind.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// What eft says of itself: the header and the help.
    Header,
    /// The model's text.
    Plain,
    /// What you sent.
    You,
    /// What the model thought.
    Thought,
    /// What the agent does.
    Doing,
    Ask,
    Error,
}

impl Kind {
    /// How text of this kind looks.
    pub fn style(self) -> Style {
        match self {
            Kind::Plain => Style::Plain,
            Kind::You => Style::You,
            Kind::Header | Kind::Thought | Kind::Doing => Style::Dim,
            Kind::Ask => Style::Ask,
            Kind::Error => Style::Error,
        }
    }
}

/// Shows what comes, in order.
pub trait Show {
    /// Shows `piece`, of what `kind` is.
    fn put(&mut self, kind: Kind, piece: Piece);

    /// Whether what is shown is at the start of a line.
    fn fresh(&self) -> bool;

    /// Whether the model's text is shown while it is written. If not, a reply
    /// is shown once it is whole.
    fn live(&self) -> bool {
        true
    }

    /// Shows what the model wrote since last time. `markdown` reads it.
    fn written(&mut self, markdown: &mut Markdown, text: &str);

    /// The model wrote all of its text.
    fn written_all(&mut self, markdown: &mut Markdown);

    /// Shows what a command printed since last time.
    fn printed(&mut self, text: &str);

    /// Shows `text`.
    fn say(&mut self, kind: Kind, text: &str) {
        self.put(kind, Piece::Text(kind.style(), text.to_string()));
    }

    /// Shows `text` as the start of a line. In the box, the other rows of
    /// the line start under what comes after it.
    fn lead(&mut self, kind: Kind, text: &str) {
        self.put(kind, Piece::Lead(kind.style(), text.to_string()));
    }

    /// Shows `text` on a line of its own.
    fn say_line(&mut self, kind: Kind, text: &str) {
        self.item(kind, "", text);
    }

    /// Shows `mark` and `text` on a line of their own, the text's other
    /// rows under its first.
    fn item(&mut self, kind: Kind, mark: &str, text: &str) {
        self.end_line(kind);
        self.lead(kind, mark);
        self.say(kind, text);
        self.say(kind, "\n");
    }

    /// Ends the line, if it is not at its start.
    fn end_line(&mut self, kind: Kind) {
        if !self.fresh() {
            self.say(kind, "\n");
        }
    }
}

/// All that the chat needs of its view: to show, to ask you, and to read
/// what you type. What only the box has does nothing with lines.
pub trait View: Show {
    /// Draws what changed since the last time. The box shows nothing new
    /// before, so this comes before anything that may take a while.
    fn draw(&mut self) {}

    /// A message is waited for.
    fn waits(&mut self) {}

    /// You sent `text`.
    fn sent(&mut self, _text: &str) {}

    /// A turn ended, as `text` says.
    fn worked(&mut self, _text: &str) {}

    /// Shows the whole of what the model wrote.
    fn reply(&mut self, text: &str);

    /// Whether the tool calls are on a line that counts them and opens on
    /// what each did. If not, it has to be said.
    fn folds(&self) -> bool {
        false
    }

    /// Whether the line of the tool calls still counts them.
    fn counting(&self) -> bool {
        false
    }

    /// Shows `fold`, the line of `group`, which counts its tool calls:
    /// a line that changes with each one, and ends when anything else
    /// comes. A click on it opens the group's calls.
    fn count_calls(&mut self, _group: usize, _fold: Fold) {}

    /// Shows anew the line of `group`, wherever it is.
    fn set_fold(&mut self, _group: usize, _fold: Fold) {}

    /// Clears the screen, for a new conversation.
    fn clear(&mut self) {}

    /// Shows `text` as a title.
    fn title(&mut self, _text: &str) {}

    /// Shows `rows` in a frame with `title`, set apart from what is around
    /// it.
    fn table(&mut self, _title: &str, _rows: &[(&str, &str)]) {}

    /// Says how long the turn runs, above the box, or nothing.
    fn counter(&mut self, _text: &str) {}

    /// Says what goes on, under the box.
    fn status(&mut self, _text: &str) {}

    /// An ask is about to be shown as lines: nothing typed before may
    /// answer it.
    fn before_ask(&mut self) {}

    /// Asks for an answer, to type.
    fn prompt(&mut self, _text: &str) {}

    /// Asks for one of the answers of `question`, which
    /// [`tui::Event::Chose`] gives. Nothing typed before may answer it.
    fn choose(&mut self, _question: Question) {}

    /// Says how long you have left to answer.
    fn time_left(&mut self, _text: &str) {}

    /// The ask is over: messages are typed again.
    fn after_ask(&mut self) {}

    /// The input ended while an ask waits.
    fn no_answer(&mut self, text: &str);

    /// Starts what you type with `text`.
    fn offer(&mut self, _text: &str) {}

    /// Whether you may type at any time, and not only when asked to. Then
    /// there is a counter too, which moves while a turn runs.
    fn always_reads(&self) -> bool {
        false
    }

    /// Reads what stdin has, waiting for it, and returns what you did.
    /// With lines, those you typed are for [`View::line`].
    fn read(&mut self) -> io::Result<Vec<tui::Event>>;

    /// The next line you typed, if there is one. At the `end` of the input
    /// it may lack its line end.
    fn line(&mut self, _end: bool) -> Option<String> {
        None
    }

    /// Readable when a signal came that [`View::signaled`] handles.
    fn signal_fd(&self) -> Option<RawFd> {
        None
    }

    fn signaled(&mut self) {}

    /// Gives the screen back to `eft` alone, until [`View::take_again`].
    fn give_back(&mut self) {}

    /// Has the screen again, with all that was shown meanwhile.
    fn take_again(&mut self) {}
}

/// The box, under the conversation.
pub struct Boxed<T = Tui> {
    pub tui: T,
    /// The kind of what the last line above the box started with.
    last: Option<Kind>,
    /// That line counts the tool calls that run now: it changes while they
    /// come.
    counting: bool,
}

impl<T: Print> Boxed<T> {
    pub fn new(tui: T) -> Boxed<T> {
        Boxed {
            tui,
            last: None,
            counting: false,
        }
    }

    /// What comes after the count of the tool calls ends it.
    fn end_count(&mut self) {
        if std::mem::take(&mut self.counting) {
            self.tui.print(Style::Plain, "\n");
        }
    }

    /// Starts a line of `kind`: after one of another kind, an empty line
    /// sets it apart.
    fn set_apart(&mut self, kind: Kind) {
        if self.last.is_some_and(|last| last != kind) {
            self.tui.print(Style::Plain, "\n");
        }
        self.last = Some(kind);
    }

    /// Shows the model's text as the Markdown it is.
    fn show(&mut self, pieces: Vec<Piece>) {
        for piece in pieces {
            self.put(Kind::Plain, piece);
        }
    }

    /// See [`View::table`].
    pub fn frame(&mut self, title: &str, rows: &[(&str, &str)]) {
        self.end_line(Kind::Header);
        self.end_count();
        self.tui.print(Style::Plain, "\n");
        self.tui.table(title, rows);
        self.last = Some(Kind::Header);
    }

    /// See [`View::count_calls`].
    pub fn count(&mut self, group: usize, fold: Fold) {
        if !std::mem::replace(&mut self.counting, true) {
            if !self.tui.at_line_start() {
                self.tui.print(Style::Plain, "\n");
            }
            self.set_apart(Kind::Doing);
        }
        self.tui.fold_line(group, fold);
    }
}

impl<T: Print> Show for Boxed<T> {
    fn put(&mut self, kind: Kind, piece: Piece) {
        let text = match &piece {
            Piece::Text(_, text) | Piece::Lead(_, text) => Some(text.as_str()),
            Piece::Rule(_) | Piece::Table(_) => None,
        };
        if text == Some("") {
            return;
        }
        self.end_count();
        // A line starts: a rule and a table each start one, and text does
        // if it is more than a line's end.
        if self.tui.at_line_start() && text.is_none_or(|t| !t.trim_matches('\n').is_empty()) {
            self.set_apart(kind);
        }
        match piece {
            Piece::Text(style, text) => self.tui.print(style, &text),
            Piece::Lead(style, text) => self.tui.lead(style, &text),
            Piece::Rule(style) => self.tui.rule(style),
            Piece::Table(grid) => self.tui.grid(grid),
        }
    }

    fn fresh(&self) -> bool {
        self.counting || self.tui.at_line_start()
    }

    fn written(&mut self, markdown: &mut Markdown, text: &str) {
        self.show(markdown.push(text));
    }

    fn written_all(&mut self, markdown: &mut Markdown) {
        // What the Markdown held back, since no more of the text comes.
        self.show(markdown.end());
        self.end_line(Kind::Doing);
    }

    /// The line of the command's group opens on the last of it.
    fn printed(&mut self, _text: &str) {}
}

impl View for Boxed {
    fn draw(&mut self) {
        self.tui.draw();
    }

    /// Above the box, as a terminal would echo it.
    fn sent(&mut self, text: &str) {
        self.item(Kind::You, PROMPT, &text.replace('\n', "\n  "));
    }

    fn worked(&mut self, text: &str) {
        self.say_line(Kind::Doing, text);
    }

    fn reply(&mut self, text: &str) {
        self.end_line(Kind::Plain);
        let mut markdown = Markdown::default();
        let mut pieces = markdown.push(text);
        pieces.extend(markdown.end());
        self.show(pieces);
        self.end_line(Kind::Plain);
    }

    fn folds(&self) -> bool {
        true
    }

    fn counting(&self) -> bool {
        self.counting
    }

    fn count_calls(&mut self, group: usize, fold: Fold) {
        self.count(group, fold);
    }

    fn set_fold(&mut self, group: usize, fold: Fold) {
        self.tui.set_fold(group, fold);
    }

    fn clear(&mut self) {
        self.tui.clear();
        (self.last, self.counting) = (None, false);
    }

    fn title(&mut self, text: &str) {
        self.tui.title(text);
    }

    fn table(&mut self, title: &str, rows: &[(&str, &str)]) {
        self.frame(title, rows);
    }

    fn counter(&mut self, text: &str) {
        self.tui.set_doing(text);
    }

    fn status(&mut self, text: &str) {
        self.tui.set_status(text);
    }

    /// In place of the box, where what you were typing waits.
    fn choose(&mut self, question: Question) {
        self.tui.ask(question);
    }

    fn time_left(&mut self, text: &str) {
        self.tui.set_note(text);
    }

    fn after_ask(&mut self) {
        self.tui.unask();
        self.tui.draw();
    }

    fn no_answer(&mut self, text: &str) {
        self.say_line(Kind::Ask, text);
    }

    fn offer(&mut self, text: &str) {
        self.tui.set_text(text);
    }

    fn always_reads(&self) -> bool {
        true
    }

    fn read(&mut self) -> io::Result<Vec<tui::Event>> {
        self.tui.read()
    }

    fn signal_fd(&self) -> Option<RawFd> {
        Some(self.tui.signal_fd())
    }

    fn signaled(&mut self) {
        self.tui.signaled();
    }

    fn give_back(&mut self) {
        self.tui.give_back();
    }

    fn take_again(&mut self) {
        self.tui.take_again();
    }
}
