# State machines

The states Strikebrain Viewer can be in, how it moves between them, what must always hold, and what keeps it so. Read a machine's section before changing it, and change the section with the code.

It comes from an audit of the whole app at `5e0b242` (0.17.0), and describes the code with that audit's fixes in.

- [What every machine relies on](#what-every-machine-relies-on)
- [Faults found, by impact](#faults-found-by-impact)
- [Left open](#left-open)
- Machines: [App, saved state and updates](#app-saved-state-and-updates), [File operations](#file-operations), [Explorer and live refresh](#explorer-and-live-refresh), [Stage and viewers](#stage-and-viewers), [Audio and video](#audio-and-video), [Storage and the gallery's tiles](#storage-and-the-gallerys-tiles), [Search index and models](#search-index-and-models), [Search page, Index Settings and Atlas](#search-page-index-settings-and-atlas), [Command Control Center, Keymap and MCP](#command-control-center-keymap-and-mcp)

## How to read it

A machine is explicit (an enum) or implicit (fields that have meaning together). Each has where it lives, its states, a table of transitions, and its invariants. Events that a table leaves out change nothing. Code is named by function and type, since lines move.

An identifier such as FILE-4 names a fault that was found and fixed; the row in [the table](#faults-found-by-impact) says how it was reached and which test guards it. Where a section says that no fault was found, it was read for one.

## What every machine relies on

- **One thread changes the app's state.** Every update of a GPUI entity runs on it, whole. Two pieces of work can interleave only where one awaits, so each `.await` is where a machine can be found in another state than it was left in.
- **Dropping a `Task` cancels it at its next `.await`**; a detached one runs to its end. Dropping it does not stop a thread it started: those get a stop flag, set when their owner is dropped.
- **A result proves that it is still wanted.** It carries a generation, a stamp or the question it answers, which the landing compares with now.
- **A row is a `HeldNode`**, stamped with its tree. After a scan an old one means nothing, never another row. What has to survive a scan is kept by path.
- **Between copies of the app only the disk is shared**: file locks, atomic renames, and merges of what each copy changed.
- **Quitting gives 200 ms** to the work that must be done at the end.

## Faults found, by impact

71 faults were confirmed and fixed. 97 of the 101 tests that came with the fixes were seen to fail before them. Of the other four, `a_pane_still_loading_when_its_folder_changes_loads_once_more`, `an_update_that_restarts_the_app_waits_and_no_other_does` and `a_file_its_folder_folds_away_keeps_its_bucket` fail when the fix is taken out, and `a_closed_quick_window_leaves_no_player_behind` guards a leak that was not reproduced.

Numbers follow the audit's notes. One that is missing was the same fault seen from another subsystem. The fixes were then reviewed in their turn; where that found a gap in one, the test that closed it is in the row of the fault. The last column is the Linear issue that groups the fault with the ones fixed beside it.

### 1. Files, settings or work lost

| Fault | How it was reached | Now | Regression test | Issue |
| --- | --- | --- | --- | --- |
| FILE-1 | Where there is no Trash, "Delete Permanently?" opened while the person was typing, and Enter confirmed it. The files could not be brought back. | Enter deletes nothing; only the button does | `a_stray_enter_never_deletes_permanently` | STR-196 |
| FILE-10 | Quitting with operations waiting dropped them, though their rows had already gone, and cut a running copy short under its final name. | Quitting waits for them, and says so | `quitting_waits_for_every_file_operation_asked_for`, `an_operation_that_fails_or_asks_keeps_the_app_open`, `quit_now_leaves_an_operation_that_never_ends`, `every_way_to_quit_waits`, `an_update_that_restarts_the_app_waits_and_no_other_does`, `a_restart_that_fails_no_longer_says_it_is_coming` | STR-196 |
| UPDATE-3 | Opening a file in a quick window made its reading of the saved state this copy's base, so the next save undid what another copy had saved. | A quick window only looks (`peek`) | `opening_a_quick_window_does_not_undo_what_another_copy_saved` | STR-197 |
| UPDATE-1 | An update staged by one copy waited while another copy updated the app further; installing it then put the older version back. | An offer never replaces an app that has reached it | `an_offer_never_replaces_an_app_updated_to_it_or_past_it_meanwhile` | STR-197 |
| UPDATE-2 | Two copies staging updates at once removed each other's folders. | The staging folder's lock is checked to be the one on disk | `copies_that_stage_at_once_never_take_each_others_folders` | STR-197 |
| SEARCH-5 | A concept's training was dropped by a scan or another search, or wrote an old copy over a newer example or name; a deleted concept came back. | Lessons queue, and each starts from what is saved | `a_concept_learns_every_example_whatever_happens_meanwhile`, `a_concept_deleted_while_it_learns_stays_deleted`, `an_example_that_cannot_be_learned_is_told_of_whatever_the_next_does`, `a_concept_learned_after_the_person_typed_on_does_not_take_over`, `a_concept_that_fails_after_the_person_typed_on_is_told_of_where_it_was_asked` | STR-203 |
| EXP-3 | Removing a folder that was still being read also dropped the open folders that waited inside it, with their saved views. | They are opened on their own | `removing_a_slow_folder_keeps_a_folder_that_waits_inside_it` | STR-199 |
| FILE-5 | Trash Redundant took every copy if the one to keep was trashed while the others were being compared. | A copy on its way out keeps nothing | `no_copy_is_trashed_once_its_keeper_is_on_its_way_out` | STR-198 |
| FILE-2 | Moving an item up over a folder of its own name, with Replace, trashed the folder that held the item, and then failed. | It is refused before anything moves | `replace_never_trashes_the_folder_that_holds_the_source` | STR-196 |

### 2. The wrong thing done, or something untrue shown

| Fault | How it was reached | Now | Regression test | Issue |
| --- | --- | --- | --- | --- |
| FILE-4 | The Undo button of a toast undid whatever had landed last. | It undoes what it names | `the_undo_button_undoes_what_its_toast_names` | STR-196 |
| EXP-2 | After a storyboard, files checked later were not in the gallery, and Move to Trash took them all the same. | They follow the storyboard | `the_checked_gallery_shows_every_file_a_command_on_the_checks_takes` | STR-200 |
| STAGE-7 | A Compare pane before the active one went, and the next command hit another file. | The active pane stays on its file | `a_pane_that_goes_leaves_the_active_one_active` | STR-200 |
| SEARCH-10 | Related changed its rows under the focus, so Enter opened another file; the same moment could show different rows. | Focus follows the file | `the_focused_neighbour_is_the_one_that_opens`, `a_moment_like_nothing_lists_what_opening_the_file_there_does` | STR-203 |
| STORE-6 | With ignored files shown, a bucket filter judged files by a report that was partial or missing, and let the wrong ones into Compare, Duplicates and By Topic. | The whole report judges, and is made if there is none | `copies_are_sorted_into_buckets_by_the_whole_report`, `the_other_folders_ignored_files_are_known_before_it_is_visited`, `nothing_is_sorted_into_buckets_by_a_partial_report`, `topics_are_sorted_into_buckets_by_the_whole_report`, `a_report_whose_folder_changed_while_it_was_read_is_not_kept` | STR-204 |
| STORE-7 | An ignored file that its folder's row stands for, as small ones are in a folder of many, counted as visible under a bucket filter, and got into Compare, Duplicates and By Topic. | The report keeps the names of those files | `a_file_the_report_folds_away_keeps_its_bucket`, `a_file_its_folder_folds_away_keeps_its_bucket` | STR-204 |
| STORE-8 | When a group or a copy above the one under review went, the review moved to another, and the next command took that one. | It stays on its files | `a_group_that_goes_leaves_the_one_under_review`, `a_copy_that_goes_leaves_the_one_under_review` | STR-204 |
| FILE-7 | A move to another volume that could not remove the original said only "Permission denied", with a full copy at the other end. Seen on macOS too. | The error says that it was copied, and both folders are read again | `a_move_between_volumes_that_leaves_its_original_says_so`, `only_a_move_to_another_volume_is_made_by_copying` | STR-196 |
| FILE-6 | On Windows, undoing a Replace reported success while the old file stayed in the Recycle Bin. | It says that the file is still there | `undoing_a_replace_says_when_the_replaced_file_stays_in_the_trash` | STR-196 |
| FILE-8 | A Replace that failed after moving the old file to the Trash said nothing about it. | The old file is put back; if it cannot be, the error says that it is in the Trash | `a_failed_replace_puts_back_what_it_replaced`, `a_replace_that_fails_undoes_what_it_can_and_says_where_the_rest_is` | STR-196 |
| FILE-15 | Undoing a Move with Replace, where a later item had taken the place of a folder that an earlier one came from, stopped half way with that folder in the Trash, and blocked every Undo before it. | Each step is taken back in turn, the last one first | `undoing_a_move_takes_its_steps_back_one_by_one` | STR-196 |
| FILE-16 | On a Mac, copying a folder with two names that differ only by case onto a disk that ignores case left part of a copy there, and said that the folder was there already. | The part is removed, and the error names the file | `a_clash_inside_a_copied_folder_is_not_one_with_the_copy` | STR-196 |
| FILE-9 | A permanent deletion that stopped half way showed the whole folder again, with files that were gone. | The folder is read again | `a_delete_that_stops_part_way_shows_what_is_left` | STR-198 |
| STAGE-2 | Compare went on showing the old version of a file that had changed, after Refresh too. | Each pane checks its file at each scan | `a_pane_shows_its_file_as_it_is_now`, `a_pane_still_loading_when_its_folder_changes_loads_once_more` | STR-200 |
| STAGE-3 | A deletion that failed late put Compare back under a presentation or a search opened since, and commands then did nothing. | Only what the deletion changed comes back | `a_delete_that_fails_leaves_what_was_opened_since`, `a_delete_that_fails_after_a_rescan_brings_back_what_was_open` | STR-198 |
| INDEX-3 | One unreadable subfolder kept every deleted file of the whole folder in search and the Atlas. | Only what is in that subfolder is kept | `an_unreadable_folder_keeps_what_it_holds_and_nothing_else`, `the_keys_inside_a_folder_are_written_as_the_platform_writes_them` | STR-201 |
| INDEX-1 | A file indexed while it was still being copied was recorded as broken, for good. | A failure belongs to the version that was read | `a_file_still_being_copied_is_read_again_once_it_is_whole` | STR-201 |
| INDEX-4 | After a pass that was interrupted, an open search went on showing files taken out of the index. | It reads its vectors again if they still hold them | `an_open_search_drops_what_a_pass_removed_after_an_interrupted_one` | STR-201 |
| INDEX-5 | An index deleted while its Atlas was being laid out came back, empty but for the names of its files. | A layout is saved only where there is an index | `a_layout_that_outlives_its_index_does_not_bring_it_back` | STR-201 |
| EXP-1 | A file that came and went during a rescan kept its row. | Changes wait for the tree of the scan that runs | `a_file_gone_before_the_rescan_that_lists_it_lands_leaves_no_row` | STR-199 |
| EXP-4 | Follow Folder jumped to an old file when Show Ignored was turned on, or a slow first scan landed. | Files that only became listed are not new | `files_that_only_became_listed_are_not_followed`, `follow_turned_on_during_a_slow_scan_waits_for_what_is_new` | STR-199 |
| EXP-11 | Back showed a file that was being deleted. | It is passed over | `back_passes_over_a_file_on_its_way_out` | STR-198 |
| SEARCH-2 | Back to a search kept today's text, kind and options with that search's examples. | The whole search is a step | `back_brings_back_the_whole_search_that_was_left`, `back_sorts_the_rows_as_its_order_says` | STR-203 |
| SEARCH-3 | The result of Verify went whenever the settings were read again, as when an indexing pass ended, so a damaged model read as installed. | It stays until its file is replaced or removed | `a_check_of_a_file_outlives_the_end_of_an_indexing_pass`, `a_file_found_corrupted_stays_so_until_it_is_replaced` | STR-203 |
| STORE-5 | A tile that failed because ffmpeg was missing, or the PDF helper broke, stayed an icon after that was put right. | It is read again | `a_tile_that_failed_for_want_of_a_tool_is_read_again` | STR-204 |
| SEARCH-9 | A search stopped by a download showed what it had as if it were everything. | It says that it is searching, and goes on by itself | `a_search_keeps_off_the_model_until_it_is_repaired` | STR-202 |

### 3. Stuck, or an action without effect

| Fault | How it was reached | Now | Regression test | Issue |
| --- | --- | --- | --- | --- |
| FILE-11 | A rename or move that failed, or changed nothing, left the sound or video on the stage blank. | Every landing reads the folder again | `a_rename_that_fails_leaves_the_sound_on_the_stage` | STR-198 |
| FILE-3 | An entry that could never be undone blocked every one before it. | It is reported and dropped | `undo_goes_on_past_what_is_gone_and_reports_it`, `an_undo_that_can_never_work_does_not_block_the_ones_before_it` | STR-196 |
| FILE-12 | After a move that stopped half way, the cut could never be pasted. | The cut keeps what has not moved | `a_cut_that_moved_in_part_can_be_pasted_again` | STR-196 |
| MEDIA-1 | Sound went on after its quick window closed, with nothing to stop it. | The device and the track end with the view | `the_device_is_let_go_with_the_last_engine`, `a_soundtrack_ends_with_its_view`, `a_sound_ends_with_its_view`, `a_closed_quick_window_leaves_no_player_behind` | STR-205 |
| APP-1 | Closing a quick window while it was opening in the full one quit the app. | It no longer counts as the last, and GPUI's own rule for the last window, which holds off macOS, is off (`QuitMode::Explicit`; no test can see that one) | `a_window_on_its_way_to_the_full_one_never_quits_the_app` | STR-205 |
| UPDATE-4 | Of two copies that offered the same update, the second to restart found the staged app gone, said that the update had failed, and opened the disk image. | It starts the app that the first one installed | `an_offer_another_copy_installed_only_needs_the_restart` | STR-197 |
| MEDIA-3 | On Windows, an audio error of a kind the app did not list left playback frozen, and Play did nothing. | Every error but the known harmless ones is a loss | `a_lost_device_is_opened_again_and_an_open_one_is_not` | STR-205 |
| MEDIA-6 | A decoder that panicked left playback waiting for ever. | A panic is an error, which can be tried again | `a_decoder_that_panics_fails_and_can_be_tried_again`, `a_decoder_that_panics_fails_the_stream_and_can_be_tried_again` | STR-205 |
| SEARCH-1 | Repairing the model failed at its last step, because the app's own search had taken it up again. | Search stays off the model until it is repaired | `a_search_keeps_off_the_model_until_it_is_repaired` | STR-202 |
| SEARCH-4 | After a cancelled download, the next action failed with "Another window is changing the search model". | It waits for the one that was cancelled | `another_download_waits_for_the_one_that_was_cancelled`, `discarding_waits_for_the_download_it_cancels` | STR-202 |
| SEARCH-11 | A model download paused just as its last file landed was complete, but the folders that waited for it stayed unindexed until something else queued them. | They are queued | `a_download_paused_as_its_last_file_landed_is_indexed_with` | STR-202 |
| INDEX-2 | Downloading the media encoder ended the indexing under way with "Search runtime unloading". | It is left alone until the files are there | `a_download_leaves_alone_the_indexing_under_way` | STR-202 |
| INDEX-6 | A setting changed and changed back ended the search with the same message. | An encoder that is wanted again is kept | `a_setting_changed_and_changed_back_keeps_its_encoder` | STR-202 |
| SEARCH-8 | An Atlas that failed to load once stayed failed. | Retry, or opening it again, reads it again | `an_atlas_that_could_not_be_read_is_read_again` | STR-203 |
| EXP-7 | Sizes never came in a folder that kept changing. | A second change waits for them | `a_folder_that_keeps_changing_still_gets_its_first_sizes` | STR-199 |
| EXP-8 | After Refresh during a slow first scan, folders opened empty. | They are read | `a_slow_folder_can_still_be_browsed_after_a_refresh` | STR-199 |
| EXP-10 | An alias that led nowhere and then worked again was never followed, indexed or saved as the folder it named. | A scan that finds a folder makes it one | `an_alias_that_works_again_opens_as_the_folder_it_names` | STR-199 |
| EXP-5 | Follow Folder showed nothing while any new file was still growing. | Finished files show after two more checks | `a_file_that_never_stops_growing_does_not_hide_the_finished_ones` | STR-199 |
| EXP-9 | A drag did nothing if a scan landed during it. | What was picked up is found again by path | `a_row_picked_up_before_a_rescan_can_still_be_dropped`, `a_folder_dragged_while_its_tree_is_replaced_is_the_one_that_moves` | STR-199 |
| EXP-6 | New Folder took the keyboard when its scan landed, and typing meant for elsewhere became its name. | It gives way to whatever the person did since | `moving_on_ends_the_rename_a_new_folder_asked_for`, `a_new_folders_rename_never_interrupts_what_is_being_typed` | STR-199 |
| STAGE-4 | Renaming a file in Compare closed the comparison, or dropped its pane. | The pane keeps its file | `a_renamed_file_stays_in_the_comparison` | STR-200 |
| STAGE-6 | A link that landed late closed the Search, Gallery or Compare opened since. | Leaving the document drops it | `a_clicked_link_opens_unless_its_document_was_left_first` | STR-200 |
| STAGE-5 | A jump to a match or a moment that never landed went off when the file was next opened. | Going elsewhere forgets it | `a_jump_that_never_landed_is_forgotten_when_the_person_goes_elsewhere` | STR-200 |
| STORE-3 | Trashing one duplicate sent the review back to its first group. | The place is kept | `trashing_copies_one_by_one_keeps_the_place_in_the_review` | STR-204 |
| STORE-4 | Each live refresh scrolled a grouped gallery back to the focused tile. | It stays where it was | `a_rescan_leaves_grouped_tiles_where_they_were_scrolled_to` | STR-204 |
| SEARCH-6 | Pasting a picture with a concept open did nothing. | It leaves the concept, as typing does | `pasting_an_example_leaves_the_concept_as_typing_does` | STR-203 |
| SEARCH-7 | A result's sound played on after the result had gone. | It stops with its row | `a_result_heard_is_stopped_when_it_leaves_the_results` | STR-203 |
| MEDIA-4 | A file still loading was not let go before a file operation, which on Windows can refuse it. | Loads are let go too | `a_file_let_go_while_it_decodes_never_plays`, `a_file_still_loading_is_let_go` | STR-205 |
| MEDIA-7 | A sound in Compare played on when its pane had gone. | It stops with its pane | `a_sound_stops_when_its_pane_goes` | STR-205 |
| MEDIA-10 | A sound in the gallery played on when a filter, a deletion or the list took its tile away, with no button left to stop it. | It stops with its tile | `a_tile_heard_is_stopped_when_it_leaves_the_gallery` | STR-205 |
| MEDIA-5 | Stepping on and straight back, or back to a sample that had changed on disk, left the sound stopped, with Auto-Audition on. | It plays | `stepping_on_and_straight_back_plays_the_sample_again`, `stepping_back_to_a_sample_that_changed_on_disk_plays_it` | STR-205 |
| MEDIA-8 | A video stopped, or was silent, without saying that there was no output device. | It says so | `a_video_says_when_its_sound_has_no_device` | STR-205 |
| MEDIA-9 | An error further on in a damaged video hid the good frames before it. | They are shown first | `frames_decoded_before_an_error_are_shown_first` | STR-205 |

### 4. Cosmetic

| Fault | How it was reached | Now | Regression test | Issue |
| --- | --- | --- | --- | --- |
| STAGE-9 | The marks of the passages that matched a search stayed over text that had changed, or were lost to a scan. | They live as long as their text | `the_strip_marks_the_text_it_was_scored_on` | STR-200 |
| STAGE-8 | The Find bar stayed over a diagram and said "0 of 0". | It closes | `going_back_to_the_diagram_closes_the_find_bar` | STR-200 |
| STAGE-10 | A theme changed and changed back flashed the other one; a diagram left while it sharpened stayed blurred. | The late drawing is cancelled; the sharp one is asked for again | `a_theme_changed_and_changed_back_draws_nothing_in_the_other`, `a_zoomed_diagram_left_before_it_sharpened_sharpens_on_return` | STR-200 |

## Left open

### Not settled by reading; each needs a run

- **A change made while a folder's watcher starts** can be missed until the next change or Refresh (EXP-12). The gap should be small on macOS and grow with the folder on Linux. A second scan once the watcher is up would close it, at the cost of a scan for each folder: measure the gap first.
- **A `llama-server` that answers every request with an error that has a reason** is not started again, so a pass fails each file and ends (INDEX-8). Whether the pinned version can get into that state is not known.
- **Windows.** The fixes for FILE-6, FILE-7, INDEX-3, MEDIA-3 and MEDIA-4 are tested through the code they share with macOS, and that for APP-1 there and on Linux is not tested. Nobody has watched them on Windows.

### Reachable, and left as they are

- Quitting from the Dock and logging out cannot be held back on macOS: GPUI hears of them only as the app ends. Quit Now, a crash or a power cut can still leave a part of a copy under its final name. An operation started while an update is being checked for the last time is cut by the restart. Quitting while Trash Redundant still compares its copies drops the request: nothing is trashed.
- Pasting again after a cut has been pasted takes the older files on the system's clipboard (FILE-13). It can be undone; what it should do is a product decision.
- Undo can bring a file back checked when it was not, in a folder whose other files are all checked (FILE-14). It follows from the rule that a file added to such a folder is checked.
- A second copy of the app that stages the same macOS update waits 2 s for the first, then fails and waits a day.
- A decoder that panics while it opens a video fails without trying ffmpeg.
- An error of the sound system that the app does not know counts as a lost device. On Linux one that would have passed, such as a busy device, stops playback until Play. This was read, not seen.
- A tile whose read timed out with ffmpeg installed stays an icon until its file changes.
- "The index could not be read" in Storage's tabs has no Retry; another tab and back reads it again only once its key changes.
- Between checking that a setting is still wanted and unloading its encoder there is an instant in which it can change.

### Small, and known

- An answer to the conflict dialog also covers conflicts that appeared after it opened.
- An inline rename commits when its row scrolls away or the window loses focus, and one that is not a valid name loses what was typed.
- `remove_placeholder` lowers the scan counter, so a generation can be used twice. The folder's key keeps the landings apart; a deletion can wait one scan longer than it needs to.
- After a file in the history is replaced, two neighbouring steps can be the same, and Back does nothing once.
- Opening a concept leaves the earlier rows up until its own arrive. Results trashed while the page is hidden keep the old selection.
- A half-typed pole of the Compass is used at the next change of the index. A phrase resolved during a switch of profile can be kept for the wrong one.
- A pass that is stopped does not announce its last batch. Of two index removals in a row, the first one's error is not seen.
- A Smart View of a folder that is closed searches all folders.
- The video decoder has no model of its orders, as the sound's has.

## App, saved state and updates

### Launch and windows

Where: `main.rs` (`LaunchCommand`, `MainWindowSlot`), `launch.rs`, `quick.rs`.

| From | Event | To |
| --- | --- | --- |
| starting | one file is given | a quick window |
| starting | anything else | the main window |
| any | files arrive from the system | the same choice, one command at a time |
| any | the main window is closed | the app quits, through [Leaving the app](#leaving-the-app) |
| only quick windows | the last one closes, not on its way to the full window | the app quits |

Invariants: one main window (`MainWindowSlot`); commands are handled in the order they came. A quick window reads the saved state without taking it as its own (`StateStore::peek`; UPDATE-3). The appearance is one value for the whole app (`theme::Appearance`, a global), which either kind of window sets and the menu's tick shows; only a main window saves it.

### Saved state

Where: `persist.rs` (`StateStore`, `Written`, `Versions`), `AppView::save_task`, `state/restore.rs`.

| From | Event | To |
| --- | --- | --- |
| Clean | the view changes | Waiting, 500 ms (`SAVE_DELAY`) |
| Waiting | another change | Waiting, from the start |
| Waiting | the time is up | Writing, under `.state.json.lock` |
| Writing | done | Clean, or Waiting if something changed |
| any | quit | written at once, within GPUI's 200 ms |

Each write merges three versions: what this copy last read or wrote, what the disk holds, and what the view is now. So copies that run together keep what each changed. Invariants: a write asked for later is never overtaken by an earlier one (tickets); only what this copy itself loaded or wrote is its base (UPDATE-3); a file that cannot be read is set aside as `state.json.bak` and never overwritten.

### Updater

Where: `update.rs`: `Phase`, `Plan`, `RetryState`.

| From | Event | To |
| --- | --- | --- |
| Idle, Failed | 5 s after launch, each hour if due, or Check for Updates… | Checking |
| Checking | nothing newer | Idle; the time of the check is saved |
| Checking | newer, with a file for this platform | Downloading |
| Checking | newer, without one | Ready, to open the release's page |
| Downloading | done | Verifying, or Ready |
| Verifying | the file is what the release says | Ready |
| Checking, Downloading, Verifying | an error | Failed |
| Ready | install, and it is a page | Idle |
| Ready | install, and it needs a restart | through [Leaving the app](#leaving-the-app), then Verifying once more |
| Verifying again | it still holds | the app is replaced and starts again, or the installer runs |
| Verifying again | it does not | Failed, and the disk image is opened instead |

Invariants: one check at a time, and none while an update is ready; asking by hand during a check only makes its answer visible; the plan is set with the offer and used once; a failure online waits 1, 2, 4, then 7 days, and one offline is not recorded.

### Staged update on macOS

Where: `update/macos.rs`; on disk, `.Strikebrain Viewer.update/` with a `.lock`, and `offer-<version>-<digest>/` with a `.lease`, the new app, and `old.app` during a swap.

| From | Event | To |
| --- | --- | --- |
| none | an update is verified | Filling: its folder is leased to one copy of the app |
| Filling | filled and checked | Offered: the lease is shared |
| Offered | another copy finds it | Offered, to both |
| Offered | install, and the installed app is older | Swapped: old out, new in, or back again if that fails |
| Offered | install, and another copy has updated the app to it or past it, or does so meanwhile | nothing is replaced; the app starts again (UPDATE-1, UPDATE-4) |
| Offered | nobody holds it, and a newer one is staged | removed |

Invariants: the installed app never goes back a version (`has_reached`; UPDATE-1), and an install that fails is no failure once it has reached the offer's (`install`; UPDATE-4); a folder that a copy fills or offers is not removed by another (`lock_staging_root`, `is_still_at`, `remove_offer_if_unheld`; UPDATE-2); an `old.app` left by a crash is kept while nothing is installed.

## File operations

Code: `crates/viewer/src/file_ops.rs`, `file_ops/history.rs`, `file_ops/platform.rs`, `app/file_ops.rs`, `app/file_ops/leave.rs`, `state/file_ops.rs`.

Every operation's task is detached, so nothing cancels one that started. Each has one `.await`: the work on the disk.

### Operation queue

Where: `AppView::{file_op_running, pending_file_ops}`, `enqueue_file_op`, `drain_file_op_queue`, `finish_file_op`.

| State | Held as |
| --- | --- |
| Idle | not running, queue empty |
| Running | running, queue empty or not |
| Idle with a backlog | not running, queue not empty: must never last |

| From | Event | To |
| --- | --- | --- |
| Idle | an operation is asked for | Running |
| Running | another is asked for | Running, first in, first out |
| Running | the operation lands, well or not | the next one Running, or Idle |
| Idle | an agent's operation is popped and fails its check | the next one, or Idle; the person is told why |
| Idle | an Undo with nothing left to undo is popped | the next one, or Idle |

Invariants:

- One operation at a time touches the disk (`file_op_running`). Verifying duplicates reads outside the queue.
- Idle never keeps a backlog: every landing ends in `finish_file_op`.
- Operations run in the order they were asked for. The conflict check of a paste is itself a queued operation, `CheckTransfer`, which puts its `Transfer` at the front (FILE-4). A transfer that has to ask joins the queue when it is answered.
- An agent's operation is checked again when its turn comes (`accept_agent_op`). One bad path and nothing in the batch runs; a notice gives the reason, and the MCP activity log holds a failed entry.
- What was asked for is done, or the person is told: [Leaving the app](#leaving-the-app).

### Transfer: copy, move and the conflict dialog

Where: `start_transfer`, `run_transfer_check_now`, `open_conflict_dialog`, `run_transfer_now`; `file_ops::{detect_conflicts, copy_entries, move_entries}`.

| From | Event | To |
| --- | --- | --- |
| none | paste, drop, Move to… | Checking |
| Checking | no conflict | Running with `Fail` |
| Checking | conflicts | Asking; the queue goes on |
| Asking | Cancel, Esc, Enter, a click outside | none |
| Asking | Skip, Keep Both, Replace | queued with that policy, for the whole batch |
| Running | every source done | Landed: undo entry, refresh, toast |
| Running | the first source that fails | Landed in part: undo entry for what was done, refresh, error toast |

Invariants:

- A folder is never put inside itself (`SelfNesting`), and an item never replaces the folder that holds it or a later source (`put_aside_for`, `HoldsSource`; FILE-2).
- Replace moves the old item to the Trash first and records it. If the copy or move then fails, `history::put_back` restores it, and what could not be restored is named in the error, and left to Undo only if Undo could still do it (`undo_put_aside`, `EarlierInTrash`; FILE-8).
- A copy that fails takes what it had written with it. On a Mac a clash inside the folder is told from one with the folder by the path in the system's error (`is_inside_copy`; FILE-16).
- The view is read again after every landing, whatever it did (`after_disk_change`; FILE-7, FILE-8).
- Two sources of one name in a batch never replace each other (`written_keys`; `same_name_multi_source_transfer_detects_conflict_and_preserves_first_under_replace`).
- `Fail` checks again as it runs, so a file that appeared after the check is not overwritten.
- A move to another volume is a copy and a removal (`move_by_copy`). When only the removal fails, the error says that the copy is there (`OriginalLeft`; FILE-7).

### Trash, then permanent delete

Where: `start_trash`, `run_trash_now`, `report_or_offer_permanent_delete`, `open_permanent_delete_dialog`, `execute_permanent_delete`, `run_permanent_delete_now`.

| From | Event | To |
| --- | --- | --- |
| none | Move to Trash | queued; the rows are hidden at once |
| Running | all in the Trash | Done: undo entry, toast |
| Running | there is no Trash here (`TrashUnavailable`) | Asking, rows back |
| Running | another error | Done in part: what is left comes back, error toast |
| Asking | Cancel, Esc, Enter | none |
| Asking | the Delete Permanently button | queued; hidden again |
| Running, permanent | lands | Done, or in part, as above |

Invariants:

- Nothing is deleted for good without a click on, or a deliberate move to, the button that says so. Enter answers the dialog with nothing deleted (FILE-1).
- What is deleted is what the dialog named: it owns the paths.
- A top-level folder of the explorer is never trashed (`filter_mutable_paths`; `move_to_trash_restores_via_undo_toast_and_never_trashes_top_level_root`).

### Optimistic deletion

Where: `AppState::{in_flight_deletes, completed_deletes, deleted_rev}`, `begin_optimistic_delete`, `commit_optimistic_delete`, `reconcile_deleted_after_scan`; drawn by `Explorer::set_hidden_paths`.

A path is Visible, InFlight (an operation) or Completed (gone from the disk, waiting for a scan that says so).

| From | Event | To |
| --- | --- | --- |
| Visible | the operation is asked for | InFlight; the stage steps to a neighbour |
| InFlight | it lands, and the path went | Completed, with the generation of each root's scan |
| InFlight | it lands, and the path did not go | Visible; its check, and the stage, focus and panes the deletion changed, come back |
| Completed | a readable scan of that generation or later | forgotten: the tree no longer lists it |
| Completed | Undo, or the folder leaves the explorer | Visible, or forgotten |

Invariants:

- A row deleted on disk does not come back from an older scan (the generation), nor from one that could not read the folder.
- A row shown is on the disk: a failure is followed by a scan, as a success is (FILE-9). There is no separate rollback; it is a commit of nothing.
- What the person opened since is not taken away when a deletion fails: the stage, the view and the panes come back only where they are still what the deletion put there (`auto_stage`, `auto_view`, `auto_compare`; STAGE-3). A scan that lands meanwhile carries those rows over to its tree (`PendingDelete::carry`).
- A hidden file is not checked, cannot be the step Back goes to (EXP-11), and cannot be the copy that duplicates are measured against (FILE-5).

### Undo

Where: `file_ops::history::{UndoStack, UndoId, execute_undo, put_back}`, `remember_undo`, `run_file_undo`, `run_undo_now`, `push_undo_toast`.

| From | Event | To |
| --- | --- | --- |
| any | an operation that can be undone lands | its entry is on top, with an `UndoId` (24 kept) |
| entries | Undo, from the menu or the key | the top entry is taken and runs |
| entries | Undo, from a toast | the entry that the toast names is taken, or nothing if it is gone |
| Undoing | done | gone; there is no redo |
| Undoing | part of it failed, and could work later | the rest goes back in its own place (`put_back`) |
| Undoing | part of it can never work (`NotFound`, `StillInTrash`) | that part is reported and dropped |

Invariants:

- An entry is undone at most once: it leaves the stack before it runs.
- A toast's button undoes what the toast says (`UndoId`; FILE-4).
- A move is taken back in the reverse of the order it was made in: a replaced item returns once nothing that is still to be moved stands in its place (`undo_moved`; FILE-15).
- An entry that can never be undone does not block the ones before it (FILE-3), and is never reported as undone (FILE-6).

### Cut and copy

Where: `FileClipboard`, `set_file_clipboard`, `keep_in_file_clipboard`, `resolve_clipboard_sources`, `paste_into`.

| From | Event | To |
| --- | --- | --- |
| any | Copy | Copy, and on macOS the system's clipboard holds the files |
| any | Cut | Cut; the system's clipboard is left alone |
| Cut | Esc | none |
| Cut | its paste lands whole | none |
| Cut | its paste lands in part | Cut, with what is still where it was (FILE-12) |
| any | the system's clipboard holds other files | those are what a paste takes |

Invariants: a paste that lands changes only the cut it came from (the clipboard's generation; `clipboard_clear_only_clears_matching_generation`); in Search, Paste, Move Here and New Folder use the selected result's folder, and do nothing with no result selected (`paste_destination`).

### Rename and New Folder

Where: `AppState::{pending_inline_rename, pending_focus_path}`, `explorer_panel.rs`, `run_rename_now`, `run_new_folder_now`.

| From | Event | To |
| --- | --- | --- |
| none | Rename | Editing, in the row or in a dialog |
| none | New Folder lands | Pending: the row is not listed yet |
| Pending | the scan that lists it lands, and nothing else is being edited | Editing |
| Pending | the person moves, opens something, or edits text | none (EXP-6) |
| Editing | Enter, or the field loses the keyboard | queued |
| Editing | Esc | none |

Invariants: one row is renamed at a time (`Option<InlineRename>`); a name that is taken is not overwritten; a rename that fails or changes nothing reads the folder again, so that media let go for it comes back (FILE-11).

### Move to… dialog

Where: `app/move_dialog.rs`. States: Open without suggestions, Open with suggestions, Confirmed, Closed. It confirms once (`confirmed`), late suggestions keep the row chosen (`rebuild_rows_preserves_user_selected_destination_when_suggestions_arrive`), and closing it cancels the search for them (`Drop`). Confirming starts a transfer.

### Trash Redundant

Where: `stage/storage/duplicates.rs`: `trash_redundant`, `trash_verified_candidates`.

| From | Event | To |
| --- | --- | --- |
| Listed | Trash Redundant | Verifying: each candidate and the copy to keep must have the size and time they were indexed with; where either is text, they must also match byte for byte |
| Verifying | the comparison lands | Trash asked for, for the candidates whose kept copy is still there |

Invariant: a copy goes only while the one to keep is on the disk, unchanged, listed, and not on its way to the Trash itself (`is_path_deleted`; FILE-5).

### Letting go of open media

Where: `Stage::release_handles_for`, `Audition::release`, `VideoStream::close_and_join`; loaded again by `Stage::sync`.

| From | Event | To |
| --- | --- | --- |
| Showing, or loading | an operation is about to touch the file | Released: players, decoders and the load are dropped |
| Released | the operation lands, well or not | loaded again, or the next file |

Invariants: handles are closed before the disk is touched, those of a file still loading included (MEDIA-4); Released never lasts, since every landing reads the folder again (FILE-11).

### Leaving the app

Where: `app/file_ops/leave.rs`: `Leaving`, `Exit`, `quit`, `AppView::{leave, leave_if_idle, stay, leave_now}`.

| From | Event | To |
| --- | --- | --- |
| No | Quit, Close Window, the close button or Restart to Update; nothing is running | Quitting, or the update is installed |
| No | the same, while operations run or wait | OnceIdle, with a toast that offers to leave now |
| OnceIdle | the queue empties | Quitting, or the update is installed |
| OnceIdle | Quit Now, Restart Now | the same, at once |
| OnceIdle | an operation fails, or asks something | No: the app stays open to say so |

Invariants: an operation that was asked for is not dropped or cut by quitting (FILE-10); a failure or a question is never lost to a quit; the toast goes with the wait it tells of. What this cannot hold back is under [Left open](#left-open).

## Explorer and live refresh

Code: `crates/viewer/src/state/` (`folders.rs`, `scan.rs`, `browse.rs`, `watch.rs`, `follow.rs`, `restore.rs`, `filter.rs`, `checks.rs`, `gallery.rs`, `history.rs`, `rows.rs`), `explorer_panel.rs`, `drag.rs`, and the engine's tree in `crates/explorer/src/explorer/`.

### Folder lifecycle

Where: `Folder`, `open_asked`, `reconcile_resolved_path`, `take_folder`, `finish_scan`, `absorb_listed_folders`, `remove_folder`.

| State | Held as |
| --- | --- |
| Resolving | `pending_resolve`, not `shown`: the path is as it was typed |
| First scan | not `shown`, reading |
| First scan, browsable | the same, `slow`, with an outline (`browse`) in the tree |
| Landed, without sizes | `shown`, sizes being read |
| Settled | `shown`, nothing running |
| Rescanning | `shown`, the old tree on screen |
| Unreadable | `shown`, `error`; its saved view waits for its return |
| Inside another | an `AskedInside` of an outer folder still being read; no row of its own |

| From | Event | To |
| --- | --- | --- |
| none | asked for | Resolving, or Inside another, or the open row is revealed |
| Resolving | resolved | First scan; Inside another; or gone, if it is open or listed |
| Resolving | an alias that leads nowhere | Unreadable, as a file |
| First scan | 200 ms pass (`SLOW_SCAN`) | browsable |
| First scan, Rescanning | the scan lands | Landed or Settled |
| First scan, Rescanning | the scan fails | Unreadable |
| Unreadable, as a file | a scan finds a folder there | Landed as a folder, and followed (EXP-10) |
| Landed | sizes arrive, or cannot be read | Settled |
| any | Refresh, Show Ignored, a file operation, a change on disk | the same row, a new generation |
| any | an outer folder lands and lists it | gone, its waiting folders handed on |
| any | Remove | gone; the folders that waited inside it are opened on their own (EXP-3) |

Invariants:

- Only a folder's latest scan lands: every landing compares the generation.
- No open folder is listed by another's tree (`absorb_listed_folders`; `state/folders/orders.rs`).
- A folder that was asked for is shown, or its row says why (`settle_asked_inside`; EXP-3).

### Scan and sizes

Where: `state/scan.rs`; `Folder::{activity, generation, rescan_pending, next_change, size_error}`.

| From | Event | To |
| --- | --- | --- |
| any | a scan starts | Listing; the scan before it is told to stop |
| Listing | listed, and the tree on screen has sizes | Sizes before display |
| Listing | listed, no sizes yet | Sizes on screen: the tree is shown while they are read |
| Sizes before display | measured, or measuring fails | Idle, the new tree in place |
| Sizes on screen | measured, or measuring fails | Idle |
| Listing, Sizes before display | a change on disk | the same, with `rescan_pending` |
| Sizes on screen | a change on disk | Listing again, once; the next change waits for the sizes (`NextChange::WaitsForSizes`; EXP-7) |
| any | it settles with `rescan_pending` | Listing |

Invariants: a scan's activity always ends (`finish_scan`, `finish_sizes`, `size_failed`); sizes arrive in a folder that never stops changing (EXP-7); once changes stop, the tree on screen is the disk's (EXP-1).

### Opens, batches and the files asked for

Where: `PendingOpens`, `record_batch_resolution`, `settle_asked_files`, `standing`, `state/folders/places.rs`.

A batch is open while paths of its call are unresolved. A file that was asked for is Listed (shown), Waits, Unlisted (gets a row of its own) or Forgotten. It waits while a path is resolving, while a folder that may hold it is unread, or while its row is read again.

Invariants, checked in every order by `orders.rs`: a batch counts its unresolved paths exactly, removals included; nothing waits once nothing runs. One path on a dead mount can hold back the files asked for after it; that keeps their order.

### Launch and restore

Where: `state/restore.rs`, `start_deferred_launch`, `finish_launch_plan`.

| From | Event | To |
| --- | --- | --- |
| Planning | every path is resolved | Restoring |
| Restoring | a folder lands, others are unread | Restoring; that folder's saved view is applied |
| Restoring | every folder is shown | Settled, or Waiting for sizes when sorted by size |
| Waiting for sizes | they all arrive | Settled |
| Restoring | the person uses a row | Settled: their choice wins |
| any | the last folder is removed | Settled |

Invariants: quitting before the restore settles saves what was still waiting (`take_snapshot`); an unreadable folder keeps its view; a saved folder that is opened while the launch is still planning takes its saved view with it.

### Browsing a folder still being read

Where: `state/browse.rs`, `crates/explorer/src/scan/outline.rs`. States: None, Opening, Live, Failed.

A first scan that turns slow opens an outline; opening a folder in it asks for that folder; every new scan and every landing ends it. Invariants: an outline never replaces a whole tree; a folder opened in it is read, after a Refresh too (EXP-8); one unreadable subfolder is marked and does not end the reader.

### Watcher

Where: `state/watch.rs`; `Folder::{watch_task, watch_error, rescan_pending}`, `follow_changes`, `Watched`.

| From | Event | To |
| --- | --- | --- |
| Off, Failed | the folder is followed, or read again | Starting |
| Starting | the watcher is up, or cannot be | Live, or Failed |
| Live | a change | Batching, 150 ms and up to 2 s in a busy folder |
| Batching | the window ends while a scan runs | the batch waits for that scan's tree (`Watched::Scanning`; EXP-1) |
| Batching | the window ends, and a scan would show the change | rescan |
| Batching | the folder itself moved, or events were lost | rescan, and Starting for a new root |

Invariants: one watcher per folder; a batch is judged against the tree that is on screen after it (EXP-1); an ignore file in a listed folder always causes a rescan, since its own rules can hide it; the wait shrinks again after 4 s of quiet. A change made between the scan's reading and the watcher's start is not covered: see [Left open](#left-open).

### Follow Folder

Where: `state/follow.rs`; `FollowState`, `Listed`, `SettleOutcome`.

| From | Event | To |
| --- | --- | --- |
| Off | turned on | Idle; every file listed now is seen |
| Idle, Settling | a scan lists files not seen | Settling |
| Idle, Settling | what is listed changed: Show Ignored, or the first whole tree | Idle; those files are seen, not followed (EXP-4) |
| Settling | every new file is still for 250 ms | the newest is shown |
| Settling | one is finished and others grow | the finished one is shown after two more checks, and the others are watched on (EXP-5) |
| any | the person navigates, or the folder goes | Off |

### Filter

Where: `state/filter.rs`, `crates/explorer/src/explorer/filtering.rs`; `requested`, `applied`, `generation`. Applied while the two are equal, Running while they differ. A result applies only to the tree and generation it was made for, and a new tree runs the requested filter again in place. No fault was found here.

### Checks, gallery and storyboard

Where: `state/checks.rs`, `state/gallery.rs`; `gallery_order`, `tile`, `view`, `presenting`.

The gallery follows the explorer's order, or a storyboard's (`gallery_order`). `open_storyboard_gallery` sets the latter. A check changed from a row, Select All or Clear ends it, and files checked any other way come after it (`gallery_order_live`).

Invariants: the gallery shows exactly the files a command on the checks takes (EXP-2); the focused tile is a checked file or none (`settle_view`); presenting has a file (`sync_presentation`); checks survive a rescan, and a file added to a folder that is checked whole is checked.

### History

Where: `state/history.rs`; `Step`, `Record`, `SearchRecipe`, `can_show`.

| Event | Effect |
| --- | --- |
| something else is shown | a step is added; what was ahead is dropped |
| the same place changes, such as the search text | the step is replaced |
| Back, Forward | the cursor moves to the next step that can be shown |

Invariants: Back and its button agree (`can_show`); a step that is shown exists, and is not on its way out (EXP-11); a search comes back whole: text, examples, kind, folder, options, order and concept (SEARCH-2).

### Pending focus, inline rename and drags

Where: `explorer_panel.rs`, `drag.rs`; `DraggedItems::{picked_from, reorders, reordered_folder}`.

A drag is over a folder, over a gap, or over neither; a frame without a drag clears it. Invariants: a drop acts on what was picked up, found again by path when the tree was replaced meanwhile, or does nothing (EXP-9); focus and a rename that wait for a scan give way to the person (EXP-6).

### What the model covers

`state/folders/orders.rs` runs every order of opening, refreshing, removing, resolving, landing, turning slow and browsing, for calls of one to three paths. It does not cover changes on disk, the sizes phase, a slow scan combined with Refresh or Remove, broken aliases, saved views, or the keyboard's focus. EXP-1, 3, 7, 8 and 10 lay there and have tests of their own.

## Stage and viewers

Code: `crates/viewer/src/stage.rs`, `stage/loading.rs`, and the view of each kind under `stage/`; `pdf/`; `quick.rs`.

### What the stage shows

Where: `Asked::of` works it out from `AppState` at each change; it is kept nowhere else. `Stage::sync` applies it.

| State | Held as |
| --- | --- |
| File | a file, or nothing |
| Folder | the folder's listing, Storage or Atlas |
| Gallery | the checked files as tiles |
| Search | the search page |
| Compare | two to four `compare_items` |
| Presenting | `presenting`, over File or Gallery |

When several hold, Search comes first, then Compare, Gallery and File. The Inspector lies over File or Compare, Related over File.

| From | Event | To |
| --- | --- | --- |
| File, Gallery | Present | Presenting (`can_present`) |
| Presenting | Esc, or nothing left to show | the view it began from |
| any but Presenting | Search | Search; Compare closes |
| any | Find Similar, a Smart View, a concept | Search; a presentation ends first |
| any but Presenting | Compare, with two files or more | Compare; Search closes |
| Compare | Done, Esc, any navigation | the view under it |
| Compare | one pane left | File, on that pane's file |

Invariants: Presenting excludes Search, Gallery's tiles and Compare; Search excludes Compare. `open_search`, `open_compare` and `start_presenting` keep that, and a failed deletion puts a view back only where nothing else was opened (STAGE-3). Commands act on the pane that shows (`pointed`).

### Empty stage and welcome tips

Where: `AppState::welcome_tips` (`WelcomeTips`), `Asked::empty` (`EmptyStage`), `stage/empty.rs`, `persist::Saved::welcome_tips`.

| State | Held as |
| --- | --- |
| Welcome | no folders open (`is_empty`), not scanning, `WelcomeTips::Show` |
| QuietEmpty | no folders open (`is_empty`), not scanning, `WelcomeTips::Hidden` |
| NoSelection | folders open (`explorer` on screen), nothing selected on the stage |
| None | a file, folder, gallery, search, compare, presentation, quick window, or first scan in flight |

| From | Event | To |
| --- | --- | --- |
| Welcome | Hide (`ToggleWelcomeTips`) | QuietEmpty; saved as `Hidden` |
| QuietEmpty | Show quick tips (`ToggleWelcomeTips`) | Welcome; saved as `Show` |
| Welcome | any folder or file opens | `WelcomeTips::Hidden`, then None while scanning, then NoSelection or the opened item |
| any | last folder removed | QuietEmpty (since `WelcomeTips` became `Hidden` when a folder opened, unless re-shown) |

Invariants: a quick window never alters `welcome_tips`; opening any folder automatically graduates from `Welcome` without requiring dismissal; `WelcomeTips` merges across copies in `persist::Versions`.

### File load

Where: `Stage::{load, showing, content, asked}`, `start_load`, `finish_load`, `show`.

| From | Event | To |
| --- | --- | --- |
| any | another file is asked for | Loading; the old file stays up until it lands |
| Loading | lands | Shown, or Refused with its reason |
| Shown | the folder is read again | Rechecking |
| Rechecking | the same stamp | Shown, the view untouched |
| Rechecking | another stamp | Shown, the new version |
| any | Search, Compare, Folder or Gallery | Idle; the load and the players are dropped |
| Shown, Loading | its handles are let go | Blank, until the operation lands ([above](#letting-go-of-open-media)) |

Invariants: a load lands only for the file and tree that asked for it (the replaced `Task`, and `staged`); `showing` names what `content` holds; a file that changed while it was read is read again, since its stamp comes from the open file. A refused file has no stamp, so each scan tries it again.

### Images and preload

Where: `stage/images.rs`. Absent, Decoding, Decoded, Failed. One decode runs for each path and stamp, and a picture that could not be read (an I/O error) is read again the next time it is asked for, as on Refresh; one that decoded as broken stays Failed until its stamp changes. The picture on the stage is never evicted; each evicted picture is released once. A picture with a side over 16,384 px, the largest texture GPUI draws on macOS and Windows, is held scaled down to that, and keeps its file's size for its dimensions, zoom and crop. No fault was found in `stage/document_images.rs`, the pictures of a Markdown document (Unread, Reading, Held, NoRoom).

### Image text recognition (Live Text)

Where: `stage/ocr.rs`, `Stage::{image_ocr, ocr_cache, ocr_worker}`, `stage/loading.rs` (`ensure_image_ocr`), `stage/zoom.rs` (`TextOverlayState`).

| From | Event | To |
| --- | --- | --- |
| Idle | decoded image on stage with OCR enabled and no matching `(path, stamp)` cache entry | Recognizing, on the background executor (encoded BMP sent to native OCR; `RenderImage` dropped before recognition runs) |
| Recognizing | another file, another stamp, or leaving the file view | Recognizing stays serialized until the native call returns; selection clears immediately and intermediate images are skipped |
| Recognizing | finishes for `(path, stamp)` | Idle (cached up to 16 images if provider unchanged; stage notifies if still showing), then immediately checks the currently shown image |
| Cached | image changed on disk (`stamp` changed) | Recognizing again once the new pixels decode |
| Selected | Esc, click outside text, or leaving the image | Unselected; Esc stays on the image while clearing a selection |

Invariants: at most one native OCR call runs at a time (`ocr_worker.in_flight` stays held until the call returns, so rapid navigation never stacks background workers or retains evicted decoded images); recognized text and selection highlights apply only when `(path, stamp)` matches the image currently on stage in file view; when no text is detected the HUD shows no Live Text control and `Copy` propagates to file copy.

### Text, table and diagram

Where: `show_text`, `tables_as_text`, `mermaid_mode`, `toggle_table`.

| From | Event | To |
| --- | --- | --- |
| Table, Diagram | T, or the button | its text |
| its text | T, or the button | Table, Diagram; the Find bar closes over a diagram (STAGE-8) |
| Diagram | Find, or a result opened at its text | its text |

A source over 256 KB is always text. The choice belongs to the stage, so it holds for the next diagram too.

### Find in a file

Where: `stage/find.rs`. Closed, closed with a highlight, Open, Open while Markdown is parsed. It closes with the file or the file view, and finds again in a new version. In Markdown, as in a table, the current match stays the current one as the text asked for changes, or the next after it where it no longer matches. Invariant: ranges belong to the text that is drawn, and the bar shows only where there is text to find in (STAGE-8).

### Pending jumps

Where: `AppState::{pending_match, pending_seek, pending_heatmap, pending_link}`, `forget_pending_jump`, `Stage::link`, `drop_link_if_its_document_was_left`, `land_link`.

| From | Event | To |
| --- | --- | --- |
| none | a result or a link is opened | Pending, with the path it is for |
| Pending | that file shows | taken, once |
| Pending | the person goes anywhere else | none (STAGE-5) |
| Link resolving | its document is left, for a file, Search, Gallery or Compare | none (STAGE-6) |
| Link landing | another place is opened | none |

Invariants: a jump lands only in its own file, and in the visit that asked for it. `a_clicked_link_opens_unless_its_document_was_left_first` walks 48 orders of a click, its answer, a rescan, another document, the same one again and Search.

The passage strip (`Stage::heatmap`) lives as long as the text that it was scored on: the same path and stamp (STAGE-9).

### Compare

Where: `compare_items`, `rename_compare_items`; `CompareView`, `ComparePane::{stamp, load, check_again}`, `load_pane`.

| From | Event | To |
| --- | --- | --- |
| Closed | Compare | each pane Loading |
| Loading | lands | Shown, or Failed |
| Shown | the folder is read again | the pane checks its stamp, and loads if it changed (STAGE-2) |
| Loading | the folder is read again | `check_again`: once more when it lands |
| any | its file is renamed here | the same pane, the new name (STAGE-4) |
| any | a pane is made while zoom is synced | the pane starts at the shared zoom and pan |
| any | its file is gone | the pane goes; one pane left opens as a file |

Invariants: a late load lands in its own pane, which is found by path; the active pane stays on its file when another goes (STAGE-7); a sound belongs to a pane that is there (MEDIA-7); each picture is released once.

### Inspector

Where: `stage/inspector.rs`. Hidden, Loading, Shown, No metadata. Metadata belongs to its target: another target replaces the load, whose `Drop` stops it. No fault was found.

### PDF view and helper

Where: `stage/pdf.rs`, `pdf/document.rs`, `pdf/helper.rs`. The view is Empty, Laid out, Drawing one tile, or Resting; the helper process is None, Starting (15 s at most), Open, Drawing or Dead.

| From | Event | To |
| --- | --- | --- |
| Drawing | the helper dies or takes too long | opened again once, if the file and its pages are the same |
| Drawing | stopped | Dead |
| Drawing | the page cannot be drawn | the page says so; no later layout asks for it |
| a page that failed | the zoom changes, presenting starts or ends, Refresh, or the view rests | asked for again |
| any | the view rests or goes | Dead, and reaped |

Invariants: a tile of one document never lands in another; one request at a time (a mutex); a helper never outlives the app (it ends when its input does).

### Mermaid

Where: `stage/mermaid.rs` for diagrams in Markdown, keyed by source and theme (Absent, In flight, Ready, Failed, NoRoom); `stage/mermaid/file_view.rs` for a file.

| From | Event | To |
| --- | --- | --- |
| Pending, or drawn in the other theme | a frame | In flight; an older one is cancelled |
| In flight | the theme is the drawn one again | Ready; the drawing under way is cancelled (STAGE-10) |
| Ready | zoomed | a sharper picture is on its way |
| Ready, zoomed, with none on its way | shown again | a sharper picture is asked for (STAGE-10) |
| any, in a file | the stage shows something that is not a diagram | Pending, with its pictures released; a drawing under way is cancelled |

Invariants: a drawing shows only for its own source and theme. The renderer in `crates/mermaid` holds no state between calls. A drawing that passes its deadline is Failed, and says so; only one the app stopped counts as cancelled.

### Zoom and crop

Where: `stage/zoom.rs`. Fitted, Zoomed, Panning; a crop is Offered, Active, Dragging or Reading. Leaving the picture, its mode or the presentation ends the crop (`clear_crop`), so a late one never opens Search. No fault was found.

### Quick window

Where: `quick.rs`, `open_quick_window`, `main.rs`.

| From | Event | To |
| --- | --- | --- |
| Opening | the window opens, or cannot | Open; or the main window opens instead |
| Open | a link to a file | Open, on that file |
| Open | Open in Full Window, or a link to a folder | Promoting |
| Promoting | the full window has the paths | Closed |
| Open | Esc, or the close button | Closed; the app quits if no window is left |

Invariants: a quick window on its way to the full one never quits the app (`quits_when_last`, and `QuitMode::Explicit` in `init`; APP-1); its sound ends with it (MEDIA-1).

### Folder on the stage

Where: `stage/folder.rs`. Current, Left, or built again after a scan, with the focus carried by name. Entries are looked up in the tree of now. No fault was found.

## Audio and video

Code: `crates/viewer/src/audio/`, `video/`, `stage/audio.rs`, `stage/video.rs`.

### Output device

Where: `audio/player.rs`: `Device`, `OutputDeviceState`, `open_output`, `run_output`, `Speaker`. A generation counts the openings.

| State | Meaning |
| --- | --- |
| Closed | never opened, or lost |
| Opening | a thread builds the stream |
| Open | a thread holds the stream until it is told to end |
| Missing | there is none, or it did not answer in 2 s: tracks run in silence on GPUI's clock |

| From | Event | To |
| --- | --- | --- |
| Closed, Missing | play | Opening |
| Opening | the stream starts | Open |
| Opening | it cannot start | Missing, with the reason |
| Opening | 2 s pass (`OUTPUT_OPEN_TIMEOUT`) | Missing |
| Open | an error that ends the sound (`loses_the_device`) | Closed, stopped, "Audio output lost" |
| Open | an error it recovers from: another default device, no real-time priority, a gap | Open |
| Open | the last engine goes | the stream ends |

Invariants: one stream for each engine, and a late opening changes nothing newer (the generation); Open means that sound comes out (MEDIA-3); the stream ends with its last engine (`Speaker`'s `Drop`; MEDIA-1).

### Player

Where: `SharedState`, `load_track`, `play`, `pause`, `stop`, `unload`, `seek_ms`, `sync_null_clock`, `fill_buffer_f32`.

| From | Event | To |
| --- | --- | --- |
| any | a track is loaded | Paused or Playing, on the new track |
| Paused, Ended, Failed | play | Playing; from the start after the end, read again after a failure |
| Playing | pause, stop | Paused |
| Playing | the end | Ended, or the start of the loop |
| Playing, streamed | its decoder failed | stopped at the last good frame |
| Playing, streamed, of no stated length | its decoder ends | Ended; its length is known from here |
| any | the file is let go | No track, if it is the one loaded |

Invariants: the mixer never sees half a track (one lock); a loop range belongs to its track; a video's sound does not loop by the audio's switch (`one_shot_track_ignores_audio_loop_toggle_while_preserving_preference`).

### Sound feed

Where: `audio/player/feed.rs`: `Ring`, `Feed`; the `audio-stream` thread, `serve`.

| From | Event | To |
| --- | --- | --- |
| Seeking, Filling | a chunk is read | Filling, Full or Ended |
| Seeking, Filling | a chunk cannot be read, twice | Failed |
| Seeking, Filling | the decoder panics | the same as an error (MEDIA-6) |
| none | its thread cannot start | Failed for good (`abandon`) |
| any | a seek inside what is held | the same |
| any | a seek elsewhere | Seeking, a new generation |
| any | the track goes | Stopped |

Invariants: a chunk read before a seek never lands after it; the thread ends with its track; Seeking always ends (MEDIA-6). `audio/player/feed_model.rs` proves the first two over every order that shuttle finds, with one decoder and one other thread. It does not cover the mixer, looping, two seeks, or a failure.

### Audition

Where: `audio/audition.rs`: `play`, `stop`, `stop_unless`, `release`. Used by the gallery, Search, Compare and the Atlas.

| From | Event | To |
| --- | --- | --- |
| any | a tile's sound is asked for | Decoding; the one before it stops |
| Decoding | lands, or fails | Sounding, or Idle |
| Sounding | the end | Idle |
| any | its tile, result or pane goes, or its view | Idle (SEARCH-7, MEDIA-7, MEDIA-10) |
| any | an operation is about to touch its file | Idle (MEDIA-4) |

Invariants: one sound at a time; stopping one never stops the track of another view (`unload` names the file).

### Audio view

Where: `stage/audio.rs`. Empty, Stopped, Playing, Selecting a slice. A slice under 150 ms, and under 0.5% of a shorter track, is a slip of the hand and is dropped (`is_slice`). A new track resets the slice; the same file, changed on disk, goes on from where it was; stepping on and straight back plays it again under Auto-Audition (`audition_again`; MEDIA-5), and so does stepping back to one that changed (`hear_again`). Its sound ends with the view (`on_release`; MEDIA-1).

### Video view

Where: `stage/video.rs`.

| From | Event | To |
| --- | --- | --- |
| Paused | play, where there is sound at that time, or sound of no stated length | Playing, timed by the sound |
| Paused | play, without sound or after its end | Playing, timed by GPUI's clock (`silent_anchor`) |
| Playing with sound | the sound ends first | Playing without |
| Playing | the end | Paused at the end, or the start when looping |
| Playing with sound | the device is lost | Paused, with the reason (`playback_error`; MEDIA-8) |
| any | no frame can be read | Failed, with the reason |
| Failed | play, or a seek | read again |

Invariants: a pause during a seek still shows the frame sought; an unknown duration waits for the end of the file.

### Video decoder

Where: `video/stream.rs`: `StreamRing`, `VideoFeed`, `worker_loop`, `frame_for`, `or_its_panic`; the `video-stream` thread and ffmpeg's process.

| From | Event | To |
| --- | --- | --- |
| any | a seek inside what is held | the same |
| any | a seek elsewhere | Seeking, a new generation; ffmpeg is ended |
| Seeking | opened | Decoding |
| Seeking, Decoding | an error, or a panic | Failed (MEDIA-6) |
| Decoding | the system's decoder gives no frame at all | ffmpeg |
| Decoding with ffmpeg | a read takes too long | ffmpeg is ended; Failed |
| any | the video goes | Closed; ffmpeg is ended and reaped |

Invariants: a frame from before a seek never shows after it; the good frames before an error are shown first (MEDIA-9); the start takes 12 s at most; no ffmpeg outlives its stream.

## Storage and the gallery's tiles

Code: `crates/viewer/src/stage/storage.rs` and `stage/storage/`, `stage/gallery.rs` and `stage/gallery/`, `crates/explorer/src/storage.rs`.

A deleted path is hidden, and stays in the tree until the folder's next scan lands. Dropping a `Load` stops its read and drops its result.

### Storage scan

Where: `StorageView::{scan_phase, scan_id, stale, error}`, `start_scan`, `finish_scan`, `on_hidden`, `rescan`.

| From | Event | To |
| --- | --- | --- |
| any | another folder | its kept report, or Initial: partial reports are shown |
| Idle | Refresh, or a change while it is open | Refreshing: the whole report stays up |
| scanning | a change | the same, and stale |
| scanning | done, stale | Refreshing again |
| scanning | done | Idle; the report is kept |
| scanning | an error | Failed, with Retry |
| scanning | the view is left | Idle, stale: scanned on the way back |

Invariants: only the newest scan changes the view (`scan_id`); a partial report never replaces a whole one; one change of ours causes one scan. The engine's own scan ends when its queue is empty and no worker is busy, and a cancelled one never returns a report. A root it cannot read is an error, and leaves the caller's stop flag alone. No fault was found in either.

### Report, slice and cache

Where: `base_report`, `arrived`, `slicing`, `shown`, `cache`, `cache_report`.

A report that arrives is sliced for the filter: at once, or in the background for a kind or a name. A slice that lands after the filter or the report changed is followed by another. Invariants: a slice is shown only with the report and filter it was made from; a folder in view that is gone gives way to its nearest parent; no partial or stale report is kept. No fault was found here, but what read the reports did not always know which one it had read (STORE-6).

### Deletions in Storage

Where: `applied_deleted`, `pending_verified_deletes`, `apply_optimistic_deletions`.

| From | Event | To |
| --- | --- | --- |
| Shown | a deletion begins | Hidden |
| Hidden | it fails, or is undone | Shown, with its size back |
| Hidden | it lands | Hidden until a scan that began after it |
| Hidden | that scan confirms it | forgotten; the duplicates' review stays where it was (STORE-3) |

Invariant: the report is never cut, only what is drawn from it, so a failure restores every total.

### Duplicates

Where: `stage/storage/duplicates.rs`: `DuplicatesKey`, `ensure_duplicates_loaded`, `prune_paths`, `invalidate`.

| From | Event | To |
| --- | --- | --- |
| Not asked | the tab is drawn | Searching |
| Searching | lands | Found, or the reason why not |
| Found | another folder, filter, profile or sensitivity | Searching, from nothing |
| Found | only the index moved | Searching, the groups still up |
| Found | a copy is deleted | its group is shorter; the review stays on its group and copy (STORE-3, STORE-8) |
| Found | the copy to keep is deleted | Searching |
| Found | Check, or Trash Redundant | Verifying ([above](#trash-redundant)) |

Invariants: groups found for other files are never acted on (the key); no file is the one to keep in one group and redundant in another; four previews are read at most, stopped ones included, and those no longer in view are stopped (`LOUPE_THUMB_LOADS`, `stop_thumbs_except`).

### By Topic and Compare Folders

Where: `stage/storage/topics.rs` (`TopicsState`, `TilesKey`), `stage/storage/compare.rs` (`CompareState`, `CompareKey`). Both search again when their key differs from what is in view, and keep what they show when only the index moved.

Invariant for these and Duplicates: which files a bucket filter lets in is judged by the whole report, and a folder without one is scanned first (`IndexedFiles::sorted_by`, `cache_report`; STORE-6). Until the whole report of the folder in view is there they wait (`waits_to_sort`), and one read while its folder changed is used but not kept (`folder_rev`). A file without a row of its own is found by its name (`StorageReport::file_bucket`; STORE-7). By Topic and Compare Folders leave out a deleted file at once, before the index forgets it (`is_left`).

### Thumbnail reads

Where: `stage/gallery.rs`: `loading`, `pump`, `start`, `landed`; `LOADS` is 4.

| From | Event | To |
| --- | --- | --- |
| Not wanted | on screen, and within the budget | Queued |
| Queued | a slot is free | Reading |
| Reading | scrolled away | Stopping, in its slot until it ends |
| Reading, Stopping | ends | its slot is free, and the queue goes on |

Invariants: four reads at most, stopped ones included; no slot is lost; only what fits the memory budget is asked for, so nothing is read forever. No fault was found.

### Thumbnail

Where: `stage/gallery/thumbs.rs` (`Entry`), `stage/gallery/read.rs` (`Read`).

| From | Event | To |
| --- | --- | --- |
| Absent, Too small | read | Checked, or Failed |
| Checked | the folder is read again | To check |
| To check | the same stamp, or another | Checked, or read again |
| Failed for the file's own reason | the folder is read again | Failed while the stamp is the same |
| Failed for want of a tool, or by the helper | the folder is read again | read again (`of_failed_media`, `of_refused_page`; STORE-5) |
| any | over the budget | Absent |

### Thumbnails on disk

Where: `stage/gallery/disk_cache.rs`. Absent, Writing (a temporary name), Published, Corrupt. A rename publishes, so no reader sees half an entry, in this copy of the app or another; the name holds the file's length and time, so a changed file never matches. Two copies count their own writes, and together can pass the budget until either counts again. No fault was found.

### Strip, grouping and scroll

Where: `stage/gallery.rs`: `hover_strip`, `groups`, `grouped_from`, `follow_rescan`, `reveal`; `stage/grouping.rs`.

A hover strip belongs to its file by path. Groups are found again when the items, folder, order, vectors or mode change, and the old ones stay up meanwhile; a key or click acts on the file drawn. Invariant: a scan does not move a view that was scrolled away from its focused tile, grouped or not (STORE-4).

## Search index and models

Code: `crates/viewer/src/search.rs` and `search/`. Its passes are scheduled by `explorer_panel/content/library.rs`.

### Encoder actor

Where: `search/actor.rs`: `WorkerLifecycle`, `QueueState`, `unload_and_wait_timeout`, `worker_loop`. One for each store and setting (`SearchSettings`, including `IndexingResources`).

| From | Event | To |
| --- | --- | --- |
| Stopped | the first request | Idle |
| Idle, no model | a request | Loading |
| Loading | loaded | Busy |
| Loading | it fails, or panics | Idle, no model; the request gets `ModelLoadError` |
| Busy | the request ends | Idle, loaded |
| Busy | the request panics | Idle, no model |
| Idle, loaded | idle timeout elapses without work (60 s `Low`, 180 s `Balanced`, 300 s `Max`) | Idle, no model |
| any | an unload is asked for | what waits is answered with an error; Idle, no model, once the work in hand ends |
| unloading, Busy | 200 ms pass | the server is killed, so the work ends |

Invariants: every request that was accepted is answered; a search goes before indexing that has not started; an unload is asked for only by one whose own work is stopped or will be put back (INDEX-2, SEARCH-4); a setting changed and changed back keeps its encoder (INDEX-6).

### llama-server

Where: `search/backend/llama.rs`: `ManagedProcess`, `LiveChildren`, `spawn_server`, `build_server_command`, `wait_until_ready`, `restart`, `reap_orphaned_servers`, `sweep_killed_searches`; `search/throttle.rs`: `ResourceBudget`.

| From | Event | To |
| --- | --- | --- |
| None | a model is loaded | Starting |
| Starting | it answers `/health` | Ready |
| Starting | it ends, or 30 s pass | None; tried once more on the processor alone |
| Ready | a request finds it gone or broken | started again, once |
| Ready | an error with a reason, for one item | Ready; that item fails |
| any | killed on purpose, or the app quits | None, and not started again |

Invariants: no server outlives a normal quit; one left by a crash, or by a search from a terminal or over MCP that was killed, is ended at the next load (its pid file), and that search's temporary folders go with it; a process is ended, and a folder removed, only when the process that made it is gone; a pause never starts one; `ResourceBudget` scales slots, context/batch size, CPU and HTTP threads, polling (`--poll 0` in `Low`/`Balanced`), multimodal batch tokens, and OS priority (`--prio -1` on Unix, `IDLE_PRIORITY_CLASS` on Windows in `Low`) while keeping `-c = 4096 * slots` and `-b >= 4096` so long passages do not fail context checks.

### Folder pass

Where: `search/library.rs`: `IndexPhase`, `build`, `encode_and_commit_batch`, `finalize_build`; `search/throttle.rs`: `ResourceBudget`, `SystemMonitor`, `SystemPressure`, `wait_interruptible`; `schedule_library`, `library_finished`.

| From | Event | To |
| --- | --- | --- |
| Held | nothing holds it: not paused, removed, repaired, or without a model | Pending |
| Pending | its turn, one folder at a time | Scanning, then Checking |
| Checking | a file is new or changed | Reading, then Embedding |
| Embedding | a file fails | the same; the failure is recorded for the version that was read (INDEX-1) |
| Embedding | the model fails | Failed |
| any | stopped | Pending |
| Checking | nothing is left | Finalizing |
| Finalizing | | Done; files not seen are removed, except in folders that could not be read (`keys_inside`; INDEX-3) |
| Failed | Retry, a scan, another setting, a finished download | Pending |

Invariants: a pass that was stopped or failed removes nothing; what was encoded before a stop is kept; one pass runs at a time; downloading the media encoder does not end a pass (`unloading_encoders_after`; INDEX-2). Between batches, `pace` samples `SystemMonitor` (RAM, OS power/thermal state, and external CPU load) together with `in_background` (tracked from window activation) and rests via `wait_interruptible` (waking within 25 ms on stop or quit), reporting any active `SystemPressure` on `Progress`. `search/library/prefetch_model.rs` proves over every order that a batch read ahead (for 0, 1, or 2 prefetch slots) is encoded or given back.

### A file's record

Where: `search/index.rs`: `probe_file`, `commit_encoded`, `record_failure_of`, `keep_unread`, `reconcile`.

| From | Event | To |
| --- | --- | --- |
| Unknown | encoded, and unchanged since | Stored |
| Unknown | encoded, and changed meanwhile | Unknown |
| Unknown | it cannot be decoded, and is unchanged since | Failed, for that version |
| Unknown | it cannot be decoded, and changed meanwhile | Unknown (INDEX-1) |
| Unknown | it cannot be read just now | Unknown; what was stored stays |
| Stored, Failed | its size, date or settings differ | Unknown |
| Stored | a pass ends without having seen it | gone, with its text and its place in the Atlas |

Invariant: what is stored, a failure too, is about the file of that size and date (`FileVersion`).

Without the media encoder, an image is opened only for its text. One that holds none is noted (`media_metadata_checked`) and not opened again until its size or date differs, or another version of the app opens the index. One that could not be opened is not noted.

### Pass inventory

Where: `search/inventory.rs`. A file waits, is in hand, or is done: indexed, ignored or failed. The three add up to the total. `unreadable` names the folders that could not be read (INDEX-3).

### Index file

Where: `search/index.rs`: `index_lock`, `Index::open`, `delete_index`, `write_atlas_coords`.

| From | Event | To |
| --- | --- | --- |
| Absent | indexing opens it | In use: its lock is shared |
| In use | closed | Free |
| Free | deleted | Absent |
| In use | deleted | refused |
| Absent | a late layout of the Atlas | Absent: a layout takes the lock, and saves only where there is an index (INDEX-5) |

### Vectors in memory

Where: `search/slab_cache.rs`. Absent, Reading, Current, Behind (the file was written, and this was not told). A reader never gets vectors that the index no longer holds; `slab_cache/orders.rs` proves it for one writer and two readers. One that keeps its vectors has to be told of removals: see the next machine.

### Search session

Where: `search/hybrid.rs`: `HybridSession`, `run_query`, `apply_commands`, `MultiRootVectors`, `still_holds`.

| From | Event | To |
| --- | --- | --- |
| any | a newer query | Names and text |
| Names and text | 120 ms without typing, or Enter | Encoding |
| Encoding | the vector arrives | Answered |
| Encoding | the model fails | Ended, with the error |
| Answered | the index gained files | ranked again after 1.2 s |
| Answered | the index lost files, and these vectors still hold them | read again, then ranked (INDEX-4) |

Invariants: a query is never ranked with the vector of another; a result is of a file that is still in the index (INDEX-4).

The names come first, without dates. Every later answer reads the dates it lacks (`date_shown`), of the files it shows and no others, and a newer query or a stop ends the reading.

### Atlas layout

Where: `search/atlas.rs`: `build_or_load_atlas`. Kept, Kept in part, Building. A cancelled layout saves nothing; new vectors of a file take its place away in the same transaction.

### Model files

Where: `search/pack.rs`, `search/pack/shared.rs`.

| From | Event | To |
| --- | --- | --- |
| Missing, Partial | download | Partial, then Staged |
| Staged | the digest matches | Installed; over an old copy only when nobody reads it |
| Staged | it does not | Missing |
| Partial | paused | Partial |
| Partial | paused, and another window waits for it | that window goes on with it |
| Installed | removed | Missing; refused while it is read |

Invariants: only verified files are published; files are not replaced or removed under a reader (`use.lock`); two windows download the same thing once.

### Journal and command line

Where: `search/diagnostics.rs`, `search/cli.rs`. An operation in the journal is Started, then Finished, Failed or Cancelled, a panic included. A search from the command line works on a copy of the index that did not change while it was made, and writes nothing. No fault was found.

## Search page, Index Settings and Atlas

Code: `crates/viewer/src/stage/search.rs`, `stage/related.rs`, `stage/atlas.rs` and `stage/atlas/`, `explorer_panel/content.rs` and `content/`.

### Search query

Where: `StageSearch`, `SearchJob`, `Freshness`, `SearchHold`, `run_search_with`, `stop_job`, `handle_index_event`.

| State | Held as |
| --- | --- |
| Idle | no text, no examples, no concept |
| Names and text | `phase1_task`: without the model |
| Asking the worker | a `SearchJob` whose answer is still to come |
| Settled | an answer, with a warm worker or none |
| Stale | must search again |
| Held | stopped by the app, which will let it go on |
| Failed | an error |

| From | Event | To |
| --- | --- | --- |
| any | another query | asking, or names and text; the one before is dropped |
| any | nothing left to search for | Idle; a sound that was heard stops |
| asking | the answer to this query | Settled |
| any | the folders or the tree change | searched again if it shows, else Stale |
| any | the index moved | Stale, then searched again with the rows up |
| any | an operation needs the model alone (`StopSearch`) | Held: `SearchHold::Stopped` |
| Held | the model is being repaired | names and text (`SearchHold::WithoutModel`; SEARCH-1) |
| Held | the model is free | searched again (SEARCH-9) |

Invariants: only the last query's answer shows (`search_generation`, `accepts`); one worker for each page; a search that the app stopped says that more is to come, and goes on by itself (SEARCH-9); while model files are replaced, no search holds them (SEARCH-1); a sound that is heard has a row with its button (`stop_a_sound_left_behind`; SEARCH-7).

### Concepts

Where: `Lesson`, `Searched`, `to_learn`, `training`, `unlearned`, `learn_next`; `AppState::save_concept`.

| From | Event | To |
| --- | --- | --- |
| none | Save as Concept | a lesson waits its turn |
| Open | More like this, Less like this | a lesson waits its turn |
| Waiting | nothing is being learned, and the store is free | Learning, from the concept as it is saved then |
| Learning | learned | saved; shown if what it is about is still searched; the next lesson |
| Learning | it cannot be learned | the error shows while what it is about is searched, whatever the next lesson does; what is saved stays; the next lesson |
| Waiting, Learning | the concept is deleted | dropped |
| Open | typing, pasting an example, Esc | an ordinary search (SEARCH-6) |

Invariants: every example ends in the saved concept or in an error, whatever happens meanwhile; the error shows with the search it was asked from, and with no other; and a deleted concept stays deleted (SEARCH-5).

### Search in the history

Where: `SearchRecipe`, `keep_search_recipe`, `take_pending_recipe`, `StageSearch::restore`. Back and Forward bring the whole recipe back: text, examples, kind, folder, options, order and concept (SEARCH-2), and the rows are sorted by that order (`sort_by`). Requests from elsewhere, such as Find Similar or a Smart View, are taken once.

### Results

Where: `results`, `visible`, `selected`, `chosen_by_person`, `ResultVectors`. The best result is selected until the person chooses one, which is then followed by its path. A click opens the row that is drawn. No fault was found in the grouping of results.

### Model download

Where: `explorer_panel/content.rs`: `DownloadJob`, `stopping_downloads`, `downloads_in_the_way_of`, `download_event`.

| From | Event | To |
| --- | --- | --- |
| Idle, Failed | Download, Resume, Repair or Retry | Downloading; a repair waits for searches and indexing to stop |
| Downloading | done | Idle; the folders are queued again |
| Downloading | an error | Failed, with what Retry repeats |
| Downloading | Pause, another profile, or its files are removed | Stopping |
| Stopping | another operation on the model files | that one waits for it to end (SEARCH-4) |
| Stopping | ended | Idle |
| Stopping | done after all | Idle; the folders are queued again (SEARCH-11) |

Invariants: one download at a time; a late event of an older one changes nothing, except that its files are there (`download_generation`; SEARCH-11).

### Library queue

Where: `explorer_panel/content/library.rs`: `QueueState`, `Source`, `Active`, `schedule_library`, `library_finished`.

A folder is Waiting, Running, Done, Failed, Left out, or passed over while it is offline, switched off or being cleared. Everything is held while paused, while an index is removed, while settings are read, and while the model is repaired or missing.

Invariants: one pass at a time; every hold ends; a folder removed and added again is indexed. An operation that needs the model or the index alone sends `StopSearch` with a barrier and waits until every worker is done. No fault was found.

### Index Settings and Verify

Where: `explorer_panel/content/storage.rs`: `Settings`, `FileChecks`, `VerifyState`.

| From | Event | To |
| --- | --- | --- |
| Closed | opened | Reading |
| Reading | read, or not | Shown, or Error |
| Shown | Remove, Discard, another setting | Reading |
| Shown | an indexing pass ends | Shown, with the result of Verify kept (SEARCH-3) |
| Reading | an indexing pass ends | Reading, then read once more; the first read still lands, with its error if it failed |
| Verify: Idle | Verify | Verifying, one at a time |
| Verify: Verifying | lands | Verified, Corrupted or Error |
| Verify: any | its file is replaced or removed, or another profile is chosen | Idle |
| any | closed | Closed; Verify is cancelled |

Invariant: Verify ends in a result that the person sees, unless they close it or change what it checks (SEARCH-3). What it found is kept apart from what is read again (`FileChecks`). The list of issues is worked out from what is stored and holds no state but its filters.

### Related

Where: `stage/related.rs`: `target`, `asked_moment`, `shows_a_part`, `read_next`, `focused_index`.

| From | Event | To |
| --- | --- | --- |
| any | another file | Loading |
| Shown | the sound or text moves to another part | that part's neighbours are read, the rows up |
| Shown | that part has none | the whole file's neighbours (SEARCH-10) |
| Refreshing | another request | one more read when this one lands |

Invariants: rows belong to the file on the stage; the same moment shows the same rows, however it was reached; the focus stays on its file when the rows change (SEARCH-10).

### Atlas

Where: `stage/atlas.rs`: `ensure_loaded`, `finish_load`, `install_layout`, `retry`.

| From | Event | To |
| --- | --- | --- |
| any | another folder | Building, from nothing |
| Shown | the index moved | Building, the old map up |
| Building | the index moved | the build goes on, then another |
| Building | lands | Shown, Empty or Error |
| Error | Retry, or the page is opened again | Building (SEARCH-8) |
| Building | the page is left | stopped; it builds on the way back |

Invariants: a map of another folder never shows; index changes cannot starve a build. What is selected, drawn round or kept as a storyboard is found again by path in each new map.

### Compass

Where: `stage/atlas/compass.rs`. The Atlas mode, or the Compass, Settled, Projecting or Failed. Each projection cancels the one before and lands only in its own mode and map. A command that gives only some poles leaves the others as they were (`set_compass_axes`). `stage/atlas/compass/orders.rs` walks 1,372 orders of three events from each of two starts. It leaves out the encoder, a switch of profile, another folder, real builds, and text typed in a pole. No fault was found.

## Command Control Center, Keymap and MCP

Code: `crates/viewer/src/commands/`, `crates/viewer/src/mcp/`.

### Command Palette

Where: `commands/palette.rs`, `commands/frecency.rs`, `commands/dispatch.rs`.

| State | Held as |
| --- | --- |
| Closed | no palette dialog open |
| Commands / QuickOpen / Shortcuts | `CommandPaletteView` with `InvocationContextSnapshot` captured before opening |
| SubPrompt | `sub_prompt: Some(SubPrompt)` for a parameterized command |

| From | Event | To |
| --- | --- | --- |
| Closed | `OpenCommandPalette` (`⇧⌘P` / `F1`) or `OpenQuickOpen` (`⌘P`), not presenting | Open in that mode; `needs_focus` defers focus to the search input after `Command` mounts |
| Open | query typed or prefix (`>`, `?`, `@`, `#`) | re-ranked list via `matcher::rank_commands` + `FrecencyState` |
| Open | `Enter` on direct command | closes dialog, restores `origin_focus`, dispatches GPUI action or `commands::dispatch::execute`, and records one use; a command that fails says why in a notification |
| Open | `Enter` on parameterized command | SubPrompt; `needs_focus` re-focuses input |
| SubPrompt | `Esc` with non-empty query | SubPrompt with empty query |
| SubPrompt | `Esc` with empty query | Open (root palette); `Cancel` is intercepted before reaching `Dialog` |
| Open | `Esc` with empty query | Closed; `origin_focus` restored |
| any | presenting (`AppState::is_presenting`) | blocked; palette never opens over a presentation |

Invariants: availability and shortcut badges reflect the pre-open `InvocationContextSnapshot` rather than the dialog's own focus path; sub-prompt choices rank by fuzzy label match before detail match; Quick Open searches the complete workspace tree (synchronously up to 25,000 nodes and off-thread with generation/cancellation on larger trees) and limits only the returned top 80 matches; a use shows in the ranking at once and is added to `command-frecency.json` in the background, under a file lock, to what other copies of the app saved there; `AppView::new` never reads or writes `command-frecency.json`.

### Keymap and Shortcut Recorder

Where: `commands/keymap.rs`, `commands/shortcuts_dialog.rs`.

| From | Event | To |
| --- | --- | --- |
| Default | `KeymapState::init` after `gpui_kit::init` | snapshotted `kit_base` bindings preserved (`META_KIT_BASE = 3`), viewer defaults (`2`), user overrides (`1`), presentation guards (`0`) |
| Idle | `Rebind` / `Reset` via UI or `shortcuts.*` command | validates keystrokes/chords, checks exact and chord-prefix conflicts and `FILE-1` bare-Enter guard, refuses to replace a command that cannot be rebound, applies the change to what `keymap.json` holds (under a file lock, so copies of the app keep each other's changes), recompiles GPUI keymap, reinstalls system menus |
| Idle | the change cannot be saved | Idle, with the old shortcuts; the dialog and the command's reply say why |
| Shortcuts dialog: Browsing | click Edit on a row | Recording (`recorder_focus` focused; `cx.intercept_keystrokes` takes each key before any binding, up to a 2-keystroke chord) |
| Recording | `Tab` or `⇧Tab` after a first keystroke | Recording; focus moves to Cancel and Save, which get their keys as usual |
| Recording | `Esc` in the recorder, or Cancel | Browsing |
| Recording | focus leaves the recorder and its buttons, the window goes inactive, or the dialog closes | Browsing or closed, nothing saved |
| Recording | Save / Replace | commits override, reloads rows, returns to Browsing; if it cannot be saved, Recording, with the error |

Invariants: calling `cx.clear_key_bindings()` during reload always replays the snapshotted GPUI Kit base bindings first so built-in `Input`, `Dialog`, and `Command` keys never vanish; newly rebound global user keys automatically receive `NoAction` shields in Presentation contexts; unreadable `keymap.json` is moved aside to `keymap.json.bak`; the recorder's interceptor lives only while Recording and takes keys only while `recorder_focus` itself has focus.

### Local MCP Server and Stdio Bridge

Where: `mcp/http.rs`, `mcp/bridge.rs`, `mcp/processor.rs`, `mcp/stdio.rs`, `mcp/dialog.rs`.

| State | Held as |
| --- | --- |
| Off | `McpAccessMode::Off`; no listening socket, no `mcp-instance.json`, zero title-bar pixels |
| Live (`ReadOnly` / `UiControl` / `Full`) | `LoopbackMcpServer` bound to `127.0.0.1:0`, `0o600` `mcp-instance.json` written, bounded GPUI `pump_task` draining RPC requests onto the main thread |
| Offline stdio (`strikebrain-viewer mcp`) | GUI closed, `--offline`, or instance unreachable; read-only queries over saved workspace roots and existing indexes |

| From | Event | To |
| --- | --- | --- |
| Off | user enables mode in MCP Server dialog or `STRIKEBRAIN_VIEWER_MCP` | Live; title-bar `MCP` pill appears |
| Off | the server cannot start | Off; the dialog shows the error |
| Live | `accept` fails for 30 s without a break (a failure that clears sooner is tried again every 80 ms) | Off; the dialog says that the server stopped |
| Live | mode switched between `ReadOnly`, `UiControl`, `Full` | Live; policy updates immediately and `mcp-instance.json` updates |
| Live | mode set to `Off`, window closes, or app quits (`leave_now` / `on_app_quit`) | Off; accept loop wakes and joins, `mcp-instance.json` deleted if it still holds this server's token |
| Stdio request | valid live `mcp-instance.json` reachable | proxied to `http://127.0.0.1:<port>/mcp` with `proxy(None)` and Bearer token (re-reading instance once on 401) |
| Stdio request | the app answers `503` | asked again up to 5 times, 200 ms apart, then a JSON-RPC error; never answered offline |
| Stdio request | GUI closed or connection refused | handled in `offline_read_only` mode (GUI-only commands return `gui_not_running`) |

Invariants: every `127.0.0.1` request is admitted under a 16-connection cap (`503` without spawning excess threads), bounds request-line and header reads before allocation to 32 KiB (`431`) with a 5 s deadline for all the headers together (`408`), rejects any `Origin` header (`403`), non-loopback `Host` (`403`), invalid/missing constant-time Bearer token (`401`), and bodies over 1 MiB (`413`); every MCP command enforces `SafetyTier` ceilings (including requiring `ui_navigation` for `open_in_stage: true`), refuses `InteractiveOnly` commands (including clipboard transfers `file.paste` / `file.move_here`), honors `dry_run: true` without mutating state or disk, confines file reads and mutations strictly inside currently open workspace roots (preserving symlink leaves for mutation sources and never trashing a top-level root), and executes `query_library`, `read_file_preview`, and heavy I/O commands (`storage.*`, `search.*`, `inspector.get_metadata`, `index.list_issues`) on background worker tasks with per-request deadline and shutdown cancellation so the GPUI UI thread never blocks. Only a choice in the dialog changes the saved mode: `STRIKEBRAIN_VIEWER_MCP` applies to one run, and a server that fails leaves the saved mode as it was. With `STRIKEBRAIN_VIEWER_STATE` set, the app and the stdio bridge both look for `mcp-instance.json` beside that state file.
