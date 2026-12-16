# Automatic stop: safe release gate

The calendar event and microphone monitor are not proof that the local user left. Neither silence, mute, backgrounding, Wi-Fi loss, nor an expired calendar event may stop capture. The old `meeting_ended` notification also is not a production source for local departure.

This draft adds a decision policy and fixtures only. It has **no production event source**, adds no permissions, and changes no recording behavior. Do not advertise or merge it as a complete feature.

## First supported integration: Google Meet

Use affirmative local-participant departure for the exact recording attempt. A meeting ending for everyone, or another participant leaving, is not the local participant leaving. Google Workspace Events [limits invited users](https://developers.google.com/workspace/meet/api/guides/events-overview#limitations) to conference-start and transcript-ready events, so don't assume participant-left delivery for invitees. Evaluate a separately consented [Meet REST participant-session read](https://developers.google.com/workspace/meet/api/reference/rest/v2/conferenceRecords.participants.participantSessions/list) with a consenting organizer and a consenting ordinary invitee. Verify access, identity binding to the connected account and exact conference instance, and timing in each role before deciding whether it is viable. Where the data is unavailable, retain manual Stop; don't fall back to a timing guess. If a browser integration is needed instead, it must be opt-in, limited to the meeting's origin, and verify the connected-to-left transition for the bound local tab without reading captions or messages. Missing access, a closed integration, or an unsupported browser is not affirmative proof of departure.

## Native handoff and acceptance

- Bind observations to an opaque capture-attempt ID created at admission, as well as the thread, conference instance, and local session. Revalidate the same attempt atomically at the stop request; a thread ID alone can refer to a later recording.
- Use the same existing native capture cutoff, transcription drain, and note finalizer as manual Stop. Do not start a second synthesis pipeline. Preserve the tail, make repeated signals harmless, and surface a recoverable failure without silently retrying against another attempt.
- On a signed candidate and isolated test profile, test a real supported call with synthetic input and a second test participant who remains in the call. Leave the meeting with the local user and verify exactly one saved note after restart. Also test muting, silence, scheduled overrun, another participant leaving, connection loss, quick rejoin, manual-stop races, another capture in the same thread, and missing permissions. Keep the manual path available and run recovery regression checks.
- Publish only the signed build containing the verified integration after native QA. The pure decision tests are not release evidence.
