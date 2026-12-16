# Capture sources

Capture sources lets a user see which meeting apps and microphones Recall can see, without starting a recording.

## Sub-features

- `sources-cli` prints apps and microphones from `recall sources`.
- `sources-helper` prints the Swift helper's source list.
- `sources-probe` runs the CoreAudio tap probe and stops.

## How to get to it (user POV)

- Run `recall sources`.
- Run `recall audio-tap-probe`.
- From the checkout, run `swift run --package-path capture-helper recall-capture list-sources`.

## Driving it with verify-recall

Preconditions:

- `verify-recall doctor` exits 0.
- `verify-recall build` has produced `target/debug/recall`. The helper binary may already exist; if it does not, `swift run` builds it.

- **CLI list.** Run `verify-recall sources`. The first stdout block starts with `Recall sources`, then `Apps:` and `Microphones:`. Exit code is 0. A missing microphone permission is still a completed list when the status line names the permission. An empty app list prints `No meeting apps or browsers detected`.
- **Helper list.** The same command then runs `recall-capture list-sources` (the built binary, or `swift run` when the binary is absent). Stdout contains `"type": "source_list"` and a `microphones` array.
- **Probe.** Run `verify-recall recall -- audio-tap-probe`. Exit code is 0. Stdout contains `audio_tap_probe_ok` and `audio_tap_probe_stopped`. This probe does not leave a session directory.

## Gotchas

- `recall sources` does not record a take. Do not treat it as proof of `record-take`.
- Permission is per launching app. A list printed by `target/debug/recall` does not prove Ghostty may capture, and a Ghostty recording does not prove `swift run` may capture.
- The probe checks that the tap API starts and stops. It does not prove the call meter moved. Audible call audio is a separate check and is not this feature.
- `verify-recall sources` does not pass `--storage` and does not create a session. If a session directory appears, the run failed.
