# Recheck of 8c4fa62

Hold release. Three independent tests in `crates/flatfield-app/tests/recheck_final.rs` failed twice. They remain enabled. All files were disposable and all app audio was simulated.

## Critical and high

* **Critical, recording deleted.** `keep_personal_recording` creates a Laptop stereo autosave and adds `captures/concert-take-two.flac` containing the bytes `personal recording` to its work folder. Finish succeeds and the file is gone (ENOENT). Keep the file at that path, unchanged. The cleanup in `archive.rs` recognizes lowercase names containing `-take` even when no capture ever used that name.
* **Critical, louder playback allowed.** `quiet_level` opens the two-spot fixture with master gain 1, unmuted, both channel gains 0.0001 and an assumed calibrated 72 dB reading at 1 kHz. With correction plays normally and stops after 2,048 samples. At 0.001 on each channel, With correction renders again. Require Level before rendering. The difference of 0.0009 passes the absolute tolerance in `SinkGain::moved_from` even though the gain increased tenfold. The fake backend confirms rendering only. No physical SPL was measured.
* **High, unrelated file moved.** `remove_keeps_notes_in_place` resumes the packed two-spot fixture, drops the writer, writes `personal` to `Desk.flatfield.work/notes.txt` and clicks Home → Remove. The whole valid work folder moves, leaving ENOENT at the note's path. Leave that note in place. Permanent loss was not established.

## What held

* `seeded_histories` passed 1,000 histories in 11.91 seconds on RAM-backed storage with seed 1234567. Each records one or more synthetic sweeps, edits settings and scores, checks that another writer is refused, saves or drops the writer, opens and resumes. Endings comprised 204 interrupted Removes, 206 ordinary Undos, 194 Undos with an occupied name, 201 interrupted Undos and 195 expirations after 31 days. The interrupted cases construct the between-move disk states. The test checks Home discovery, latest notes, capture counts, scores, neighboring bytes, work cleanup and expired box counts.
* Seven earlier session regressions, the 20-stop Remove/Undo matrix and the trash rollback test passed. Separate storage injection covered 99 first-save and 120 repeat-save failures, 117 and 141 process deaths respectively, and seven large ZIP directory write failures.
* `redirected_save` occupied Desk.flatfield during autosave. Desk (2).flatfield became active and recent and refused another resume. Reopening it on Review, setting 1,750 Hz, leaving for Export, saving, reopening Home, removing and undoing retained the new path and the unrelated original bytes. The resumed fixture initially enters Measure, so the test reopens the packed file before editing.
* `export_again` saved three times, including after a folder rename. A hashless README and an edited README survived as (earlier) and (earlier 2) beside a new README with the solved summary. Existing export tests passed for the named notice, changed preset, read-only folder refusal and unrelated listed note.
* The pre-play change, reported mid-play change, reconnect at a different index and four device-state tests passed. Unchanged quiet volume played, and the gain comparator recognized a mute change.
* The existing 1,500 Hz solved score test passed. `exit_during_solve` invoked the window exit callback during solves at 1,650 and 2,250 Hz, waited for packing and reopened. Each setting persisted with no stale score.
* Formatting, diff whitespace and Clippy for all flatfield-app targets with warnings denied passed.

## Private playback

All three `just listen-real` runs passed without retries. Six 60-second stages (three idle and three with four load threads) each recorded 59 switches, 60.03 seconds audible, 0.10 ms maximum recorder gap, 2,908,160 frames written, zero reported underruns and 22,528 frames (469.3 ms) minimum sampled fill out of 24,576. The longest measured stop across 18 manual stops, volume changes and device removals was 11.8 ms against 100 ms.

That is strong evidence against app starvation in these runs. Fill is sampled after priming, ALSA reports only detected errors and frames written include queued data. Those counters cannot prove the queue was never empty between observations. The independent recorder found no gap above 5 ms. Host one-minute load at stage ends ranged from 4.15 to 16.01.

## Limits

No production changes, hardware, personal sessions, desktop sound server, external preset engines, full workspace suite or screenshots. The random histories use competing writer calls in one process. Storage errors, process deaths, read-only export directories and individual move stops were separate checks. No full disk, arbitrary simultaneous app scheduling, exhaustive file ownership combinations or permanent accumulation study. The seeded link was a neighboring link, not a redirected directory. The redirected save check navigated to Export and checked a later packed save. It did not begin another live measurement or export from the redirected fixture. No exhaustive ordering of Review edits. The exit test waits for packing after the callback, so it does not establish process termination at the one-second deadline. No live default-sink switch, mute cycle, change and return between observations, or physical volume changes before Level. Device selection and mute comparison were checked separately.
