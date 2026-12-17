//! A little colour for the human-readable output. It is off in --json, off when the output is not
//! a terminal (piped or redirected), and off when NO_COLOR is set to anything (https://no-color.org).
//! Plain ANSI SGR codes, so it adds no dependency and the binary stays small.

use std::fmt::{self, Display};
use std::io::IsTerminal;
use std::sync::OnceLock;

/// Where painted text is headed. stdout and stderr are judged on their own, so colour can be on
/// for one and off for the other — as when stdout is piped but errors still reach a terminal.
#[derive(Clone, Copy)]
enum Stream {
    Out,
    Err,
}

/// Whether to colour a stream, decided once: a terminal, and NO_COLOR unset or empty.
fn colouring(stream: Stream) -> bool {
    static OUT: OnceLock<bool> = OnceLock::new();
    static ERR: OnceLock<bool> = OnceLock::new();
    let allowed = || std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    match stream {
        Stream::Out => *OUT.get_or_init(|| std::io::stdout().is_terminal() && allowed()),
        Stream::Err => *ERR.get_or_init(|| std::io::stderr().is_terminal() && allowed()),
    }
}

/// Text wrapped in an SGR code — printed plain when colour is off for its stream. Styles nest:
/// `bold(ok(x))` is one bold-green run, since the outer wraps nothing but the inner.
pub struct Painted<T> {
    text: T,
    code: &'static str,
    stream: Stream,
}

impl<T> Painted<T> {
    /// Judge this against stderr's colour decision rather than stdout's.
    pub fn on_stderr(mut self) -> Self {
        self.stream = Stream::Err;
        self
    }
}

impl<T: Display> Display for Painted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if colouring(self.stream) {
            write!(f, "\x1b[{}m{}\x1b[0m", self.code, self.text)
        } else {
            self.text.fmt(f)
        }
    }
}

fn paint<T>(code: &'static str, text: T) -> Painted<T> {
    Painted { text, code, stream: Stream::Out }
}

// Semantic styles. Green is good, red is a failure, yellow wants attention, cyan is a URL or
// address, bold is what to read first, dim is a label or an aside.
pub fn ok<T>(text: T) -> Painted<T> {
    paint("32", text)
}
pub fn bad<T>(text: T) -> Painted<T> {
    paint("31", text)
}
pub fn warn<T>(text: T) -> Painted<T> {
    paint("33", text)
}
pub fn url<T>(text: T) -> Painted<T> {
    paint("36", text)
}
pub fn bold<T>(text: T) -> Painted<T> {
    paint("1", text)
}
pub fn dim<T>(text: T) -> Painted<T> {
    paint("2", text)
}
