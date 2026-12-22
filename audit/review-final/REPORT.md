# Independent review of Flatfield 7ae1fe2

## Critical and high findings

Hold release. These regressions use scratch files and a fake backend. No production code changed. Test names beginning with `review_` are in `crates/flatfield-session/tests/session_checks.rs`. The others are in `crates/flatfield-app/tests/review_final.rs`.

### Critical — Listen accepts a stale Level check

`listen_volume_trip_must_invalidate_level` opens the two-spot fixture, supplies a calibrated 72 dB reading at 1 kHz, clicks With correction and returns the real volume-change error from a fake backend. Even after the warning appeared, `ready_to_measure()` succeeded. The next Listen request can use the old digital ceiling at the new physical volume. Require a new Level check before either playback or measurement.

`listen/panel.rs` lines 193–202 only copy the error into the panel. In `flatfield-audio/src/listen.rs` lines 205–213 the watcher takes the current sink gain as its baseline each time. That also leaves a gap for changes between Level and the first play. The regression proves the gate remains open after a reported change. It does not measure acoustic output.

### Critical — unrelated files removed during save and recovery

Each row is an independent failure in `flatfield-session/src/archive.rs`. The expected outcome in every case is unchanged bytes at the original path, including on failure.

| Regression | Input and action | Observed |
| --- | --- | --- |
| `review_save_leaves_unrelated_neighbor_alone` | Save Desk.flatfield beside Desk.flatfield.notes.tmp on Linux | The draft disappears. `clear_unlocked` accepts any intervening text. |
| `review_invalid_work_folder_is_untouched` | Resume Desk.flatfield with only Desk.flatfield.work/draft.tmp present | Open fails after `init_dirs` has deleted the draft. |
| `review_recovery_preserves_unrelated_recordings` | Add captures/original.wav to a valid interrupted autosave and resume | Resume removes every unlisted file, including this WAV. |
| `review_finish_preserves_added_files` | Add notes.txt beside a live work manifest and finish | Recursive cleanup deletes the note. |
| `review_finish_preserves_new_occupant` | Create an autosave, put unrelated bytes at its previously free archive path, finish | The final rename overwrites those bytes. |
| `review_drop_preserves_existing_nonempty_lock_file` | Put notes in Desk.flatfield.lock, acquire and drop the packed lock | Drop unlinks the preexisting file. |

Restrict cleanup to files the writer can identify as its own. Validate a work tree before changing it. Publish a new archive without replacing a newly occupied name. Retain unknown files even in an otherwise valid work tree.

### Critical — Home moves or expires unrelated data

* `stale_recent_cannot_trash_a_replacement` loads a real Desk.flatfield into Home, replaces it with the bytes “personal” and clicks Remove. The replacement disappears from its original path. Revalidate the selected item before moving anything.
* `remove_preserves_foreign_work_neighbor` puts notes.txt in an unrelated Desk.flatfield.work beside a valid archive. Home → Remove moves that folder too. Leave unrecognized neighbors in place.
* `cleanup_preserves_unowned_work_tree` puts only Desk.flatfield.work/notes.txt under a 31-day-old .flatfield-removed/123-4. Simply loading Home deletes it recursively. A matching suffix and box name are insufficient evidence that Flatfield wrote the contents.
* `remove_respects_another_writer` holds the archive lock while another Home clicks Remove. The live archive moves. Refuse removal while another writer owns either part of the session. See `session_io/mod.rs` lines 90–126 and `session_io/trash.rs` lines 49–73 and 179–232.

### Critical — export trusts a stale file list

`score_and_export_preserve_unrelated_files` sets the export folder to Desk, puts the bytes “personal” in Notes/draft.txt and writes that relative path to .flatfield-files. Saving all formats deletes the draft. The overwrite dialog says anything else you put there stays. `export_step/save.rs` lines 255–293 check path shape and file type but never establish that this is still the file Flatfield wrote. Keep unrecognized or replaced items and report the conflict before removing anything.

### Critical — interrupted Undo exposes an old version

`interrupted_undo_cannot_silently_restore_an_older_version` resumes a packed fixture, writes “new” into the work manifest, then clicks Remove. Reproduce the disk state between Undo's two renames by returning just Desk.flatfield from its box. A fresh Home silently picks up the old archive. The new work manifest remains in a different trash box and is subject to expiration. Restore the pair together or preserve enough information to complete or reverse the operation on restart. The tested rollback handles a returned I/O error, which cannot run after process death.

### High — competing writer admitted

`review_resume_respects_packed_writer` holds the packed writer lock on a valid archive and independently calls AutosaveSession::resume. The second operation does not report Locked. The packed and work locks are distinct. Make the handoff explicit so only the packed lock owner can start that transition. Normal second-copy opening of an already locked archive or work tree passed.

### High — saving edited Review settings drops the new score

`edited_packed_session_keeps_reviews_score` opens old_session_2spot.flatfield, sets Correct up to to 1,500 Hz, waits for that solve, leaves for Export and waits for packing. Reopening the saved archive shows the 1,500 Hz setting but no error_db. Review had computed 6.6910034 dB. `session_io/mod.rs` lines 755–779 mark the number as recorded even without an autosave, and the packed rewrite at lines 220–250 copies the decisions without the new score. Carry the score from that same solve into the saved manifest and recent entry. An existing score can otherwise remain stale.

## Other findings

* **Medium, playback gaps.** The existing private PipeWire test `listen_60s_uninterrupted_idle_and_loaded` failed twice at line 651. Each 60-second run made 59 switches and measured a longest silent interval of 256 ms against 5 ms allowed. Audible time was 57.09 s and 53.93 s. Both playback calls returned success. The test stopped before its extra load stage. The host was already busy. This measures the complete null-sink and recorder path, so the source of the gap remains unresolved.

* **Medium, intermittent stop latency.** On the private null sink with the test's four load threads, a volume change stopped audible output after 107.8 ms against a strict 100 ms limit. The stop flag itself took 100.8 ms. The permitted repeat passed at 12.3 ms. Manual Stop measured 11.0 and 9.0 ms under load. The system was also busy outside this test. The run does not isolate driver, scheduling or application delay.
* **Medium, wording.** Review says “Within 5.1 dB” for an RMS average. It does not measure a maximum deviation. “12.7 dB quieter” and “8.1 dB quieter with volume restored” come from preamp settings, not measured changes in perceived loudness. Label the RMS and gain as such. There is no per-spot numeric series shared by Review, Export and the manifest to compare. The current speaker scores summarize a spatial average.
* **Medium, crash recovery gap.** Remove moves the archive before the work folder into separate directories. A crash in between leaves the work copy discoverable and the packed file in trash. The undo record is in memory. This is a source trace, not an injected crash. The reverse transition was exercised above.

## What held

The focused tests used Rust 1.100.1, isolated XDG folders, offscreen egui, fake audio and private null sinks. All test and build processes inherited a one-byte core limit. Trials below count distinct inputs or transitions, excluding repeated runs.

| Trial | Result |
| --- | --- |
| 1. Storage full and process death at save steps | Passed the existing fault injection matrix for first writes and repeat writes. |
| 2. Disk full during ZIP directory write | Previous archive remained readable. |
| 3. Interrupted sixth recording | Recovered five with a notice. |
| 4. Oversized recording | Refused without deleting it. |
| 5. Damaged or missing settings | Refused silent defaults. |
| 6. Oversized history and inconsistent counts | Rejected in the bounded-read tests. |
| 7. Newer schema and version 1 | Newer refused, old opened. |
| 8. Two normal packed opens and two work opens | Second opened read-only, killed process released its lock. |
| 9. Simultaneous creates and resumes of one work tree | One writer. |
| 10. Remove, restore with occupied name, ordinary expiry | Existing Home tests passed, including extra unrelated box entries and a linked directory. |
| 11. Second restore move fails | First item returned to trash, retry restored both. |
| 12. Seven Listen programs including full-scale and bass-heavy | Maximum dry/wet difference 0.0033 LU, exported impulse error −149.89 dB. |
| 13. 200 switches with varying buffer sizes | Largest adjacent step 0.008934 against program maximum 0.009708. |
| 14. Five resampling pairs | Worst gain error 0.0367 dB and worst spur −93.8 dB. |
| 15. Invalid songs, truncation and long files | Bounded decoder test passed. |
| 16. Changed input, output or calibration | Existing device test cleared Level. Review required Level and stopped on navigation and Escape. |
| 17. Private sink disappears | Retry measured 5.4 ms idle and 5.9 ms loaded to silence. |
| 18. Recomputed score and endpoints | Matched Review and README on the two-spot fixture. |
| 19. A 44.1 kHz Level stream | No false pause. |
| 20. Microphone silence and loud room | Ended without an unsafe gain increase. |
| 21. Volume knob above limit | Ended within the test's one-second bound. |
| 22. Late amplifier | All 180 combinations met the 0.5-second over-limit bound. This allows brief excursions. |
| 23. Door slam versus sustained rise | Temporary noise tolerated, sustained rise stopped Level. |
| 24. Sleep and abandoned Level | Sound ended in the simulated clock test. |
| 25. Sweep guard | Slow creep, nonfinite samples and absolute over-limit sweeps stopped. |
| 26. Export | Eight formats read back within their own 0.05 dB serialization tolerance. See below. |

### Independent score and file comparisons

For the two-spot fixture, select finite measured points between 50.33442 Hz and 20 kHz. At each point add the plotted correction to the uncorrected curve and subtract the target. Square, average and take the square root. Left and right measured 5.11338 and 5.00541 dB. Combining their squared errors equally gave 5.05968 dB, rounded to 5.1 dB in Review. The saved README included the same summary. Applying the same calculation to each normalized input spot gave left 5.11650 and 5.11059 dB, right 5.00856 and 5.00258 dB. This independently checks scoring from the chart arrays. It shares the app's earlier signal analysis and normalization.

The table gives RMS shape difference in dB from Review's 48 kHz correction over 100 Hz–16 kHz, 48 points per octave. Each file uses Flatfield's format reader. For each channel subtract the mean response difference to compare shape and report the saved preamp separately. This measures the effects of different fits, engines and sample rates together. The round-trip test instead compares each format against its own intended fit. Its largest reported error was 0.004995 dB for GraphicEQ.

| Format | Preamp dB | 44.1 kHz | 48 kHz | 96 kHz |
| --- | ---: | ---: | ---: | ---: |
| EasyEffects | −8.10 | 0.231 | 0.099 | 1.027 |
| CamillaDSP | −12.67 | 0.238 | <0.001 | 0.815 |
| Equalizer APO | −12.67 | 0.238 | <0.001 | 0.815 |
| SoundSource | −12.38 | 0.421 | 0.205 | 1.268 |
| Convolution WAV | −12.11 | <0.001 | <0.001 | No file |
| PipeWire | −12.67 | 0.238 | <0.001 | 0.815 |
| Generic PEQ | −13.38 | 0.205 | 0.088 | 0.709 |
| GraphicEQ | −12.10 | 0.026 | 0.026 | 0.026 |

For parameter files the alternate rates are simulated host rates, including for configurations specifying 48 kHz. WAVs were selected by actual header rate. The comparison used the first matching WAV per rate. The built-in verifier also checks the additional WAVs. No 96 kHz WAV is emitted.

### Offscreen workflow and checks

Home through Saved passed the accessibility layout check at 390×844, 960×600 and 1280×800 at normal and 1.5× text size, including Review during playback. Home with recents and Undo also passed. Separate cases passed for setup bounds and subwoofer choices, missing microphone and device retry, excessive and unheard Level, mismatched rates, failed sweep save, Review solve failure, overwrite confirmation and a refused EasyEffects export with the other formats preserved. No additional false button names were demonstrated.

The session integration run had 30 passes, seven new failures and one ignored large fuzz run. All eight session unit tests passed. The selected app unit runs passed 15, four and one tests. All 25 Level tests passed. Four Listen integration tests passed and two were ignored. All eight new app regressions failed at the intended checks across focused runs. The two new test files or additions total 398 lines. Formatting, diff whitespace and Clippy for both changed crates with all targets and warnings denied passed.

The whole-path rail and primary-button test passed independently in 329.54 s. A process exited with signal 15 during a combined workflow run, and another did so during export rechecking. The interrupted cases were rerun separately to completion. The first score probe waited for equality of derived settings that Review recomputes. The final regression waits for the edited frequency and verifies it on disk before checking the score.

## Not run or not established

* No real speakers, microphone, owner recordings, desktop PipeWire, EasyEffects installation or external DSP engines. The export comparison used the project's readers and the fixture's primary Review correction. No independent decoder or physical loudness measurement.
* No exhaustive crash injection for Remove, rollback or Undo. The interrupted Undo test constructs the exact intermediate disk state. Concurrent UI races beyond the stated lock cases remain untested.
* No live Listen suspend/resume, window-close timing, two control changes within a single callback, gain increase before starting playback or midstream sample-rate renegotiation. Sleep was simulated on Level. Device disappearance and gain change during Listen were tested on the private server.
* No full workspace suite, 10,000-case fuzz run, release decode benchmark or screenshot generation. Layout was checked offscreen. Failure paths were exercised separately, without a complete failure-by-width matrix for every screen.
