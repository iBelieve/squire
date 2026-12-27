//! What an instance prints, for whoever started it: a launcher can have an
//! instance's lines come to it, rather than to the kernel's console
//! (`captured` in `wit/launch.wit`).

use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::task::{Context, Poll, Waker};

/// The most text it holds. What an instance prints beyond that is left out,
/// until some was taken.
const MAX_TEXT: usize = 256 << 10;

/// The most lines it holds, which may be empty.
const MAX_LINES: usize = 4096;

/// The lines an instance printed that nobody took yet.
#[derive(Default)]
pub(crate) struct Output(spin::Mutex<Lines>);

#[derive(Default)]
struct Lines {
    held: VecDeque<String>,
    /// The text in `held`, in bytes.
    size: usize,
    /// How many lines were left out after those.
    left_out: usize,
    /// How the instance's `run` ended, once it has.
    end: Option<Result<(), String>>,
    /// Who waits for a line, or the end.
    waiting: Vec<Waker>,
}

impl Output {
    /// Add a line.
    pub fn print(&self, line: String) {
        let mut lines = self.0.lock();
        // Once a line was left out, so are the next: in between, a line
        // would say how many.
        if lines.left_out > 0 || lines.held.len() >= MAX_LINES || lines.size + line.len() > MAX_TEXT {
            lines.left_out += 1;
            return;
        }
        lines.size += line.len();
        lines.held.push_back(line);
        Self::wake(lines);
    }

    /// The instance's `run` ended.
    pub fn end(&self, end: Result<(), String>) {
        let mut lines = self.0.lock();
        lines.end = Some(end);
        Self::wake(lines);
    }

    fn wake(mut lines: spin::MutexGuard<'_, Lines>) {
        let waiting = core::mem::take(&mut lines.waiting);
        // Wake outside the lock: a waker may do anything.
        drop(lines);
        for waker in waiting {
            waker.wake();
        }
    }

    /// How the instance's `run` ended, if it has.
    pub fn ended(&self) -> Option<Result<(), String>> {
        self.0.lock().end.clone()
    }

    /// Take the lines there are.
    pub fn take(&self) -> Vec<String> {
        let mut lines = self.0.lock();
        let mut taken: Vec<String> = core::mem::take(&mut lines.held).into();
        lines.size = 0;
        match core::mem::take(&mut lines.left_out) {
            0 => {}
            1 => taken.push("(1 line left out)".into()),
            n => taken.push(format!("({n} lines left out)")),
        }
        taken
    }

    /// Ready once there are lines, or the instance's `run` ended.
    pub fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<()> {
        let mut lines = self.0.lock();
        if !lines.held.is_empty() || lines.end.is_some() {
            return Poll::Ready(());
        }
        if !lines.waiting.iter().any(|w| w.will_wake(cx.waker())) {
            lines.waiting.push(cx.waker().clone());
        }
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    #[test]
    fn lines_come_in_order_and_then_the_end() {
        let output = Output::default();
        let mut cx = Context::from_waker(Waker::noop());
        assert!(output.poll_ready(&mut cx).is_pending());
        output.print("a".into());
        output.print(String::new());
        assert!(output.poll_ready(&mut cx).is_ready());
        assert_eq!(output.take(), vec!["a".to_string(), String::new()]);
        assert!(output.poll_ready(&mut cx).is_pending());
        output.end(Err("oops".into()));
        assert!(output.poll_ready(&mut cx).is_ready());
        assert_eq!(output.take(), Vec::<String>::new());
        assert_eq!(output.ended(), Some(Err("oops".into())));
    }

    #[test]
    fn what_nobody_takes_is_left_out_and_counted() {
        let output = Output::default();
        for _ in 0..3 {
            output.print("x".repeat(MAX_TEXT / 2));
        }
        // It would fit, but comes after one that did not.
        output.print("y".into());
        let lines = output.take();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[2], "(2 lines left out)");
        output.print("z".into());
        assert_eq!(output.take(), vec!["z".to_string()]);
    }
}
