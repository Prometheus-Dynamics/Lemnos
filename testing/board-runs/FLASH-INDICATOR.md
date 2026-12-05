# FLASH-INDICATOR: the flash looks on a real ring

Status: untested on board. The patterns, the state list, `link_lost` on a caller's going and the
same-state progress update are proved by the driver's tests (`drivers/indicator/src/pattern.rs`,
`drivers/indicator/tests/flash.rs`, `alloc.rs`). What only a ring can show is the look: colours,
brightness, smoothness at 50 frames a second, and that no state reads as off.

## What to check

On a board with an `indicator` on its LED ring, lemnosd at the rev under test, the board file's
lines from the approved table (the colours are a first reading, tuned here):

```toml
config = { done_ms = 0,
  "state.waiting" = "breathe #ffb060 period=3000",
  "state.connected" = "fade #ffb060 period=800",
  "state.backing_up" = "bar #00c0c0 off=#002020",
  "state.erasing" = "comet #ffa000 period=1200",
  "state.writing" = "bar #0040ff off=#000818 breathe=2000 fast=600",
  "state.verifying" = "bar #a040ff off=#100018",
  "state.done" = "bloom #00ff40 period=600",
  "state.link_lost" = "breathe #ff0000 period=2000",
  "state.write_failed" = "bar #ff0000 off=#200000",
  "state.verify_mismatch" = "halves #ff0000 #a040ff period=2000",
  "state.image_refused" = "solid #ff8000" }
```

1. Each state through `indicator/1` `set` (`lemnos-ctl call`), ten seconds each: the look matches
   the table, nothing flickers, and no state is ever dark.
2. `writing` with the progress stepped 0 to 1000 at ten a second: the bar grows, the breath speeds
   up smoothly, and no update makes the light jump.
3. A client sets `writing` and is killed: the ring goes to the red breath (`link_lost`) within a
   tick. A client that set `done` and is killed: green stays.
4. `write_failed` at 500: the red arc ends half way round.
5. Note the frame rate the strip takes (a breath redraws every 20 ms) and any tearing.

## The brightness ceiling

Untested on board. The cap, the lowest-wins rule, a holder's going and the board's `ceiling` are
proved by `drivers/indicator/tests/ceiling.rs` and `alloc.rs`. What only a board can show is the
draw.

6. The flasher's board file (`testing/boards/bcm2712-flasher.toml`, `ceiling = 32`) on a bench
   supply that trips with the ring at full: a whole-disk flash runs through every state without a
   trip, and each state can still be told from the others.
7. With a meter on the ring's supply, every LED white (`locate`, or an application frame of
   `#ffffff`): the draw at no ceiling, at 32 and at 0. The board file's figure of about 120 mA at
   32 is from the parts' usual rating, not a measurement; write the measured one here.
8. A client holds `hold_ceiling(8)` through the bridge and goes silent: the ring returns to the
   board's 32 when the bridge's lease drops it.
