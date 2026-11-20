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
/// what `Draw::Redraw` writes before a tick. ANSI; Windows' console has read it
/// since Windows 10.
pub const CLEAR: &str = "\x1b[H\x1b[2J";

/// Run `tick` every `every` until Ctrl+C or a tick that does not exit 0.
///
/// The interval is between the end of one tick and the start of the next, so
/// a slow read never overlaps the one after it. Ctrl+C during a tick drops
/// it — every read watched is a catalogue or statistics read, with nothing of
/// the user's to cancel at the server.
pub async fn watch<F, Fut>(every: Duration, draw: Draw, mut tick: F) -> crate::run::Exit
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = crate::run::Exit>,
{
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    loop {
        if draw == Draw::Redraw {
            print!("{CLEAR}");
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
