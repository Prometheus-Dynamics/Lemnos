# JOB-BELL: a consumer's job post wakes the producer, run sheet (untested on board)

Status: untested on board. Everything below ran on the PC only:

- the host stress test (`engine/host/tests/stream_job_bell.rs`): real clock and tick loop, a producer
  whose only deadline while its consumer rings is a 30 s backstop;
- the loom models (`shm/ring-doorbell/tests/job_model.rs`);
- the usb-gadget deadline test (`drivers/usb-gadget/src/serve_tests.rs`);
- the QEMU gadget check (`testing/qemu/run.sh --only gadget`), directional, three base and three new
  runs alternated: idle wakes per second with a consumer holding the data stream went from about
  3400 to 12 (the same as with no consumer), and echoes in 2 s from about 850 to about 1600.

## What the board needs

- The gadget board file and a client of this revision or later (one that sends StreamOpenBell). An
  older client is served by the 1 ms poll, as before.

## Checks

1. With the USB host attached and a consumer holding the gadget's data stream and posting nothing,
   count `lemnosd`'s wake-ups for 10 s (`/proc/<pid>/task/*/status`, the context-switch counts):
   no more than with no consumer, within a few per second.
2. The echo run of the gadget check: every echo returns and the run passes. Note echoes per second.
3. Repeat check 2 with a client of the base revision (no bell): it passes too, served by the poll.

Report timings only from the bench board, with the host lock held.
