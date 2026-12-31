# Privacy Mode

See the canonical [Desktop privacy and data retention documentation](../PRIVACY.md) for current mode definitions, OAuth paths, telemetry, retention limits and self-hosting caveats.

Privacy Mode is an enforced application inference policy, not a network sandbox. Settings offers both On-device only (local inference) and Zero-retention inference (eligible cloud routes or local inference). Account connections, downloads, updates and sharing have separate network boundaries. The machine-readable [data egress manifest](../src/src-tauri/data-egress-manifest.json) and its status hash are available for inspection; neither certifies all live outbound traffic.

## Privacy pilot evidence

For paid privacy-pilot deep links, the desktop can keep a minimal evidence
receipt in local browser storage while Privacy Mode is enabled. The receipt is
updated only after a successful assistant response. It records the paid
attribution ID, experiment variant, successful-inference timestamps, active
experiment weeks, and bounded connected-data source labels. A local file is
counted only when its attachment bytes were included in the successful request;
native Google email/calendar is counted only when fetched context was included.

The receipt never includes prompts, responses, file names, file contents, or
account identities. It is not sent to Amplitude or any other service. A user can
review and copy it from Settings; the receipt itself leaves the computer only
when the user chooses to share it.
