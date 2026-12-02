# `cli/watch.rs`

`cli/watch.rs` — `--watch N` on `schemaic locks`, `statements` and `sessions`: the command run
again every N seconds until Ctrl+C. It knows nothing of what a tick reads — `run.rs`'s `watched`
hands it the whole runner as a closure (`cli/run.md`) — only how each tick reaches stdout, how
often, and how the loop ends.
**How a tick is laid out depends on where stdout goes**, which `draw_for(format, terminal)`
decides, pure. `table` and `vertical` are for a person, so on a terminal each tick is
`Draw::Redraw`: `CLEAR` — ANSI `\x1b[H\x1b[2J`, cursor home and screen cleared — written before
every tick, the first included. **A Windows console reads it only for a process that asks.** The
constant's doc used to say Windows' console had read it since Windows 10, which is true of Windows
Terminal and not of the classic console host (Windows 10's default), which interprets VT
sequences only once the process has set `ENABLE_VIRTUAL_TERMINAL_PROCESSING` — and otherwise
printed `←[H←[2J` while the ticks piled up. So `watch` first passes the draw through
`usable(draw, enable_escapes)`, pure: a redraw stays a redraw only if the closure says the escapes
will be read, and the closure is asked only for a redraw — an append touches no console mode
(`a_redraw_falls_back_to_appending_where_escapes_cannot_be_read`, whose append arm panics if
asked). `enable_escapes` on Windows is `GetStdHandle` → `GetConsoleMode` → `SetConsoleMode` with
the flag added, `true` if it was already on or the set took, `false` when stdout is no console or
either call fails — the ticks then appended rather than garbled; elsewhere it is `true`. It is
`schemaic-cli`'s one `unsafe` block outside a test, and the reason for its one platform dependency (`windows-sys`
0.61, `Win32_System_Console`, `cfg(windows)` — `cli/overview.md`). **The clear is flushed before
the tick runs**, which is why the loop is `watch_on(out, every, draw, tick)` behind the thin
`watch`, writing to any `io::Write`: it was `print!("{CLEAR}")`, and stdout is line-buffered while
`CLEAR` carries no newline, so it sat in the buffer. A failing tick writes only to stderr, and the
flush at exit then put the clear on the screen *after* the reason, wiping it — `statements --watch`
with the statistics source off was a blank screen and exit 2. A write or flush error on the clear
is ignored, not a reason to stop: the tick's own write meets the same and says so
(`the_clear_is_flushed_before_a_tick_can_speak`, against a writer that tells flushed bytes from
buffered ones; `appending_writes_no_clear`). Redirected, the same formats have no screen to clear and are
`Draw::Append`, one tick after another; `jsonl` and `csv` always append, one block per tick, so
the output can be piped and read as it comes. **`json` is refused**, with the sentence pointing at
`jsonl`: a second array after the first is no longer one JSON document, and `jsonl` is the stream
form. `watched` asks it before the first tick, so the refusal is exit 2 with nothing dialled
(`a_person_on_a_terminal_gets_a_redraw_and_a_pipe_gets_appended_blocks`,
`json_is_refused_and_pointed_at_jsonl`). Piped `--watch 1` was checked live as csv and jsonl,
appending one block a second.
**`watch(every, draw, tick)` runs the tick, then sleeps `every`, then runs it again** — the
interval is between the end of one tick and the start of the next, not a period, so a read slower
than the interval never overlaps the one after it, and the cadence stretches by however long each
tick takes. **A tick that does not exit 0 ends the watch with that tick's exit**: a server that
went away, or a statistics source that is off, is not something to keep printing past
(`a_failing_tick_ends_the_watch_with_its_exit`, `ticks_repeat_while_they_succeed`, both on tokio's
paused clock, so the sleeps cost no wall time).
**Ctrl+C is the way out and is not a failure** — exit 0, as `top` and `watch` end.
`tokio::signal::ctrl_c`, the reason the crate's tokio carries the `signal` feature, is pinned once
and raced against both the tick and the sleep, so it ends the loop wherever it lands. Ctrl+C
during a tick drops the tick's future rather than letting `with_deadline` unwind it: every read
watched is a catalogue or statistics read, with nothing of the user's to cancel at the server,
and none of their reads takes a token (`cli/deadline.md`). **Nothing tests the Ctrl+C path** —
the unit tests never send the signal, and it was not exercised live either, there being no way
to send one to a native process from the shell the change was checked in.
