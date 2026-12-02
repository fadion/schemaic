//! `--watch N` — re-run `locks`, `statements` or `sessions` every N seconds
//! until Ctrl+C.
//!
//! **How a tick is laid out depends on where it goes.** `table` and `vertical`
//! are for a person, so on a terminal each tick redraws the screen in place; a
//! redirected one has no screen to clear, and gets the ticks one after another
//! instead. `jsonl` and `csv` append one block per tick, so the output can be
//! piped and read as it comes. `json` is refused: a second array after the
//! first is no longer one JSON document, and `jsonl` is the stream form.
//!
//! **Ctrl+C is the way out, and it is not a failure**: exit 0, as `top` and
//! `watch` end. A tick that fails ends the watch with that tick's exit — a
//! server that went away is not something to keep printing past.

use std::time::Duration;

use crate::format::Format;

/// How each tick reaches stdout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Draw {
    /// Clear the terminal and draw the tick at the top.
    Redraw,
    /// Write the tick after the last one.
    Append,
}

/// What `--watch` does with `format` when stdout is (or is not) a terminal,
/// or why it cannot. Pure.
pub fn draw_for(format: Format, terminal: bool) -> Result<Draw, String> {
    match format {
        Format::Json => Err(
            "--watch writes one block per tick, and JSON is one document; \
             use --format jsonl"
                .to_string(),
        ),
        Format::Table | Format::Vertical if terminal => Ok(Draw::Redraw),
        Format::Table | Format::Vertical | Format::Jsonl | Format::Csv => Ok(Draw::Append),
    }
}

/// The terminal sequence that clears the screen and puts the cursor home —
/// what `Draw::Redraw` writes before a tick. ANSI: a Windows console reads it
/// only once the process has turned virtual-terminal processing on, which
/// [`watch`] asks for first ([`enable_escapes`]).
pub const CLEAR: &str = "\x1b[H\x1b[2J";

/// `draw` as it can be done here: a redraw only where `escapes` — asked once,
/// and only for a redraw — says the terminal will read [`CLEAR`] as a clear
/// rather than print it, else the ticks appended. Pure.
pub fn usable(draw: Draw, escapes: impl FnOnce() -> bool) -> Draw {
    match draw {
        Draw::Redraw if escapes() => Draw::Redraw,
        _ => Draw::Append,
    }
}

/// Turn on virtual-terminal processing for stdout's console, so it reads
/// [`CLEAR`]. Windows Terminal has it on already; the classic console host
/// (Windows 10's default) has it only for a process that asks, and printed the
/// escapes as `←[H←[2J` while the ticks piled up. `false` when stdout is no
/// console or the mode cannot be set.
#[cfg(windows)]
pub fn enable_escapes() -> bool {
    use windows_sys::Win32::System::Console::{
        ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle, STD_OUTPUT_HANDLE,
        SetConsoleMode,
    };
    // SAFETY: plain Win32 calls on this process's own standard handle; `mode`
    // is a local the call writes, and an invalid or non-console handle makes
    // the calls fail, which is answered `false`.
    unsafe {
        let out = GetStdHandle(STD_OUTPUT_HANDLE);
        let mut mode = 0;
        if GetConsoleMode(out, &mut mode) == 0 {
            return false;
        }
        mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING != 0
            || SetConsoleMode(out, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
    }
}

/// Every other terminal reads ANSI as it stands.
#[cfg(not(windows))]
pub fn enable_escapes() -> bool {
    true
}

/// Run `tick` every `every` until Ctrl+C or a tick that does not exit 0.
///
/// The interval is between the end of one tick and the start of the next, so
/// a slow read never overlaps the one after it. Ctrl+C during a tick drops
/// it — every read watched is a catalogue or statistics read, with nothing of
/// the user's to cancel at the server.
pub async fn watch<F, Fut>(every: Duration, draw: Draw, tick: F) -> crate::run::Exit
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = crate::run::Exit>,
{
    let draw = usable(draw, enable_escapes);
    watch_on(&mut std::io::stdout(), every, draw, tick).await
}

/// [`watch`], writing the clear to `out`. **The clear is flushed before the
/// tick runs**: a failing tick writes only to stderr, and a clear still in
/// stdout's buffer was flushed at exit — after the reason, wiping it.
async fn watch_on<W, F, Fut>(
    out: &mut W,
    every: Duration,
    draw: Draw,
    mut tick: F,
) -> crate::run::Exit
where
    W: std::io::Write,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = crate::run::Exit>,
{
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    loop {
        if draw == Draw::Redraw {
            // A screen that cannot be written to is no reason to stop the
            // watch: the tick's own write will meet the same and say so.
            let _ = out.write_all(CLEAR.as_bytes()).and_then(|()| out.flush());
        }
        let exit = tokio::select! {
            e = tick() => e,
            _ = &mut ctrl_c => return crate::run::Exit::Ok,
        };
        if exit != crate::run::Exit::Ok {
            return exit;
        }
        tokio::select! {
            _ = tokio::time::sleep(every) => {}
            _ = &mut ctrl_c => return crate::run::Exit::Ok,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_person_on_a_terminal_gets_a_redraw_and_a_pipe_gets_appended_blocks() {
        assert_eq!(draw_for(Format::Table, true), Ok(Draw::Redraw));
        assert_eq!(draw_for(Format::Vertical, true), Ok(Draw::Redraw));
        assert_eq!(draw_for(Format::Table, false), Ok(Draw::Append));
        assert_eq!(draw_for(Format::Jsonl, true), Ok(Draw::Append));
        assert_eq!(draw_for(Format::Csv, true), Ok(Draw::Append));
    }

    #[test]
    fn json_is_refused_and_pointed_at_jsonl() {
        assert!(draw_for(Format::Json, false).unwrap_err().contains("jsonl"));
    }

    /// A failing tick ends the watch with its exit, after one run.
    #[tokio::test(start_paused = true)]
    async fn a_failing_tick_ends_the_watch_with_its_exit() {
        let mut runs = 0;
        let exit = watch(Duration::from_secs(1), Draw::Append, || {
            runs += 1;
            async { crate::run::Exit::Failed }
        })
        .await;
        assert_eq!(exit, crate::run::Exit::Failed);
        assert_eq!(runs, 1);
    }

    /// A writer that tells what was flushed from what is still buffered.
    #[derive(Default)]
    struct Screen {
        buffered: Vec<u8>,
        flushed: Vec<u8>,
    }

    impl std::io::Write for Screen {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.buffered.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.flushed.append(&mut self.buffered);
            Ok(())
        }
    }

    /// **The clear is on the screen before the tick runs.** Written unflushed,
    /// it sat in stdout's buffer while a failing tick explained itself on
    /// stderr, and the flush at exit then wiped the explanation — a blank
    /// screen and exit 2 for `statements --watch` with the source off.
    #[tokio::test(start_paused = true)]
    async fn the_clear_is_flushed_before_a_tick_can_speak() {
        let screen = std::rc::Rc::new(std::cell::RefCell::new(Screen::default()));
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut out = SharedScreen(screen.clone());
        let exit = watch_on(&mut out, Duration::from_secs(1), Draw::Redraw, || {
            let s = screen.borrow();
            seen.borrow_mut()
                .push((s.flushed.clone(), s.buffered.clone()));
            async { crate::run::Exit::Usage }
        })
        .await;
        assert_eq!(exit, crate::run::Exit::Usage);
        assert_eq!(
            *seen.borrow(),
            vec![(CLEAR.as_bytes().to_vec(), Vec::new())],
            "the clear has to be flushed, nothing left behind to land after stderr"
        );
        let s = screen.borrow();
        assert!(s.buffered.is_empty());
    }

    /// Appending writes no clear at all.
    #[tokio::test(start_paused = true)]
    async fn appending_writes_no_clear() {
        let screen = std::rc::Rc::new(std::cell::RefCell::new(Screen::default()));
        let mut out = SharedScreen(screen.clone());
        watch_on(&mut out, Duration::from_secs(1), Draw::Append, || async {
            crate::run::Exit::Failed
        })
        .await;
        let s = screen.borrow();
        assert!(s.flushed.is_empty() && s.buffered.is_empty());
    }

    struct SharedScreen(std::rc::Rc<std::cell::RefCell<Screen>>);

    impl std::io::Write for SharedScreen {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().write(b)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.borrow_mut().flush()
        }
    }

    /// **A redraw needs a terminal that reads the escapes.** A legacy Windows
    /// console prints `←[H←[2J` and piles the ticks up unless the process
    /// turns virtual-terminal processing on; where that cannot be done, the
    /// ticks are appended instead of garbled.
    #[test]
    fn a_redraw_falls_back_to_appending_where_escapes_cannot_be_read() {
        assert_eq!(usable(Draw::Redraw, || true), Draw::Redraw);
        assert_eq!(usable(Draw::Redraw, || false), Draw::Append);
        assert_eq!(
            usable(Draw::Append, || panic!(
                "an append asks nothing of the console"
            )),
            Draw::Append
        );
    }

    /// Ticks repeat at the interval while they succeed.
    #[tokio::test(start_paused = true)]
    async fn ticks_repeat_while_they_succeed() {
        let mut runs = 0;
        let exit = watch(Duration::from_secs(5), Draw::Append, || {
            runs += 1;
            let n = runs;
            async move {
                if n < 3 {
                    crate::run::Exit::Ok
                } else {
                    crate::run::Exit::Usage
                }
            }
        })
        .await;
        assert_eq!(exit, crate::run::Exit::Usage);
        assert_eq!(runs, 3);
    }
}
