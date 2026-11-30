# SHARED-BE: two cameras through one PiSP back end, run sheet (untested on board)

Status: untested on board. Everything below ran only in the simulation
(`testing/crates/camera-proof/tests/chain_shared_be.rs`, on the PC's dma-heap) and in the driver's
unit tests (`drivers/pisp/src/be_device/tests.rs`, two-source lend stand-in).

## What the board needs

- Two cameras on the board's two CSI-2 receivers. Each receiver links its own front end, and both
  front ends link the one back end, which names `lend = "output0"`.
- The back end's `config` stream with at least 4 job slots (2 per camera); `validate` warns below that.

## Checks

1. `lemnos-ctl validate` on the board file: no refusal and no job-slot warning.
2. `camera.isp/1 info` on the back end: `input_lend = true`, `lent_sources = 2`, source 0 being the
   first front end in board order.
3. One consumer runs both chains and alternates back-end jobs, `lent_source` 0 for the first camera's
   front-end frames and 1 for the second's. For 600 frames per camera:
   - every back-end frame carries its job's identity;
   - each camera's front-end sequences have no gap, and its back-end frames hold the sensor period
     within 10 %;
   - `counters.lent_by_source` reads `[600, 600, 0, 0]`.
4. Stop the second camera's sensor (camera.sensor/1 `stop`). The first camera keeps its period and has
   no gap for 600 more frames, and `lent_by_source[1]` does not move.
5. A job naming `lent_source = 2` ends `bad-config`; no frame comes from it and the back end's stream
   goes on.

Report timings only from the bench board, with the host lock held.
