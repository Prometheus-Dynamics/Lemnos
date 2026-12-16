# lemnos-camera-sim

The camera chain on a PC: the real `lemnosd` service and the real sensor, power switch, receiver and
PiSP drivers over simulated buses. See the crate's documentation (`cargo doc`) and the testing guide's
section "The camera simulator" (`docs/testing.md`) for what is simulated and how the paces work.

Two ways in:

- `Sim::builder()` (in process): an instance with its own service, socket, clock, sensor, receiver
  switches and frame log. Two instances in one test process share no state.
- `offboard-daemon --pace real|lockstep`: the process's own chain, for the off-board pass. `lockstep`
  (the default) is the event-driven clock; `real` paces the frames on the sensor's frame period.

## The consumer's asserts, and the Lemnos test that pins each

The consumer's list of what it needs from this crate is kept with the work plan, not here. Each row
is one claim the consumer makes, and the test that makes it fail if the crate stops making it. Tests
are in `tests/instance.rs`.

| The consumer's assert or need | Lemnos test |
|---|---|
| Counters: each window interval within one line of the frame length, at least three windows | `paced_frames_fall_on_the_sensor_period_from_its_start_and_are_stamped_on_the_grid`, `the_frame_length_a_test_sets_moves_the_period_and_the_stamps_follow_it` |
| the period is the sensor's frame length times its line time, not the link's width x height / pixel rate | `the_period_is_the_sensors_frame_length_times_its_line_time` |
| a due frame with no free buffer is dropped and counted, never blocked or queued past the ring | `a_due_frame_with_no_free_buffer_is_dropped_and_counted_and_the_stream_continues` |
| all buffers held: frame dropped and counted, stream continues | `a_due_frame_with_no_free_buffer_is_dropped_and_counted_and_the_stream_continues` |
| stamps: interval within one line of the frame length; `timestamp_ns > 0` | `paced_frames_fall_on_the_sensor_period_from_its_start_and_are_stamped_on_the_grid`, `a_real_paced_stream_stamps_on_its_grid_and_counts_what_it_drops_in_the_sequence` (the host's clock) |
| reader gaps at most 250 ms over at least four seconds | `a_paced_stream_over_four_seconds_of_its_clock_has_no_gap_over_one_period` (the injected clock: how fast a loaded host keeps up is a measurement, not a gate test) |
| paced content: a reader's bytes are the producer's for the same frame id | `paced_frames_carry_the_bytes_of_their_identity` |
| per-instance state: no shared clock or names between two instances in one process | `two_instances_in_one_process_share_no_state` |
| lock-step: `next` advances exactly one frame, in order | `next_advances_exactly_one_frame_in_order` |
| lock-step: a control posted for frame k lands on exactly frame k | `a_control_posted_for_frame_k_lands_on_exactly_frame_k` |
| lock-step: a late control is refused `Late`; a bad value is refused `Value` | `a_late_control_is_refused_late_and_a_bad_value_is_refused_by_value` |
| sensor `Failed`: retried, stays bound, stream stays attached | `a_sensor_failure_keeps_the_stream_attached_and_is_cleared` |
| sensor `Gone`: gone until cleared, bound again after | `a_gone_sensor_stays_gone_until_cleared_and_answers_after`, `a_gone_synthetic_sensor_stays_gone_until_cleared_and_is_bound_again_after` |
| a synthetic sensor's fault while it streams: reported stalled within its watch (100 ms), resumed when cleared | `a_synthetic_sensor_that_fails_while_streaming_is_reported_stalled_then_resumed` |
| receiver start refused N times with `IO` | `a_refused_receiver_start_is_refused_with_io_the_number_of_times_asked` |
| receiver silent: no frames, no fault, first unmade sequence recorded | `a_silent_receiver_makes_no_frames_and_no_fault_and_records_the_first_unmade_frame` |
| receiver gone for good: `Health::Gone`, the failure rule applies | `a_gone_receiver_reports_gone_for_good` |
| receiver gone, board `auto_off_after`: stream ends device-failed | `a_gone_receiver_with_auto_off_ends_its_stream_device_failed` |
| consumer broke the rules: the next tick ends the consumer | `a_consumer_fault_ends_the_consumer_on_the_next_tick` |
| frame mean is black level plus signal, times exposure and gain, within 1.0 | `exposure_and_gain_scale_the_light_and_the_black_level_is_64` |
| dim is half of bright, within 2.0 | `exposure_and_gain_scale_the_light_and_the_black_level_is_64` |
| still frame: black level 64 | `exposure_and_gain_scale_the_light_and_the_black_level_is_64` |
| static ramp with bands every eight rows | `the_pattern_is_a_static_ramp_with_bands_every_eight_rows` |
| replay: `frames[n % len]` loops | `replay_plays_its_frames_in_turn_and_loops` |
| buffers: dma-heap or memfd, selectable; frames equal the reference row for row | `memfd_frames_equal_the_reference_row_for_row_and_dma_heap_is_used_or_refused` |

Synthetic sensor (`SimBuilder::synth`; tests in `tests/synth.rs`):

| The consumer's assert or need | Lemnos test |
|---|---|
| modes as data; the default table (320x40@120, 640x40@60, 320x40@240, 320x40@259.787) | `the_modes_are_data_and_the_default_table_is_the_consumers` |
| a delay of 0 is refused | `a_delay_of_zero_and_a_mode_that_cannot_pack_are_refused` |
| period is frame length x line time; a rate above the ceiling clamps, with `CLAMP_*` | `the_period_is_the_frame_length_times_the_line_time_and_a_rate_above_the_ceiling_clamps` |
| a value written in frame w shows on w + delay; read-back by frame, last written, write count | `each_control_shows_on_the_frame_its_delay_gives_and_reads_back_by_frame` |
| `post_values_for`: BUSY before the first frame and when full, INVALID_ARGUMENT once passed | `a_post_for_a_frame_is_held_and_lands_on_exactly_that_frame` |
| pixels from the settings in force: brightness scales with exposure and gain, clips at full scale | `brightness_follows_exposure_and_gain_by_the_law_and_clips_at_full_scale` |
| pattern scene and unequal per-colour sensitivity | `the_pattern_is_a_ramp_across_with_bands_of_eight_rows_and_unequal_colours` |
| two sensors on one board | `two_synthetic_cameras_on_one_board_are_their_own` |
| shared memory and dma-buf; paced on the period | `a_real_paced_synthetic_camera_runs_on_its_period_in_dma_buf_or_memfd` |
| with `vary_bytes`, frame n's bytes are `size - (n mod 4) * stride` | `with_vary_bytes_each_frames_bytes_follow_its_sequence` |
| sensor `Failed` refuses with `IO` until cleared | `a_failed_synthetic_sensor_refuses_with_io_until_cleared_and_its_frames_go_on` |
| `receiver_buffers(n)`: every receiver's frame stream has `n` buffers, as a board's stream `buffers` gives it, told in `describe`; 8 when unset; a count the stream can't have is refused at start (`tests/buffers.rs`) | `every_synthetic_cameras_receiver_has_the_buffers_asked_for_and_frames_flow`, `left_unset_the_receiver_has_the_reference_boards_eight`, `the_reference_camera_takes_the_count_too`, `a_count_the_stream_cannot_have_is_refused_at_start` |
| with `starts(n)`, the receiver says each frame's start before the frame, as a real receiver does from its frame start interrupt; the frame follows one period later in real time (at once in the stepped paces, which wait on frames); every `n`th start (sequences `n-1`, `2n-1`, ...) is abandoned and its frame never published (`n` 0: none) | `in_real_time_each_frame_is_told_at_its_start_and_every_fourth_start_is_abandoned`, `in_lock_step_a_frame_follows_its_start_at_once_and_a_frame_reader_is_not_held_up` (`tests/starts.rs`) |
| `SynthSensor::identity` and `SynthSensor::receiver_source`: optional sensor `identity` and receiver `source` (empty string: nothing wired; unset: `NOT_SUPPORTED`, matching `rp1-csi2`) | `identity_and_source_cover_match_mismatch_empty_and_unset` (`tests/identity.rs`) |
| `SynthSensor::unlinked` and `SimBuilder::unlinked_receiver` / `unlinked_receiver_with_source`: an unlinked sensor gives no chain, and leading unlinked receivers list before `cam0-receiver` | `an_unlinked_sensor_gives_no_chain_while_a_linked_sensor_streams`, `a_leading_unlinked_receiver_lists_before_the_linked_one_and_breaks_nothing` (`tests/unlinked.rs`) |

`sim.camera/1` over the socket (driver `camera-sim-control`; tests in `tests/control.rs`):

| The consumer's assert or need | Lemnos test |
|---|---|
| info: cameras, pace, law 1 (LEMNOS-BLACK64), black 64; a camera past the last is `NOT_FOUND` | `info_names_the_cameras_the_pace_and_the_law_and_a_camera_past_the_last_is_not_found` |
| pace set before a stream, `BUSY` while one runs | `the_pace_is_set_before_a_stream_and_refused_while_one_runs` |
| grant n, wait until latched; grants per camera; a frame past the 16 kept is `NOT_FOUND`; a wait past the deadline refused | `grants_are_per_camera_and_latched_reads_the_codes_a_frame_began_with` |
| a control set before the stream is in force on frame 0 | `a_value_set_before_the_stream_starts_is_in_force_on_frame_0` |
| `Failed` is health on the host's tick, stream attached, frames go on after; the other camera untouched | `a_failed_sensor_is_health_through_the_tick_and_its_stream_stays_attached` |
| STALLED_FROM kept through a resume, forgotten by the next pause; no frame at or past it read | `stalled_from_stays_until_the_next_pause_and_a_pause_is_one_cameras` |
| the call log in arrival order, taken | `the_call_log_is_in_arrival_order_and_taking_it_empties_it` |
| FAIL_STARTS and GONE_RECEIVER, per camera | `fail_starts_refuse_with_io_and_a_gone_receiver_reaches_the_host` |

PiSP blocks per instance (`SimBuilder::pisp`; tests in `testing/crates/camera-proof/tests/chain_instances.rs`):

| The consumer's assert or need | Lemnos test |
|---|---|
| two chains with PiSP blocks in one process, sharing nothing | `two_instances_with_their_own_pisp_blocks_each_pass_the_chain_proof_at_once` |
| two cameras on one board, each through its own front end, each at its own rate | `two_synthetic_cameras_on_one_board_each_run_through_their_own_front_end_at_once` |
| a back end five front ends link is refused at bind, naming the cause and every device | `a_back_end_five_front_ends_link_is_refused_at_bind_with_the_cause` |
| two cameras' jobs through one back end (`lent_source` 0 and 1) at full rate; cam1 paused leaves cam0 at full rate; a paused front end makes no frame and sets `stalled_from`; a source past the last is `bad-config` | `two_cameras_share_one_back_end_and_a_paused_one_leaves_the_other_at_full_rate` (`chain_shared_be.rs`, on the dma-heap) |
| the back end stopped and its streams opened again, on the same client and on a new one, with an output of the last open held and with a job in flight at the stop: each open runs its jobs, its first naming a buffer the driver took for the consumer before | `the_back_end_runs_jobs_after_a_stop_and_an_open_on_the_same_client_and_on_a_new_one` (`chain_be_reopen.rs`, on the dma-heap) |

## Not carried over

- The consumer's memory helper is not moved: the buffers are `Memory::DmaHeap` or `Memory::Memfd`.
- The frame lease a consumer holds is the client's `HeldFrame`.
- The job-ISP double stays with the consumer.
