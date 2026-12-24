# System Architecture

Open Meeting Notes is a self-contained desktop application built with [Tauri](https://tauri.app/). It combines a Rust-based backend with a Next.js frontend into a single, efficient, and cross-platform application.

## High-Level Architecture Diagram

```mermaid
graph TD
    subgraph User Interface
        A[Next.js Frontend]
    end

    subgraph "Core Logic (Rust)"
        B[Tauri Core]
        C[Audio Engine]
        D[Transcription Engine]
        E[Database]
        F[Summary Engine]
    end

    A -- Tauri Commands --> B
    B -- Manages --> C
    B -- Manages --> D
    B -- Manages --> E
    B -- Manages --> F
```

## Component Details

### Frontend (Next.js)

*   Provides the user interface for managing meetings, displaying transcriptions, and configuring the application.
*   Communicates with the Rust core through Tauri's command system.

### Backend (Rust Core)

*   **Tauri Core:** The heart of the application, responsible for managing the window, handling events, and exposing the Rust core to the frontend.
*   **Audio Engine:** Captures audio from the microphone and system, processes it, and prepares it for transcription. On macOS, it removes the speaker playback (echo) from the microphone before it mixes the two sources.
*   **Transcription Engine:** Uses local speech-to-text models (Whisper or Parakeet) to transcribe the captured audio. It can be accelerated with a GPU.
*   **Database:** A local SQLite database that stores meeting metadata, transcripts, and summaries.
*   **Summary Engine:** Generates meeting summaries using various Large Language Models (LLMs), including local models via Ollama.

## Frontend and Native Communication

The supported application uses Tauri commands and events, not a separate FastAPI service. The old Python/FastAPI backend has been removed.

- Frontend code calls Rust commands with `invoke` from `@tauri-apps/api/core`. Command registration lives in [lib.rs](../frontend/src-tauri/src/lib.rs); implementations delegate to the relevant Rust service.
- Rust emits events through Tauri, and frontend listeners update React state. Check the current command arguments and event payloads before changing either side of the interface.
- [SidebarProvider.tsx](../frontend/src/components/Sidebar/SidebarProvider.tsx) manages meeting navigation and summary polling, and uses the recording-state context. Preserve the existing state ownership rather than introducing a second source of truth.

## Audio Pipeline

[pipeline.rs](../frontend/src-tauri/src/audio/pipeline.rs) receives asynchronous microphone and system-audio chunks, converts input to mono, resamples when necessary, and buffers samples for mixing.

The mixed audio has two consumers with different requirements:

- **Recording:** mixed audio is sent to [recording_saver.rs](../frontend/src-tauri/src/audio/recording_saver.rs), which uses incremental saving and tracks recording metadata and transcript segments.
- **Transcription:** [vad.rs](../frontend/src-tauri/src/audio/vad.rs) selects speech segments and resamples them for the transcription workers. The mix decides where a segment starts and ends. The clip sent is the mic alone for the user's segments (short replies from the other side go as clips of their own), the mix for the other side's, and each channel when both talk. Silence filtering must not remove audio from the recording output.

The input-processing target is 48 kHz; VAD-selected transcription segments are sent at 16 kHz. Timing and buffering settings belong to the implementation, so inspect the current code rather than assuming a fixed mixing-window duration. During shutdown, the pipeline drains its channel and flushes remaining speech before completing.

On Linux, [pulse_linux.rs](../frontend/src-tauri/src/audio/capture/pulse_linux.rs) captures microphone and system audio through the PulseAudio protocol, including on PipeWire. It dispatches pending mainloop events in bounded nonblocking bursts, sleeping only when idle, so capture can keep up without starving sample delivery or stop checks.

For audio changes, start in the relevant subsystem:

- Device discovery and platform configuration: [devices/](../frontend/src-tauri/src/audio/devices/).
- Stream capture and platform integration: [capture/](../frontend/src-tauri/src/audio/capture/) and [stream.rs](../frontend/src-tauri/src/audio/stream.rs).
- Recording lifecycle: [recording_manager.rs](../frontend/src-tauri/src/audio/recording_manager.rs) and [recording_commands.rs](../frontend/src-tauri/src/audio/recording_commands.rs).
- Mixing and speech segmentation: [pipeline.rs](../frontend/src-tauri/src/audio/pipeline.rs) and [vad.rs](../frontend/src-tauri/src/audio/vad.rs).
- Provider dispatch and transcript emission: [transcription/](../frontend/src-tauri/src/audio/transcription/).

## Transcription and Model Management

Local speech recognition is implemented through the Whisper and Parakeet providers under [audio/transcription/](../frontend/src-tauri/src/audio/transcription/). Whisper model discovery, downloads, loading, and cached context are managed by [whisper_engine.rs](../frontend/src-tauri/src/whisper_engine/whisper_engine.rs).

Model directories and acceleration behavior depend on application configuration and the compiled backend. Use the current initialization and loading code as the source of truth rather than hardcoding storage paths or assuming runtime GPU fallback. See the [build instructions](BUILDING.md) and [GPU acceleration guide](GPU_ACCELERATION.md) for platform setup.

## Speakers

Live diarization runs beside transcription ([diarization/](../frontend/src-tauri/src/diarization/)). The microphone side is always "Me". On the system side, [session.rs](../frontend/src-tauri/src/diarization/session.rs) embeds each speech segment (CAM++) and clusters the embeddings into `Speaker N` labels.

[voiceprints.rs](../frontend/src-tauri/src/diarization/voiceprints.rs) owns the per-meeting speaker files in the recording folder:

| File | Written | Holds |
| --- | --- | --- |
| `speakers-live.json` | every 30 s while recording, when the voices changed | the voices so far, so a crash does not lose them; removed on a clean stop |
| `speakers.json` | at stop | one voiceprint per label, plus any name guessed for it |
| `speaker-folds.json` | at stop | labels with a single line, folded into their closest voice (or unlabelled), and labels that turned out to be the same voice as a larger one |
| `own-voice.json` | at stop | call-side labels that are really the user's own voice coming back through the call |

Saving the transcript applies the folds and the own-voice list. Names the user gives in the speaker dialog are stored on the lines (`speaker_name`) and become voice samples, so a later meeting can guess the same name when that voice returns (`speaker-guesses` event). A guess is never written to `speaker_name` until the user confirms it.

## Transcript Files

While recording, each transcript line is appended to `transcripts.jsonl` in the recording folder (a line whose text changes is appended again with the same `sequence_id`). `transcripts.json` is written once, at stop, before the audio is finalized, and the journal is then removed. If stop fails, the lines are still saved through `save_transcripts`.

## After a Meeting Is Saved

When the transcript provider is Parakeet, saving a meeting starts the stop pass ([stop_pass.rs](../frontend/src-tauri/src/audio/stop_pass.rs)) in the background. It decodes the whole recording (Symphonia, placing packets by timestamp so the timeline matches the live clock across checkpoint seams; ffmpeg was tried and drifts there), cuts it into chunks of about 25 s at silences, transcribes them with the full-precision Parakeet model when it is downloaded (int8 otherwise), and moves each word onto the live line that covers it. Lines keep their speaker and name. The first live text is kept in `live_text` / `live_words`, so "Restore live text" can put it back.

- The pass holds the retranscription guard, so it never runs alongside a retranscription, a restore or another pass, and it gives up if a recording starts.
- "Improve" on a meeting page runs the same pass on demand (`api_improve_transcript`) for a meeting the automatic pass never reached. Both, and Enhance, refuse while the recording has missing audio (parts left on a lost drive) that the user has not added or dismissed. Adding puts in every part that can be read. Dismissing deletes nothing and allows both again, but lines partly in the silence keep their text, and Enhance also keeps lines that overlap those. A notice dismissed while the folder was not connected comes back once it is there again. Once all audio is added, the message says to use Improve.
- `api_stop_pass_meeting` reports which meeting the pass is on, and `stop-pass-finished` fires when it ends; `meeting-transcript-refined` fires when lines changed, and the meeting page refreshes them in place.

## Crash Recovery

[incremental_saver.rs](../frontend/src-tauri/src/audio/incremental_saver.rs) writes the recording in checkpoints while it runs. On the next start the frontend offers to recover an interrupted meeting; `recover_audio_from_checkpoints` joins the checkpoints into the recording and, before that, finishes `speakers-live.json` into the same speaker files a clean stop writes, so the recovered meeting gets the same folds.

- It rebuilds `transcripts.json` from `transcripts.jsonl` (last line per `sequence_id`, a truncated last line skipped, folds and own voice applied).
- It marks `metadata.json` completed, with the recovered length when checkpoints were joined.
- Both are skipped for the folder of the meeting being recorded right now.

## Updates

[updateService.ts](../frontend/src/services/updateService.ts) checks the release's `update.json` at launch and every 6 hours, and downloads a new version in the background. [UpdateCheckProvider.tsx](../frontend/src/components/UpdateCheckProvider.tsx) decides what the user sees:

- A toast offers the update, and the sidebar keeps an entry for it. The toast is held while a recording runs or saves. If the window is hidden, a system notification is also shown, once per version.
- "Later" snoozes the version and "Skip this version" skips it (both kept in localStorage). A release marked `urgent` ignores both, has no Skip button, and opens the dialog, after the recording if one is running.
- Install restarts the app, so it is refused unless the recording status is idle, completed or error, and `is_recording` is checked again right before installing.

Toasts show bottom-right, raised 128 px so they never cover the recording controls.

## Threading on Windows

On Windows the Tauri `AppHandle` holds a non-atomic `Rc` from tao. A command the frontend polls often (`is_recording`, `get_recording_state`) is a plain `fn`, so it runs on the main thread, not an `async fn` that drops its webview handle on a tokio worker. Audio device enumeration is serialized behind one lock, since parallel WASAPI enumeration was the other suspect in a heap-corruption crash during long recordings.
