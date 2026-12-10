# Mac meeting snapshots

The floating recording pill and in-meeting Notes both offer a still snapshot while recording. The Mac's area picker is explicit: drag the area that contains the slide, diagram, or other information you want to keep. Esc cancels. A snapshot is attached to that meeting, saved only on the current Mac, and not sent to AI, exports, or other users. No automatic screen/video capture is enabled. Windows UI is unchanged.

## Signed Mac QA (use a disposable profile and synthetic slides)

1. Open a synthetic meeting, start recording and open another app with a test slide. Take a snapshot from the floating pill. Grant Screen & System Audio Recording if prompted. Verify the recording and Stop controls remain usable; repeat after intentionally denying permission and verify a useful message, no change to audio capture, and no saved image.
2. Select only a portion of the synthetic slide. Reopen Notes, choose the timestamp and inspect the preview. Confirm only the selected region is shown. Quit and reopen the app; check the preview survives. Remove it and verify that it is gone after reopening.
3. Start another meeting and press Esc in the picker. Confirm no attachment. Try rapid double-clicks, stopping before releasing the selection, and switching profiles while the picker is open. None should save to an unintended meeting or profile.
4. Confirm Notes still saves normally with or without a snapshot, that the native pill is not clipped, and that local-only, ZDR and cloud settings all keep snapshots local.

5. Take snapshots in two synthetic meetings. Use Delete Recording on the first and verify its PNG is gone on disk; check that the neighboring meeting’s PNG still opens. The linked Rust regression also forces a DB error after staging and checks that the original image is restored.
