# TRIAL-GIVE-BACK: a trial that hangs after its daemon starts falls back

Status: untested on board. The procedure is `I5f.md` step 2, which covers both halves.

What changed: the daemon used to give a trial's attempt back as soon as it started in the trial
slot. A trial that reached the daemon and then hung (watchdog reset) went back into itself forever:
each default boot took the attempt (`lemnos-slot-init`: "takes an attempt, 0 left; restarting into
it") and each trial boot gave it back. Now only a restart asked for through the daemon gives it
back, from the restart check; a reset never does.

Host side: `drivers/system-slots/src/tests.rs`
`a_trial_that_reaches_the_daemon_and_resets_on_each_boot_falls_back_with_no_further_trial`,
`with_one_attempt_a_trial_that_resets_after_the_daemon_starts_is_tried_once`,
`a_restart_the_trial_asks_for_gives_its_attempt_back_once_per_boot_and_at_most_its_attempts_times`.
With the old give-back put back, all three fail.

Board check (Pi `tryboot` record, `trial_attempts = 1`, as on the board that looped): trial a slot
whose service hangs the board after the daemon starts. Expect one trial boot, then the default
boot's console to say "the trial has no attempts left; booting the default", no `0 tryboot`
restart, and `list` to show the trial slot failed and `resolved` `fell-back`.
