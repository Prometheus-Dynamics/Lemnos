# THROTTLED-READ board check

Verifies `rpi-throttled` (`system.throttled/1`) over the held `/dev/vcio` mailbox on a board
without clearing sticky bits.

**Status**: untested on board.

## Steps

1. Add a `rpi-throttled` device to the board file:

   ```toml
   [[devices]]
   id = "throttled"
   driver = "rpi-throttled"
   ```

2. Start `lemnosd` (dropping root after the root phase holds `/dev/vcio`). Confirm the daemon log
   records `root phase: throttled: /dev/vcio: held for throttled reads`.
3. Run `lemnos-ctl call throttled read` twice in a row, then compare `raw` against
   `lemnos-throttled` (or `vcgencmd get_throttled`):
   - `raw` matches the firmware word.
   - Each named boolean (`under_voltage_now`, `frequency_capped_now`, `throttled_now`,
     `soft_temperature_limit_now`, and the four `*_occurred` sticky bits) matches its bit.
   - Calling `read` multiple times does not clear any sticky `*_occurred` bit.
4. Run `lemnos-ctl show throttled` and confirm `health ok`, `location /dev/vcio`, and the
   `throttled` item are shown.
