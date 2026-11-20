# `cli/watch.rs`

`cli/watch.rs` — `--watch N` on `schemaic locks`, `statements` and `sessions`: the command run
again every N seconds until Ctrl+C. It knows nothing of what a tick reads — `run.rs`'s `watched`
hands it the whole runner as a closure (`cli/run.md`) — only how each tick reaches stdout, how
often, and how the loop ends.
**How a tick is laid out depends on where stdout goes**, which `draw_for(format, terminal)`
decides, pure. `table` and `vertical` are for a person, so on a terminal each tick is
`Draw::Redraw`: `CLEAR` — ANSI `\x1b[H\x1b[2J`, cursor home and screen cleared, which the
constant's doc says Windows' console has read since Windows 10 — written with `print!` before
every tick, the first included. Redirected, the same formats have no screen to clear and are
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
