use crate::client::{read_local_frame, write_local_frame};
use crate::platform::{LocalListener, private_create_new, private_directory};
use crate::protocol::{Command, MAX_VOICE_HOLDS, Request, Response};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{self, File};
#[cfg(test)]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use voice_core::{
    AudioConfig, AudioShared, DesktopShared, DspSettings, FORMAT_VERSION, RecordingSource,
    SAMPLE_RATE, SampleQueue, VirtualMicrophoneStatus,
};
use voice_library::{
    ClipAudio, Library, MAX_PLAYING_CLIPS, Mixer, Preset, ReplayBuffer, SoundPlaybackState,
};

#[derive(Debug, Clone)]
pub struct Paths {
    pub data: PathBuf,
    pub socket: PathBuf,
}
impl Paths {
    /// Use the same private data directory for offline tools and the running service.
    pub fn prepare_data(&self) -> Result<()> {
        private_directory(&self.data)
    }

    pub fn discover() -> Result<Self> {
        crate::platform::discover_paths()
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Session {
    version: u32,
    config: AudioConfig,
    audio_enabled: bool,
    settings: DspSettings,
    selected_preset: Option<String>,
    bypass: bool,
    muted: bool,
    monitor_gain: f32,
    soundboard_gain: f32,
}
impl Default for Session {
    fn default() -> Self {
        Self {
            version: FORMAT_VERSION,
            config: AudioConfig::default(),
            audio_enabled: false,
            settings: DspSettings::default(),
            selected_preset: None,
            bypass: false,
            muted: false,
            monitor_gain: 0.5,
            soundboard_gain: 1.0,
        }
    }
}
impl Session {
    fn validate(&self) -> Result<()> {
        if self.version != FORMAT_VERSION {
            bail!("unsupported session format version {}", self.version);
        }
        self.config.validate().map_err(anyhow::Error::msg)?;
        self.settings.validate().map_err(anyhow::Error::msg)?;
        validate_gain(self.monitor_gain)?;
        validate_gain(self.soundboard_gain)?;
        Ok(())
    }
}
fn validate_gain(gain: f32) -> Result<()> {
    if !gain.is_finite() || !(0.0..=2.0).contains(&gain) {
        bail!("volume must be finite and between 0 and 2");
    }
    Ok(())
}

fn stable_audio_preferences(config: &AudioConfig, resolved: &AudioConfig) -> AudioConfig {
    let mut saved = config.clone();
    if saved.input_device.is_some() {
        saved.input_device = resolved.input_device.clone();
    }
    if saved.output_device.is_some() {
        saved.output_device = resolved.output_device.clone();
    }
    // Virtual endpoint IDs are explicit and must never become an automatic route.
    // Preserve the requested ID even if a backend accidentally reports another one.
    saved.virtual_output_device = config.virtual_output_device.clone();
    saved
}

enum WorkerCommand {
    Playback(PlaybackCommand),
    /// Sent only after the previous backend has stopped producing recorded samples.
    /// The worker is the sole recording queue consumer and acknowledges the reset.
    Reset {
        clear_replay: bool,
        reply: mpsc::Sender<Result<()>>,
    },
    ResetDesktop {
        clear_replay: bool,
        reply: mpsc::Sender<Result<()>>,
    },
    Record {
        path: PathBuf,
        source: RecordingSource,
        reply: mpsc::Sender<Result<()>>,
    },
    Finish {
        reply: mpsc::Sender<Result<Value>>,
    },
    Replay {
        path: PathBuf,
        source: RecordingSource,
        seconds: u32,
        reply: mpsc::Sender<Result<Value>>,
    },
    #[cfg(test)]
    BlockCapture {
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
        blocked: Arc<AtomicBool>,
    },
}
struct Worker {
    tx: mpsc::SyncSender<WorkerCommand>,
    playback: Option<PlaybackProducer>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    playing: Arc<AtomicUsize>,
    sound_playback: PlaybackStates,
    recording: Arc<AtomicBool>,
    recording_source: Arc<AtomicUsize>,
    replay_samples: [Arc<AtomicUsize>; 2],
    error: Arc<std::sync::Mutex<Option<String>>>,
}
type RecordingWriter = hound::WavWriter<std::io::BufWriter<File>>;
const RECORDING_PCM_BITS: u16 = 16;
// Hound writes a 44-byte PCM header for up to two channels at 16 bits.
// The 32-bit RIFF size excludes the first eight bytes of that header.
const MAX_WAV_DATA_BYTES: u64 = u32::MAX as u64 - 36;

fn new_recording(path: &Path, channels: u16) -> Result<RecordingWriter> {
    let file = private_create_new(path).with_context(|| {
        format!(
            "cannot create {} (existing files are never overwritten)",
            path.display()
        )
    })?;
    Ok(hound::WavWriter::new(
        std::io::BufWriter::new(file),
        hound::WavSpec {
            channels,
            sample_rate: SAMPLE_RATE,
            bits_per_sample: RECORDING_PCM_BITS,
            sample_format: hound::SampleFormat::Int,
        },
    )?)
}
fn write_samples(writer: &mut RecordingWriter, samples: &[f32]) -> Result<()> {
    for &s in samples {
        let s = if s.is_finite() { s.clamp(-1., 1.) } else { 0. };
        writer.write_sample((s * 32767.) as i16)?;
    }
    Ok(())
}
fn save_audio(path: &Path, samples: &[f32], channels: u16) -> Result<Value> {
    let mut writer = new_recording(path, channels)?;
    write_samples(&mut writer, samples)?;
    writer.finalize()?;
    Ok(
        json!({"path":path,"channels":channels,"frames":samples.len()/channels as usize,"seconds":samples.len() as f64/channels as f64/SAMPLE_RATE as f64}),
    )
}

struct CaptureState {
    source: RecordingSource,
    replay: ReplayBuffer,
    replay_samples: Arc<AtomicUsize>,
    recording_source: Arc<AtomicUsize>,
    writer: Option<RecordingWriter>,
    frame_count: u64,
    recording: Arc<AtomicBool>,
    error: Arc<std::sync::Mutex<Option<String>>>,
}
impl CaptureState {
    fn new(
        source: RecordingSource,
        recording: Arc<AtomicBool>,
        recording_source: Arc<AtomicUsize>,
        replay_samples: Arc<AtomicUsize>,
        error: Arc<std::sync::Mutex<Option<String>>>,
    ) -> Self {
        Self {
            source,
            replay: ReplayBuffer::with_channels(30, source.channels()),
            replay_samples,
            recording_source,
            writer: None,
            frame_count: 0,
            recording,
            error,
        }
    }
    fn remember_error(&self, error: &anyhow::Error) {
        if let Ok(mut current) = self.error.lock() {
            *current = Some(format!("{error:#}"));
        }
    }
    fn wav_frame_limit(&self) -> u64 {
        MAX_WAV_DATA_BYTES / (u64::from(RECORDING_PCM_BITS / 8) * u64::from(self.source.channels()))
    }
    fn drain(&mut self, queue: &SampleQueue) {
        let mut recorded = [0.0_f32; 4096];
        let channels = usize::from(self.source.channels());
        let frame_limit = self.wav_frame_limit();
        // Bound each drain to the samples present at entry. A slow disk must not
        // prevent the worker from servicing Stop/Finish while capture continues.
        let mut remaining = queue.len();
        while remaining > 0 {
            let limit = remaining.min(recorded.len());
            let count = queue.pop(&mut recorded[..limit]);
            if count == 0 {
                break;
            }
            remaining -= count;
            self.replay.push(&recorded[..count]);
            self.replay_samples
                .store(self.replay.len(), Ordering::Relaxed);
            if let Some(writer) = self.writer.as_mut() {
                let frames = (count / channels).min((frame_limit - self.frame_count) as usize);
                match write_samples(writer, &recorded[..frames * channels]) {
                    Ok(()) => {
                        self.frame_count += frames as u64;
                        if self.frame_count == frame_limit && self.finish(true).is_ok() {
                            self.remember_error(&anyhow!(
                                "WAV size limit reached. The recording was finalized."
                            ));
                        }
                    }
                    Err(error) => {
                        self.remember_error(&error);
                        if let Some(writer) = self.writer.take() {
                            let _ = writer.finalize();
                        }
                        self.recording.store(false, Ordering::Release);
                        self.recording_source.store(0, Ordering::Release);
                    }
                }
            }
        }
    }
    fn record(&mut self, path: &Path) -> Result<()> {
        if self.recording.load(Ordering::Acquire) {
            bail!("a recording is already in progress; finish it before changing source");
        }
        self.writer = Some(new_recording(path, self.source.channels())?);
        self.frame_count = 0;
        if let Ok(mut error) = self.error.lock() {
            *error = None;
        }
        self.recording_source
            .store(source_index(self.source) + 1, Ordering::Release);
        self.recording.store(true, Ordering::Release);
        Ok(())
    }
    fn finish(&mut self, required: bool) -> Result<Value> {
        let Some(writer) = self.writer.take() else {
            if required {
                bail!("no recording in progress");
            }
            return Ok(json!({"finished":false}));
        };
        self.recording.store(false, Ordering::Release);
        self.recording_source.store(0, Ordering::Release);
        if let Err(error) = writer.finalize().map_err(anyhow::Error::from) {
            self.remember_error(&error);
            return Err(error).context("finalize recording WAV");
        }
        Ok(
            json!({"finished":true,"source":self.source,"channels":self.source.channels(),"frames":self.frame_count,"seconds":self.frame_count as f64/SAMPLE_RATE as f64}),
        )
    }
}
fn source_index(source: RecordingSource) -> usize {
    match source {
        RecordingSource::ProcessedVoice => 0,
        RecordingSource::Desktop => 1,
    }
}

const MIX_BLOCK_FRAMES: usize = 480;

fn playback_queue_target(render_callback_frames: u64) -> usize {
    // WASAPI can deliver a batch larger than its requested buffer quantum. Keep
    // two observed batches (at least 30 ms) prepared so a normal Windows worker
    // wakeup cannot exhaust a 20-ms producer queue. The 100-ms ceiling remains
    // bounded and Stop retains only this prepared tail, never an entire clip.
    (render_callback_frames.min(2400) as usize * 2).clamp(1440, 4800)
}

fn fill_playback_queue(mixer: &mut Mixer, queue: &SampleQueue, target: usize, block: &mut [f32]) {
    let target = target.min(queue.capacity().saturating_sub(block.len()));
    while queue.len() < target {
        let frames = (target - queue.len()).min(block.len());
        mixer.process(&mut block[..frames]);
        queue.push(&block[..frames]);
    }
}

fn publish_playback_activity(shared: &AudioShared, mix: &Mixer, preview: &Mixer) {
    shared
        .soundboard_active
        .store(mix.active_count() > 0, Ordering::Release);
    shared
        .preview_active
        .store(preview.active_count() > 0, Ordering::Release);
}

enum PlaybackCommand {
    Play {
        id: String,
        pcm: Arc<ClipAudio>,
        gain: f32,
        looped: bool,
        overlap: bool,
        preview: bool,
        reply: mpsc::Sender<Result<()>>,
    },
    ToggleSoundPause {
        id: String,
        looped: bool,
        pcm: Option<Arc<ClipAudio>>,
        reply: mpsc::Sender<Result<Option<SoundPlaybackState>>>,
    },
    StopPausableSound {
        id: String,
        reply: mpsc::Sender<Result<()>>,
    },
    BeginSoundHold {
        id: String,
        token: String,
        pcm: Arc<ClipAudio>,
        reply: mpsc::Sender<Result<()>>,
    },
    EndSoundHold {
        token: String,
        reply: mpsc::Sender<Result<bool>>,
    },
    RenewSoundHolds {
        tokens: Vec<String>,
        reply: mpsc::Sender<Result<usize>>,
    },
    StopAll {
        reply: mpsc::Sender<Result<()>>,
    },
    StopClip {
        id: String,
        reply: mpsc::Sender<Result<()>>,
    },
}

/// Worker-owned mixers and the bounded snapshot exposed to control clients.
struct Playback {
    mix: Mixer,
    preview: Mixer,
    playing: Arc<AtomicUsize>,
    states: PlaybackStates,
}
type PlaybackStates = Arc<Mutex<BTreeMap<String, SoundPlaybackState>>>;

impl Playback {
    fn new(playing: Arc<AtomicUsize>, states: PlaybackStates) -> Self {
        Self {
            mix: Mixer::new(),
            preview: Mixer::preview(),
            playing,
            states,
        }
    }
    fn publish(&mut self, shared: &AudioShared) {
        publish_playback_activity(shared, &self.mix, &self.preview);
        self.playing.store(
            self.mix.active_count() + self.preview.active_count(),
            Ordering::Relaxed,
        );
        if self.mix.take_pausable_changed() {
            let states = self
                .mix
                .pausable_states()
                .map(|(id, state)| (id.to_owned(), state))
                .collect();
            *self.states.lock().unwrap_or_else(|e| e.into_inner()) = states;
        }
    }
    fn clear(&mut self, shared: &AudioShared) {
        self.mix.stop_all();
        self.preview.stop_all();
        self.publish(shared);
    }
    fn command(&mut self, shared: &AudioShared, command: PlaybackCommand) {
        match command {
            PlaybackCommand::Play {
                id,
                pcm,
                gain,
                looped,
                overlap,
                preview: is_preview,
                reply,
            } => {
                let result = if shared.metrics.active.load(Ordering::Relaxed) {
                    let target = if is_preview {
                        &mut self.preview
                    } else {
                        &mut self.mix
                    };
                    target.play(&id, pcm, gain, looped, overlap)
                } else {
                    Err(anyhow!("start audio before playing sounds"))
                };
                self.publish(shared);
                let _ = reply.send(result);
            }
            PlaybackCommand::ToggleSoundPause {
                id,
                looped,
                pcm,
                reply,
            } => {
                let result = if shared.metrics.active.load(Ordering::Relaxed) {
                    self.mix.toggle_pausable(&id, looped, pcm)
                } else {
                    Err(anyhow!("start audio before playing sounds"))
                };
                self.publish(shared);
                let _ = reply.send(result);
            }
            PlaybackCommand::StopPausableSound { id, reply } => {
                self.mix.stop_pausable(&id);
                self.publish(shared);
                let _ = reply.send(Ok(()));
            }
            PlaybackCommand::BeginSoundHold {
                id,
                token,
                pcm,
                reply,
            } => {
                let now = Instant::now();
                self.mix.expire_held(now);
                let result = if shared.metrics.active.load(Ordering::Relaxed) {
                    self.mix.play_held(&id, &token, pcm, now + HOLD_TIMEOUT)
                } else {
                    Err(anyhow!("start audio before playing sounds"))
                };
                self.publish(shared);
                let _ = reply.send(result);
            }
            PlaybackCommand::EndSoundHold { token, reply } => {
                let released = self.mix.stop_held(&token);
                self.publish(shared);
                let _ = reply.send(Ok(released));
            }
            PlaybackCommand::RenewSoundHolds { tokens, reply } => {
                let now = Instant::now();
                self.mix.expire_held(now);
                let renewed = self.mix.renew_held(&tokens, now + HOLD_TIMEOUT);
                self.publish(shared);
                let _ = reply.send(Ok(renewed));
            }
            PlaybackCommand::StopAll { reply } => {
                self.mix.stop_all();
                self.preview.stop_all();
                self.publish(shared);
                let _ = reply.send(Ok(()));
            }
            PlaybackCommand::StopClip { id, reply } => {
                self.mix.stop(&id);
                self.preview.stop(&id);
                self.publish(shared);
                // Mixed PCM already queued can contain other sounds:
                // retain that bounded prepared tail rather than interrupt
                // unrelated clips or add a second queue consumer.
                let _ = reply.send(Ok(()));
            }
        }
    }
    fn refill(&mut self, shared: &AudioShared, target: usize, block: &mut [f32; MIX_BLOCK_FRAMES]) {
        if !shared.metrics.active.load(Ordering::Relaxed) {
            self.clear(shared);
            return;
        }
        self.mix.expire_held(Instant::now());
        let mut mute_mask = [false; MIX_BLOCK_FRAMES];
        while shared.soundboard.len() < target {
            let frames = (target - shared.soundboard.len()).min(block.len());
            let mute_frames = self.mix.process(&mut block[..frames]);
            mute_mask[..mute_frames].fill(true);
            mute_mask[mute_frames..frames].fill(false);
            shared
                .soundboard
                .push_with_mute(&block[..frames], &mute_mask[..frames]);
        }
        fill_playback_queue(&mut self.preview, &shared.preview, target, block);
        self.publish(shared);
    }
}

/// Windows playback never waits for replay updates, recording writes or finalization.
/// This thread alone owns both mixers and produces their prepared SPSC queues.
struct PlaybackProducer {
    tx: mpsc::SyncSender<PlaybackCommand>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}
impl PlaybackProducer {
    fn spawn(shared: Arc<AudioShared>, playing: Arc<AtomicUsize>, states: PlaybackStates) -> Self {
        let (tx, rx) = mpsc::sync_channel(32);
        let stop = Arc::new(AtomicBool::new(false));
        let done = stop.clone();
        let join = thread::spawn(move || {
            let mut playback = Playback::new(playing, states);
            let mut mixed = [0_f32; MIX_BLOCK_FRAMES];
            while !done.load(Ordering::Acquire) {
                // New control traffic cannot postpone a refill indefinitely.
                for _ in 0..32 {
                    let Ok(command) = rx.try_recv() else {
                        break;
                    };
                    playback.command(&shared, command);
                }
                let target = playback_queue_target(
                    shared
                        .metrics
                        .render_callback_frames_max
                        .load(Ordering::Relaxed),
                );
                playback.refill(&shared, target, &mut mixed);
                thread::sleep(Duration::from_millis(5));
            }
            playback.clear(&shared);
        });
        Self {
            tx,
            stop,
            join: Some(join),
        }
    }
    fn send(&self, command: PlaybackCommand) -> Result<()> {
        self.tx
            .try_send(command)
            .map_err(|e| anyhow!("playback producer busy or disconnected: {e}"))
    }
    fn stop_all(&self) -> Result<()> {
        let (reply, acknowledgement) = mpsc::channel();
        self.send(PlaybackCommand::StopAll { reply })?;
        acknowledgement
            .recv_timeout(Duration::from_secs(3))
            .context("playback producer stop acknowledgement timed out")?
    }
}
impl Drop for PlaybackProducer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

#[cfg(test)]
struct CaptureStallGuard {
    release: mpsc::Sender<()>,
    blocked: Arc<AtomicBool>,
}
#[cfg(test)]
impl Drop for CaptureStallGuard {
    fn drop(&mut self) {
        let _ = self.release.send(());
    }
}

impl Worker {
    fn spawn(shared: Arc<AudioShared>, desktop: Arc<DesktopShared>) -> Self {
        Self::spawn_with_playback_thread(shared, desktop, cfg!(windows))
    }
    fn spawn_with_playback_thread(
        shared: Arc<AudioShared>,
        desktop: Arc<DesktopShared>,
        separate_playback: bool,
    ) -> Self {
        let (tx, rx) = mpsc::sync_channel(32);
        let stop = Arc::new(AtomicBool::new(false));
        let playing = Arc::new(AtomicUsize::new(0));
        let recording = Arc::new(AtomicBool::new(false));
        let error = Arc::new(std::sync::Mutex::new(None));
        let recording_source = Arc::new(AtomicUsize::new(0));
        let replay_samples = [Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0))];
        let source_state = recording_source.clone();
        let replay_lengths = replay_samples.clone();
        let (done, voices, rec, err) = (
            stop.clone(),
            playing.clone(),
            recording.clone(),
            error.clone(),
        );
        let sound_playback = PlaybackStates::default();
        let states = sound_playback.clone();
        let playback = separate_playback
            .then(|| PlaybackProducer::spawn(shared.clone(), playing.clone(), states.clone()));
        let join = thread::spawn(move || {
            let mut mixers = (!separate_playback).then(|| Playback::new(voices, states));
            let mut captures = [
                CaptureState::new(
                    RecordingSource::ProcessedVoice,
                    rec.clone(),
                    source_state.clone(),
                    replay_lengths[0].clone(),
                    err.clone(),
                ),
                CaptureState::new(
                    RecordingSource::Desktop,
                    rec,
                    source_state,
                    replay_lengths[1].clone(),
                    err,
                ),
            ];
            let mut mixed = [0_f32; MIX_BLOCK_FRAMES];
            while !done.load(Ordering::Acquire) {
                while let Ok(command) = rx.try_recv() {
                    // Drain before command boundaries so Finish/Replay include queued tails,
                    // while Record does not capture audio queued before its start request.
                    captures[0].drain(&shared.recording);
                    captures[1].drain(&desktop.samples);
                    match command {
                        WorkerCommand::Playback(command) => {
                            mixers
                                .as_mut()
                                .expect("Windows playback has its own producer")
                                .command(&shared, command);
                        }
                        WorkerCommand::Reset {
                            clear_replay,
                            reply,
                        } => {
                            if let Some(mixers) = &mut mixers {
                                mixers.clear(&shared);
                            }
                            let capture = &mut captures[0];
                            let result = capture.finish(false).map(|_| ());
                            if clear_replay {
                                capture.replay.clear();
                                capture.replay_samples.store(0, Ordering::Relaxed);
                                // Only this worker consumes/discards the callback's recording queue.
                                // The backend must already be stopped before requesting Reset.
                                shared.recording.discard();
                            }
                            let _ = reply.send(result);
                        }
                        WorkerCommand::ResetDesktop {
                            clear_replay,
                            reply,
                        } => {
                            let capture = &mut captures[1];
                            let result = capture.finish(false).map(|_| ());
                            if clear_replay {
                                capture.replay.clear();
                                capture.replay_samples.store(0, Ordering::Relaxed);
                                desktop.samples.discard();
                            }
                            let _ = reply.send(result);
                        }
                        WorkerCommand::Record {
                            path,
                            source,
                            reply,
                        } => {
                            let _ = reply.send(captures[source_index(source)].record(&path));
                        }
                        WorkerCommand::Finish { reply } => {
                            let index =
                                captures.iter().position(|capture| capture.writer.is_some());
                            let result = match index {
                                Some(index) => captures[index].finish(true),
                                None => Err(anyhow!("no recording in progress")),
                            };
                            let _ = reply.send(result);
                        }
                        WorkerCommand::Replay {
                            path,
                            source,
                            seconds,
                            reply,
                        } => {
                            let capture = &captures[source_index(source)];
                            let channels = source.channels();
                            let samples = capture.replay.snapshot();
                            let start = samples.len().saturating_sub(
                                seconds as usize * SAMPLE_RATE as usize * channels as usize,
                            );
                            let result = if samples.is_empty() {
                                Err(anyhow!(
                                    "replay is empty; start the selected capture source first"
                                ))
                            } else {
                                save_audio(&path, &samples[start..], channels)
                            };
                            let _ = reply.send(result);
                        }
                        #[cfg(test)]
                        WorkerCommand::BlockCapture {
                            entered,
                            release,
                            blocked,
                        } => {
                            blocked.store(true, Ordering::Release);
                            let _ = entered.send(());
                            // The guard releases even during unwinding; a timeout also
                            // bounds a broken fixture independently of worker Drop.
                            let _ = release.recv_timeout(Duration::from_secs(3));
                            blocked.store(false, Ordering::Release);
                        }
                    }
                }
                // Linux keeps its original combined worker and 20-ms fill algorithm.
                // Windows queues/activity belong exclusively to PlaybackProducer.
                if let Some(mixers) = &mut mixers {
                    mixers.refill(&shared, 960, &mut mixed);
                }
                captures[0].drain(&shared.recording);
                captures[1].drain(&desktop.samples);
                thread::sleep(Duration::from_millis(5));
            }
            captures[0].drain(&shared.recording);
            captures[1].drain(&desktop.samples);
            for capture in &mut captures {
                let _ = capture.finish(false);
            }
            if let Some(mixers) = &mut mixers {
                mixers.clear(&shared);
            }
        });
        Self {
            tx,
            playback,
            stop,
            join: Some(join),
            playing,
            sound_playback,
            recording,
            recording_source,
            replay_samples,
            error,
        }
    }
    fn send(&self, command: WorkerCommand) -> Result<()> {
        if let Some(playback) = &self.playback {
            match command {
                WorkerCommand::Playback(command) => return playback.send(command),
                WorkerCommand::Reset {
                    clear_replay,
                    reply,
                } => {
                    // Backend stop precedes Reset. Establish the playback barrier
                    // before capture drain/finalization can block on its own I/O.
                    playback.stop_all()?;
                    return self.enqueue_capture(WorkerCommand::Reset {
                        clear_replay,
                        reply,
                    });
                }
                command => return self.enqueue_capture(command),
            }
        }
        self.enqueue_capture(command)
    }
    fn send_playback(&self, command: PlaybackCommand) -> Result<()> {
        self.send(WorkerCommand::Playback(command))
    }
    fn request<T>(
        &self,
        make_command: impl FnOnce(mpsc::Sender<Result<T>>) -> PlaybackCommand,
    ) -> Result<T> {
        let (reply, response) = mpsc::channel();
        self.send_playback(make_command(reply))?;
        response
            .recv_timeout(Duration::from_secs(3))
            .context("sound worker acknowledgement timed out")?
    }
    fn enqueue_capture(&self, command: WorkerCommand) -> Result<()> {
        self.tx
            .try_send(command)
            .map_err(|e| anyhow!("audio worker busy or disconnected: {e}"))
    }
    #[cfg(test)]
    fn stall_capture(&self) -> Result<CaptureStallGuard> {
        let (entered, acknowledgement) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let blocked = Arc::new(AtomicBool::new(false));
        let guard = CaptureStallGuard {
            release,
            blocked: blocked.clone(),
        };
        self.enqueue_capture(WorkerCommand::BlockCapture {
            entered,
            release: wait,
            blocked,
        })?;
        acknowledgement
            .recv_timeout(Duration::from_secs(1))
            .context("capture stall fixture did not enter")?;
        Ok(guard)
    }
    fn stop_clip(&self, id: String) -> Result<()> {
        let (reply, acknowledgement) = mpsc::channel();
        self.send_playback(PlaybackCommand::StopClip { id, reply })?;
        acknowledgement
            .recv_timeout(Duration::from_secs(3))
            .context("audio worker clip-stop acknowledgement timed out")?
    }
    fn reset_desktop(&self, clear_replay: bool) -> Result<()> {
        let (reply, acknowledgement) = mpsc::channel();
        self.send(WorkerCommand::ResetDesktop {
            clear_replay,
            reply,
        })?;
        acknowledgement
            .recv_timeout(Duration::from_secs(3))
            .context("desktop worker reset acknowledgement timed out")?
    }
    fn replay_seconds(&self, source: RecordingSource) -> f64 {
        self.replay_samples[source_index(source)].load(Ordering::Relaxed) as f64
            / source.channels() as f64
            / SAMPLE_RATE as f64
    }
    fn reset(&self, clear_replay: bool) -> Result<()> {
        let (reply, acknowledgement) = mpsc::channel();
        self.send(WorkerCommand::Reset {
            clear_replay,
            reply,
        })?;
        acknowledgement
            .recv_timeout(Duration::from_secs(3))
            .context("audio worker reset acknowledgement timed out")?
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        // Stop playback first; it never waits behind capture disk I/O.
        drop(self.playback.take());
        self.stop.store(true, Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

const HOLD_TIMEOUT: Duration = Duration::from_secs(5);

struct VoiceHold {
    token: String,
    preset_id: String,
    settings: DspSettings,
    expires: Instant,
}

fn validate_hold_token(token: &str) -> Result<()> {
    ensure!(
        (1..=64).contains(&token.len())
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
        "invalid hold token"
    );
    Ok(())
}

struct Engine {
    paths: Paths,
    library: Library,
    playing_pcm: BTreeMap<String, Weak<ClipAudio>>,
    voice_holds: Vec<VoiceHold>,
    preset_image_revision: u64,
    preset_revision: u64,
    session: Session,
    shared: Arc<AudioShared>,
    worker: Worker,
    audio: Option<crate::audio::AudioHandle>,
    desktop_shared: Arc<DesktopShared>,
    desktop: Option<crate::audio::DesktopCaptureHandle>,
    desktop_target: Option<String>,
    desktop_error: Option<String>,
    resolved_config: Option<AudioConfig>,
    next_audio_retry: Instant,
    retry_delay: Duration,
    next_device_check: Instant,
    last_audio_error: Option<String>,
    virtual_microphone: VirtualMicrophoneStatus,
    next_virtual_probe: Instant,
}
impl Engine {
    fn new(paths: Paths) -> Result<Self> {
        private_directory(&paths.data)?;
        let path = paths.data.join("session.json");
        let session: Session = if path.exists() {
            serde_json::from_slice(&fs::read(&path)?)
                .context("invalid saved session; preserve session.json and repair its contents")?
        } else {
            Session::default()
        };
        session.validate()?;
        let shared = Arc::new(AudioShared::default());
        shared.dsp.store(session.settings);
        shared.bypass.store(session.bypass, Ordering::Relaxed);
        shared.muted.store(session.muted, Ordering::Relaxed);
        shared
            .monitor_gain
            .store(session.monitor_gain.to_bits(), Ordering::Relaxed);
        shared
            .soundboard_gain
            .store(session.soundboard_gain.to_bits(), Ordering::Relaxed);
        let library = Library::open(&paths.data.join("library"))?;
        let desktop_shared = Arc::new(DesktopShared::default());
        let worker = Worker::spawn(shared.clone(), desktop_shared.clone());
        Ok(Self {
            paths,
            library,
            playing_pcm: BTreeMap::new(),
            voice_holds: Vec::new(),
            preset_image_revision: 0,
            preset_revision: 0,
            session,
            shared,
            worker,
            audio: None,
            desktop_shared,
            desktop: None,
            desktop_target: None,
            desktop_error: None,
            resolved_config: None,
            next_audio_retry: Instant::now(),
            retry_delay: Duration::from_secs(2),
            next_device_check: Instant::now(),
            last_audio_error: None,
            virtual_microphone: VirtualMicrophoneStatus::default(),
            next_virtual_probe: Instant::now(),
        })
    }
    fn commit_session(&mut self, candidate: Session) -> Result<()> {
        // Keep both the live controls and the in-memory session unchanged until
        // the complete candidate has been validated and atomically persisted.
        candidate.validate()?;
        let path = self.paths.data.join("session.json");
        let mut bytes = serde_json::to_vec_pretty(&candidate)?;
        bytes.push(b'\n');
        persist_private_file(&path, &bytes)?;
        self.session = candidate;
        Ok(())
    }
    fn effective_settings(&self) -> &DspSettings {
        self.voice_holds
            .last()
            .map_or(&self.session.settings, |hold| &hold.settings)
    }
    fn playback_pcm(&mut self, id: &str) -> Result<Arc<ClipAudio>> {
        if let Some(pcm) = self.playing_pcm.get(id).and_then(Weak::upgrade) {
            return Ok(pcm);
        }
        self.playing_pcm.retain(|_, audio| audio.strong_count() > 0);
        // At most 16 live voices on each bus plus one candidate. Always index
        // the candidate in case a full mixer frees a slot while decoding.
        ensure!(
            self.playing_pcm.len() <= MAX_PLAYING_CLIPS * 2,
            "too many pending sound clips"
        );
        let pcm = self.library.load_clip(id)?;
        self.playing_pcm.insert(id.to_owned(), Arc::downgrade(&pcm));
        Ok(pcm)
    }
    fn selected_preset(&self) -> Option<&str> {
        self.voice_holds
            .last()
            .map(|hold| hold.preset_id.as_str())
            .or(self.session.selected_preset.as_deref())
    }
    fn commit_voice(&mut self, id: Option<String>, settings: DspSettings) -> Result<()> {
        let mut candidate = self.session.clone();
        candidate.settings = settings;
        candidate.selected_preset = id;
        self.commit_session(candidate)?;
        self.voice_holds.clear();
        self.shared.dsp.store(settings);
        Ok(())
    }
    fn expire_voice_holds(&mut self, now: Instant) {
        let top_expired = self
            .voice_holds
            .last()
            .is_some_and(|hold| hold.expires <= now);
        self.voice_holds.retain(|hold| hold.expires > now);
        if top_expired {
            self.shared.dsp.store(*self.effective_settings());
        }
    }
    fn begin_voice_hold(&mut self, token: String, id: String) -> Result<()> {
        validate_hold_token(&token)?;
        if let Some(hold) = self.voice_holds.iter_mut().find(|hold| hold.token == token) {
            ensure!(hold.preset_id == id, "voice hold token already in use");
            hold.expires = Instant::now() + HOLD_TIMEOUT;
            return Ok(());
        }
        ensure!(
            self.voice_holds.len() < MAX_VOICE_HOLDS,
            "too many simultaneous voice holds"
        );
        let preset = self.library.preset(&id)?;
        self.voice_holds.push(VoiceHold {
            token,
            preset_id: preset.id,
            settings: preset.settings,
            expires: Instant::now() + HOLD_TIMEOUT,
        });
        self.shared.dsp.store(preset.settings);
        Ok(())
    }
    fn end_voice_hold(&mut self, token: &str) -> Result<bool> {
        validate_hold_token(token)?;
        let Some(index) = self.voice_holds.iter().position(|hold| hold.token == token) else {
            return Ok(false);
        };
        self.voice_holds.remove(index);
        if index == self.voice_holds.len() {
            self.shared.dsp.store(*self.effective_settings());
        }
        Ok(true)
    }
    fn renew_voice_holds(&mut self, tokens: &[String]) -> Result<usize> {
        ensure!(
            tokens.len() <= MAX_VOICE_HOLDS,
            "too many voice hold tokens"
        );
        for token in tokens {
            validate_hold_token(token)?;
        }
        let expires = Instant::now() + HOLD_TIMEOUT;
        let mut renewed = 0;
        for hold in &mut self.voice_holds {
            if tokens.contains(&hold.token) {
                hold.expires = expires;
                renewed += 1;
            }
        }
        Ok(renewed)
    }
    fn apply_controls(&mut self, candidate: Session, monitor: Option<bool>) -> Result<()> {
        self.commit_session(candidate)?;
        self.shared
            .bypass
            .store(self.session.bypass, Ordering::Relaxed);
        self.shared
            .muted
            .store(self.session.muted, Ordering::Relaxed);
        self.shared
            .monitor_gain
            .store(self.session.monitor_gain.to_bits(), Ordering::Relaxed);
        self.shared
            .soundboard_gain
            .store(self.session.soundboard_gain.to_bits(), Ordering::Relaxed);
        if let Some(v) = monitor {
            self.shared.monitor_enabled.store(v, Ordering::Relaxed);
        }
        Ok(())
    }
    fn stop_audio(&mut self, clear_replay: bool) -> Result<()> {
        // Drop joins the producer before the worker drains/finalizes its tail.
        self.audio.take();
        self.resolved_config = None;
        self.shared.metrics.active.store(false, Ordering::Release);
        self.shared
            .metrics
            .virtual_microphone_active
            .store(false, Ordering::Release);
        self.worker.reset(clear_replay)
    }
    fn virtual_microphone_status(&mut self) -> VirtualMicrophoneStatus {
        let now = Instant::now();
        if now >= self.next_virtual_probe {
            self.virtual_microphone = crate::audio::virtual_microphone_status_for(
                self.session.config.virtual_output_device.as_deref(),
            )
            .unwrap_or_else(|error| VirtualMicrophoneStatus {
                diagnostic: Some(format!("Virtual microphone discovery failed: {error:#}")),
                ..Default::default()
            });
            self.next_virtual_probe = now + Duration::from_secs(2);
        }
        let mut status = self.virtual_microphone.clone();
        status.active = status.available
            && self.shared.metrics.active.load(Ordering::Acquire)
            && (crate::audio::VIRTUAL_MICROPHONE
                || (status.render_device.as_deref().is_some()
                    && self
                        .resolved_config
                        .as_ref()
                        .and_then(|config| config.virtual_output_device.as_deref())
                        == status.render_device.as_deref()
                    && self
                        .shared
                        .metrics
                        .virtual_microphone_active
                        .load(Ordering::Acquire)));
        status
    }
    fn stop_desktop(&mut self, clear_replay: bool) -> Result<()> {
        self.desktop.take();
        self.desktop_shared.active.store(false, Ordering::Release);
        self.worker.reset_desktop(clear_replay)
    }
    fn check_audio_health(&mut self) {
        self.expire_voice_holds(Instant::now());
        if self.desktop.is_some() && !self.desktop_shared.active.load(Ordering::Acquire) {
            let result = self.stop_desktop(false);
            self.desktop_error = Some(match result {
                Ok(()) => "Captura do desktop desconectada. Selecione a saída e inicie novamente."
                    .to_owned(),
                Err(error) => {
                    format!("Captura desconectada; falha ao finalizar gravação: {error:#}")
                }
            });
        }
        if self.audio.is_some() && !self.shared.metrics.active.load(Ordering::Acquire) {
            let finalization = self.stop_audio(false);
            let mut message =
                "Áudio desconectado. Aguardando os dispositivos para reconectar automaticamente."
                    .to_owned();
            if let Err(error) = finalization {
                message.push_str(&format!(" Recording finalization failed: {error:#}"));
            }
            self.last_audio_error = Some(message);
            self.next_audio_retry = Instant::now() + Duration::from_secs(2);
            self.retry_delay = Duration::from_secs(2);
        }
        if !self.session.audio_enabled {
            return;
        }
        let now = Instant::now();
        // Automatic physical routes follow desktop defaults. An explicit virtual
        // route must also remain a validated installed pair, even with fixed physical IDs.
        // Discovery runs outside process callbacks; fixed IDs never fall back.
        if self.audio.is_some()
            && (self.session.config.input_device.is_none()
                || self.session.config.output_device.is_none()
                || self.session.config.virtual_output_device.is_some())
            && now >= self.next_device_check
        {
            self.next_device_check = now + Duration::from_secs(2);
            match crate::audio::resolve_config(&self.session.config) {
                Ok(resolved) if self.resolved_config.as_ref() != Some(&resolved) => {
                    if let Err(error) = self.stop_audio(false) {
                        self.last_audio_error =
                            Some(format!("Não foi possível finalizar a gravação: {error:#}"));
                    }
                    self.next_audio_retry = Instant::now();
                }
                Err(error) if self.session.config.virtual_output_device.is_some() => {
                    // A missing/ambiguous pair must stop transmission rather than
                    // leave an old render stream active while discovery reports failure.
                    let error = match self.stop_audio(false) {
                        Ok(()) => error,
                        Err(finalization) => error.context(format!(
                            "Falha ao finalizar a gravação após perder a rota virtual: {finalization:#}"
                        )),
                    };
                    self.next_virtual_probe = Instant::now();
                    self.schedule_retry(&error);
                }
                _ => {}
            }
        }
        if self.audio.is_none() && Instant::now() >= self.next_audio_retry {
            let result = crate::audio::resolve_config(&self.session.config)
                .and_then(|resolved| self.start_resolved(resolved));
            if let Err(error) = result {
                self.schedule_retry(&error);
            }
        }
    }
    fn start_resolved(&mut self, config: AudioConfig) -> Result<()> {
        let handle = crate::audio::start(config.clone(), self.shared.clone())?;
        self.audio = Some(handle);
        self.resolved_config = Some(config);
        self.last_audio_error = None;
        self.retry_delay = Duration::from_secs(2);
        self.next_device_check = Instant::now() + Duration::from_secs(2);
        Ok(())
    }
    fn schedule_retry(&mut self, error: &anyhow::Error) {
        self.last_audio_error = Some(format!(
            "Aguardando os dispositivos para reconectar automaticamente: {error:#}"
        ));
        self.next_audio_retry = Instant::now() + self.retry_delay;
        self.retry_delay = (self.retry_delay * 2).min(Duration::from_secs(5));
    }
    fn execute(&mut self, command: Command, stop: &AtomicBool) -> Result<Value> {
        if !matches!(
            &command,
            Command::Stop | Command::Shutdown | Command::Start { .. }
        ) {
            self.check_audio_health();
        }
        match command {
            Command::Status => {
                let virtual_microphone = self.virtual_microphone_status();
                let settings = self.effective_settings();
                let capabilities = json!({
                    "dsp": true, "soundboard": true, "processed_recording": true,
                    "replay": true, "pitch": true, "formant": true, "chorus": true,
                    "noise_reduction": true, "reorder_effects": true, "preset_images": true,
                    "voice_blend": true, "effect_intensity": true, "vocoder": true,
                    "granular": true, "granular_natural_experimental": true,
                    "local_preset_collections": true, "neural_voice": false,
                    "desktop_capture": crate::audio::DESKTOP_CAPTURE,
                    "virtual_microphone": virtual_microphone.available, "global_shortcuts": false
                });
                let desktop = json!({
                    "active": self.desktop_shared.active.load(Ordering::Acquire),
                    "output_device": self.desktop_target, "error": self.desktop_error,
                    "replay_seconds": self.worker.replay_seconds(RecordingSource::Desktop),
                    "metrics": {
                        "frames": self.desktop_shared.frames.load(Ordering::Relaxed),
                        "overruns": self.desktop_shared.overruns.load(Ordering::Relaxed),
                        "queue_overruns": self.desktop_shared.queue_overruns.load(Ordering::Relaxed),
                        "backend_xruns": self.desktop_shared.backend_xruns.load(Ordering::Relaxed),
                        "non_finite_samples": self.desktop_shared.non_finite_samples.load(Ordering::Relaxed),
                        "peak": f32::from_bits(self.desktop_shared.peak.load(Ordering::Relaxed))
                    }
                });
                Ok(json!({
                    "version": env!("CARGO_PKG_VERSION"), "backend": crate::audio::BACKEND_NAME,
                    "audio_running": self.shared.metrics.active.load(Ordering::Relaxed),
                    "config": self.session.config, "resolved_config": self.resolved_config,
                    "audio_requested": self.session.audio_enabled,
                    "audio_connecting": self.session.audio_enabled && self.audio.is_none(),
                    "settings": settings, "selected_preset": self.selected_preset(),
                    "bypass": self.shared.bypass.load(Ordering::Relaxed),
                    "muted": self.shared.muted.load(Ordering::Relaxed),
                    "soundboard_mutes_mic": self.shared.metrics.active.load(Ordering::Relaxed) && self.shared.soundboard_mutes_mic.load(Ordering::Relaxed),
                    "sound_playback": *self.worker.sound_playback.lock().unwrap_or_else(|e| e.into_inner()),
                    "monitor": self.shared.monitor_enabled.load(Ordering::Relaxed),
                    "monitor_gain": self.session.monitor_gain, "soundboard_gain": self.session.soundboard_gain,
                    "metrics": self.shared.metrics.snapshot(), "playing": self.worker.playing.load(Ordering::Relaxed),
                    "recording": self.worker.recording.load(Ordering::Relaxed),
                    "recording_source": match self.worker.recording_source.load(Ordering::Acquire) {
                        1 => Some(RecordingSource::ProcessedVoice), 2 => Some(RecordingSource::Desktop), _ => None
                    },
                    "replay_seconds": self.worker.replay_seconds(RecordingSource::ProcessedVoice),
                    "desktop": desktop, "recording_error": self.worker.error.lock().ok().and_then(|v|v.clone()),
                    "last_audio_error": self.last_audio_error, "data_dir": self.paths.data,
                    "preset_image_revision": self.preset_image_revision,
                    "preset_revision": self.preset_revision,
                    "virtual_microphone": virtual_microphone, "capabilities": capabilities
                }))
            }
            Command::Devices => Ok(serde_json::to_value(crate::audio::list_devices()?)?),
            Command::Start { config } => {
                self.next_virtual_probe = Instant::now();
                config.validate().map_err(anyhow::Error::msg)?;
                let resolved = crate::audio::resolve_config(&config);
                if resolved.is_err()
                    && [&config.input_device, &config.output_device]
                        .into_iter()
                        .any(|target| {
                            target
                                .as_deref()
                                .is_some_and(|name| name.parse::<u32>().is_ok())
                        })
                {
                    // Node IDs are transient and may identify a different microphone
                    // after a server restart. Only resolved names are safe to remember.
                    bail!(
                        "Não foi possível identificar os dispositivos. Use o nome do dispositivo para aguardar sua reconexão."
                    );
                }
                let mut candidate = self.session.clone();
                candidate.config = resolved
                    .as_ref()
                    .map(|resolved| stable_audio_preferences(&config, resolved))
                    .unwrap_or_else(|_| config.clone());
                candidate.audio_enabled = true;
                self.commit_session(candidate)?;
                self.stop_audio(true)?;
                self.retry_delay = Duration::from_secs(2);
                match resolved.and_then(|resolved| self.start_resolved(resolved)) {
                    Ok(()) => Ok(json!({"started":true})),
                    Err(error) => {
                        self.schedule_retry(&error);
                        Ok(json!({"started":false,"waiting_for_devices":true}))
                    }
                }
            }
            Command::Stop => {
                // Stop is immediate even if saving preferences fails. A full disk
                // must never leave capture or automatic retries enabled.
                self.session.audio_enabled = false;
                self.last_audio_error = None;
                let stopped = self.stop_audio(false);
                self.commit_session(self.session.clone()).context(
                    "Áudio desconectado, mas não foi possível salvar a preferência. A próxima abertura poderá retomar a configuração anterior",
                )?;
                stopped?;
                Ok(json!({"stopped":true}))
            }
            Command::Configure { settings } => {
                settings.validate().map_err(anyhow::Error::msg)?;
                self.commit_voice(None, settings)?;
                Ok(json!({"settings":settings}))
            }
            Command::SetControls {
                bypass,
                muted,
                monitor,
                monitor_gain,
                soundboard_gain,
            } => {
                if let Some(v) = monitor_gain {
                    validate_gain(v)?;
                }
                if let Some(v) = soundboard_gain {
                    validate_gain(v)?;
                }
                let mut candidate = self.session.clone();
                if let Some(v) = bypass {
                    candidate.bypass = v;
                }
                if let Some(v) = muted {
                    candidate.muted = v;
                }
                if let Some(v) = monitor_gain {
                    candidate.monitor_gain = v;
                }
                if let Some(v) = soundboard_gain {
                    candidate.soundboard_gain = v;
                }
                self.apply_controls(candidate, monitor)?;
                Ok(json!({"updated":true}))
            }
            Command::ToggleMute => {
                let mut candidate = self.session.clone();
                candidate.muted = !candidate.muted;
                self.apply_controls(candidate, None)?;
                Ok(json!({"muted":self.session.muted}))
            }
            Command::Presets => Ok(serde_json::to_value(self.library.presets()?)?),
            Command::SetPresetOriginal { id, original } => {
                let preset = self.library.set_preset_original(&id, original)?;
                self.preset_revision = self.preset_revision.wrapping_add(1);
                Ok(serde_json::to_value(preset)?)
            }
            Command::PresetImage { id } => {
                Ok(serde_json::to_value(self.library.preset_image(&id)?)?)
            }
            Command::SetPresetImage { id, path } => {
                let image = self.library.set_preset_image(&id, &path)?;
                let result = serde_json::to_value(image)?;
                self.preset_image_revision = self.preset_image_revision.wrapping_add(1);
                Ok(result)
            }
            Command::ClearPresetImage { id } => {
                self.library.clear_preset_image(&id)?;
                self.preset_image_revision = self.preset_image_revision.wrapping_add(1);
                Ok(json!({"cleared":true}))
            }
            Command::SelectPreset { id } => {
                let preset = self.library.preset(&id)?;
                self.commit_voice(Some(preset.id.clone()), preset.settings)?;
                Ok(serde_json::to_value(preset)?)
            }
            Command::BeginVoiceHold { token, id } => {
                self.begin_voice_hold(token, id)?;
                Ok(json!({"held":true}))
            }
            Command::EndVoiceHold { token } => {
                Ok(json!({"released": self.end_voice_hold(&token)?}))
            }
            Command::RenewVoiceHolds { tokens } => {
                Ok(json!({"renewed": self.renew_voice_holds(&tokens)?}))
            }
            Command::SavePreset { id, name, settings } => {
                settings.validate().map_err(anyhow::Error::msg)?;
                let preset = Preset {
                    id,
                    name,
                    settings,
                    original: false,
                };
                self.library.save_preset(&preset)?;
                self.preset_revision = self.preset_revision.wrapping_add(1);
                let saved = self
                    .library
                    .presets()?
                    .into_iter()
                    .find(|p| p.id == preset.id)
                    .context("saved preset not found")?;
                Ok(serde_json::to_value(saved)?)
            }
            Command::ImportPreset { path } => {
                let preset = self.library.import_preset(&path)?;
                self.preset_revision = self.preset_revision.wrapping_add(1);
                Ok(serde_json::to_value(preset)?)
            }
            Command::ExportPreset { id, path } => {
                self.library.export_preset(&id, &path)?;
                Ok(json!({"path":path}))
            }
            Command::Boards => Ok(serde_json::to_value(self.library.boards()?)?),
            Command::CreateBoard { name } => {
                Ok(serde_json::to_value(self.library.create_board(&name)?)?)
            }
            Command::Clips { board_id } => {
                Ok(serde_json::to_value(self.library.clips(&board_id)?)?)
            }
            Command::ImportClip {
                path,
                board_id,
                name,
            } => Ok(serde_json::to_value(
                self.library.import_clip(&path, &board_id, &name)?,
            )?),
            Command::TrimClip {
                id,
                start_seconds,
                end_seconds,
                name,
            } => Ok(serde_json::to_value(self.library.trim_clip(
                &id,
                start_seconds,
                end_seconds,
                &name,
            )?)?),
            Command::SetClipMuteMic { id, enabled } => {
                let clip = self.library.set_clip_mute_mic(&id, enabled)?;
                if let Some(audio) = self.playing_pcm.get(&id).and_then(Weak::upgrade) {
                    audio.set_mute_mic(enabled);
                }
                Ok(serde_json::to_value(clip)?)
            }
            Command::SetClipStopOtherSounds { id, enabled } => {
                let clip = self.library.set_clip_stop_other_sounds(&id, enabled)?;
                if let Some(audio) = self.playing_pcm.get(&id).and_then(Weak::upgrade) {
                    audio.set_stop_other_sounds(enabled);
                }
                Ok(serde_json::to_value(clip)?)
            }
            Command::RemoveClip { id } => {
                // Validate ID and existence using metadata before stopping any
                // voices. Removal never loads PCM or deletes retained audio.
                self.library.clip(&id)?;
                self.worker.stop_clip(id.clone())?;
                self.library.remove_clip(&id)?;
                self.playing_pcm.remove(&id);
                Ok(json!({"removed":true,"id":id}))
            }
            Command::Play {
                id,
                preview,
                looped,
                overlap,
                gain,
            } => {
                if !self.shared.metrics.active.load(Ordering::Relaxed) {
                    bail!("start audio before playing sounds");
                }
                validate_gain(gain)?;
                let pcm = self.playback_pcm(&id)?;
                self.worker.request(|reply| PlaybackCommand::Play {
                    id,
                    pcm,
                    gain,
                    looped,
                    overlap,
                    preview,
                    reply,
                })?;
                Ok(json!({"playing":true,"preview":preview}))
            }
            Command::ToggleSoundPause { id, looped } => {
                ensure!(
                    self.shared.metrics.active.load(Ordering::Relaxed),
                    "start audio before playing sounds"
                );
                let toggle = |worker: &Worker, pcm| {
                    worker.request(|reply| PlaybackCommand::ToggleSoundPause {
                        id: id.clone(),
                        looped,
                        pcm,
                        reply,
                    })
                };
                let cached = self.playing_pcm.get(&id).and_then(Weak::upgrade);
                let state = match toggle(&self.worker, cached)? {
                    Some(state) => state,
                    None => {
                        // Commands are serial. Load only when the mixer needs PCM
                        // to start/resume, preserving its cursor if decoding fails.
                        let pcm = self.playback_pcm(&id)?;
                        toggle(&self.worker, Some(pcm))?.context("missing sound PCM")?
                    }
                };
                Ok(json!({"state":state}))
            }
            Command::StopPausableSound { id } => {
                self.worker
                    .request(|reply| PlaybackCommand::StopPausableSound { id, reply })?;
                Ok(json!({"stopped":true}))
            }
            Command::BeginSoundHold { token, id } => {
                validate_hold_token(&token)?;
                ensure!(
                    self.shared.metrics.active.load(Ordering::Relaxed),
                    "start audio before playing sounds"
                );
                let pcm = self.playback_pcm(&id)?;
                self.worker
                    .request(|reply| PlaybackCommand::BeginSoundHold {
                        id,
                        token,
                        pcm,
                        reply,
                    })?;
                Ok(json!({"held":true}))
            }
            Command::EndSoundHold { token } => {
                validate_hold_token(&token)?;
                let released = self
                    .worker
                    .request(|reply| PlaybackCommand::EndSoundHold { token, reply })?;
                Ok(json!({"released":released}))
            }
            Command::RenewSoundHolds { tokens } => {
                ensure!(
                    tokens.len() <= MAX_PLAYING_CLIPS,
                    "too many sound hold tokens"
                );
                for token in &tokens {
                    validate_hold_token(token)?;
                }
                let renewed = self
                    .worker
                    .request(|reply| PlaybackCommand::RenewSoundHolds { tokens, reply })?;
                Ok(json!({"renewed":renewed}))
            }
            Command::StopSounds => {
                self.worker
                    .request(|reply| PlaybackCommand::StopAll { reply })?;
                Ok(json!({"stopped":true}))
            }
            Command::StartDesktopCapture { output_device } => {
                if self.desktop.is_some() {
                    bail!("desktop capture is already active; stop it before changing output");
                }
                if output_device.is_empty() || output_device.starts_with("voice-app.") {
                    bail!("select an explicit desktop output device");
                }
                match crate::audio::start_desktop(output_device, self.desktop_shared.clone()) {
                    Ok(handle) => {
                        // Reset only after a successful connection so a rejected
                        // target preserves the previous replay. The worker remains
                        // the only queue consumer, including this boundary.
                        self.worker.reset_desktop(true)?;
                        self.desktop_target = Some(handle.target().to_owned());
                        self.desktop = Some(handle);
                        self.desktop_error = None;
                        Ok(json!({"desktop_capture":true,"output_device":self.desktop_target}))
                    }
                    Err(error) => {
                        self.desktop_error = Some(format!("{error:#}"));
                        Err(error)
                    }
                }
            }
            Command::StopDesktopCapture => {
                self.stop_desktop(false)?;
                self.desktop_error = None;
                Ok(json!({"desktop_capture":false}))
            }
            Command::StartRecording { path, source } => {
                let active = match source {
                    RecordingSource::ProcessedVoice => {
                        self.shared.metrics.active.load(Ordering::Relaxed)
                    }
                    RecordingSource::Desktop => self.desktop_shared.active.load(Ordering::Relaxed),
                };
                if !active {
                    bail!("start the selected audio capture before recording");
                }
                let (tx, rx) = mpsc::channel();
                self.worker.send(WorkerCommand::Record {
                    path,
                    source,
                    reply: tx,
                })?;
                rx.recv_timeout(Duration::from_secs(3))??;
                Ok(json!({"recording":true,"source":source}))
            }
            Command::StopRecording => {
                let (tx, rx) = mpsc::channel();
                self.worker.send(WorkerCommand::Finish { reply: tx })?;
                rx.recv_timeout(Duration::from_secs(3))?
            }
            Command::SaveReplay {
                path,
                seconds,
                source,
            } => {
                if !(1..=30).contains(&seconds) {
                    bail!("replay seconds must be between 1 and 30");
                }
                let (tx, rx) = mpsc::channel();
                self.worker.send(WorkerCommand::Replay {
                    path,
                    source,
                    seconds,
                    reply: tx,
                })?;
                rx.recv_timeout(Duration::from_secs(3))?
            }
            Command::Shutdown => {
                let finalization = self.stop_audio(false);
                let desktop_finalization = self.stop_desktop(false);
                stop.store(true, Ordering::Release);
                finalization?;
                desktop_finalization?;
                Ok(json!({"shutdown":true}))
            }
        }
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.stop_audio(false);
        let _ = self.stop_desktop(false);
    }
}

/// Atomically replace an application-owned file after writing it privately.
/// The bytes are persisted exactly as supplied. Never call this from an audio callback.
pub fn persist_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    crate::platform::persist_private_file(path, bytes)
}

pub struct ServiceHandle {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<Result<()>>>,
}
impl ServiceHandle {
    pub fn is_finished(&self) -> bool {
        self.join.as_ref().is_none_or(|j| j.is_finished())
    }
    pub fn stop(&mut self) -> Result<()> {
        self.stop.store(true, Ordering::Release);
        if let Some(j) = self.join.take() {
            j.join().map_err(|_| anyhow!("engine thread panicked"))??;
        }
        Ok(())
    }
}
impl Drop for ServiceHandle {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

pub fn spawn_service(paths: Paths) -> Result<ServiceHandle> {
    let mut listener = LocalListener::bind(&paths.socket)?;
    let mut engine = Engine::new(paths)?;
    let stop = Arc::new(AtomicBool::new(false));
    let done = stop.clone();
    let join = thread::spawn(move || {
        while !done.load(Ordering::Acquire) {
            engine.check_audio_health();
            match listener.try_accept() {
                Ok(Some(mut stream)) => {
                    let response = match read_local_frame(&mut stream, Duration::from_secs(2))
                        .and_then(|data| {
                            serde_json::from_slice::<Request>(&data).map_err(Into::into)
                        }) {
                        Ok(request) => match engine.execute(request.command, &done) {
                            Ok(value) => Response::success(request.id, value),
                            Err(e) => Response::failure(request.id, format!("{e:#}")),
                        },
                        Err(e) => Response::failure(0, e.to_string()),
                    };
                    let _ = write_local_frame(&mut stream, &response);
                }
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    });
    Ok(ServiceHandle {
        stop,
        join: Some(join),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    static SEQUENCE: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn playback_reserve_covers_real_batches_and_keeps_stop_tail_bounded() -> Result<()> {
        let queue = SampleQueue::new(SAMPLE_RATE as usize / 2);
        let mut mixer = Mixer::new();
        mixer.play(
            "loop",
            Arc::new(ClipAudio::new(vec![0.25; 480], false)),
            1.0,
            true,
            false,
        )?;
        let target = playback_queue_target(1024);
        let mut block = [0.0; MIX_BLOCK_FRAMES];
        fill_playback_queue(&mut mixer, &queue, target, &mut block);
        // The old 960-frame reserve could not even supply one 1024-frame read.
        let mut callback = [0.0; 1024];
        for _ in 0..2 {
            assert_eq!(queue.pop(&mut callback), callback.len());
            assert!(callback.iter().all(|sample| *sample == 0.25));
        }
        fill_playback_queue(&mut mixer, &queue, target, &mut block);
        mixer.stop_all();
        let mut tail = vec![0.0; target];
        assert_eq!(queue.pop(&mut tail), target);
        fill_playback_queue(&mut mixer, &queue, target, &mut block);
        assert_eq!(queue.pop(&mut tail), target);
        assert!(tail.iter().all(|sample| *sample == 0.0));
        for callback_frames in [0, 240, 480, 1024, 1536, 8192, u64::MAX] {
            let target = playback_queue_target(callback_frames);
            assert!((1440..=4800).contains(&target));
            queue.discard();
            queue.push(&[0.0; 239]);
            fill_playback_queue(&mut mixer, &queue, target, &mut block);
            assert_eq!(
                queue.len(),
                target,
                "no extra block beyond the reserve budget"
            );
        }
        Ok(())
    }

    #[test]
    fn playback_activity_is_published_at_command_boundaries_and_natural_end() -> Result<()> {
        let shared = Arc::new(AudioShared::default());
        let desktop = Arc::new(DesktopShared::default());
        shared.metrics.active.store(true, Ordering::Release);
        let worker = Worker::spawn(shared.clone(), desktop);
        let play = |id: &str, preview: bool, looped: bool| -> Result<()> {
            let (reply, received) = mpsc::channel();
            worker.send_playback(PlaybackCommand::Play {
                id: id.into(),
                pcm: Arc::new(ClipAudio::new(vec![0.1; 480], false)),
                gain: 1.0,
                looped,
                overlap: false,
                preview,
                reply,
            })?;
            received.recv_timeout(Duration::from_secs(3))??;
            Ok(())
        };
        play("board", false, true)?;
        play("preview", true, true)?;
        assert!(shared.soundboard_active.load(Ordering::Acquire));
        assert!(shared.preview_active.load(Ordering::Acquire));
        let (reply, received) = mpsc::channel();
        worker.send_playback(PlaybackCommand::StopClip {
            id: "board".into(),
            reply,
        })?;
        received.recv_timeout(Duration::from_secs(3))??;
        assert!(!shared.soundboard_active.load(Ordering::Acquire));
        assert!(shared.preview_active.load(Ordering::Acquire));
        worker.request(|reply| PlaybackCommand::StopAll { reply })?;
        worker.reset_desktop(false)?; // A command barrier, without waiting for a worker tick.
        assert!(!shared.soundboard_active.load(Ordering::Acquire));
        assert!(!shared.preview_active.load(Ordering::Acquire));
        shared.soundboard.discard(); // This test is the sole prepared-queue consumer.
        play("finite", false, false)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut consumed = [0.0; 480];
        while shared.soundboard_active.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "finite clip remained marked active"
            );
            shared.soundboard.pop(&mut consumed);
            thread::sleep(Duration::from_millis(1));
        }
        shared.metrics.active.store(false, Ordering::Release);
        worker.reset(true)?;
        assert!(!shared.soundboard_active.load(Ordering::Acquire));
        assert!(!shared.preview_active.load(Ordering::Acquire));
        Ok(())
    }
    #[test]
    fn separate_playback_refills_and_acknowledges_controls_while_capture_is_blocked() -> Result<()>
    {
        let shared = Arc::new(AudioShared::default());
        let desktop = Arc::new(DesktopShared::default());
        shared.metrics.active.store(true, Ordering::Release);
        shared
            .metrics
            .render_callback_frames_max
            .store(1056, Ordering::Relaxed);
        // Exercise the Windows ownership path on every CI host, without a device.
        let worker = Worker::spawn_with_playback_thread(shared.clone(), desktop, true);
        // Declared after worker: unwinding releases capture before Worker::drop joins it.
        let stall = worker.stall_capture()?;
        for (id, value, preview) in [("board", 0.25, false), ("preview", 0.125, true)] {
            let (reply, acknowledgement) = mpsc::channel();
            worker.send_playback(PlaybackCommand::Play {
                id: id.into(),
                pcm: Arc::new(ClipAudio::new(vec![value; 480], false)),
                gain: 1.0,
                looped: true,
                overlap: false,
                preview,
                reply,
            })?;
            acknowledgement
                .recv_timeout(Duration::from_secs(1))
                .context("playback command waited behind blocked capture")??;
        }
        assert!(stall.blocked.load(Ordering::Acquire));
        assert_eq!(worker.playing.load(Ordering::Relaxed), 2);
        // This test is the sole FIFO consumer. Remove the pre-Play silence once;
        // after initial priming no batch may wait for the producer to catch up.
        shared.soundboard.discard();
        shared.preview.discard();
        let target = playback_queue_target(1056);
        let ready_deadline = Instant::now() + Duration::from_secs(1);
        while shared.soundboard.len() < target || shared.preview.len() < target {
            assert!(Instant::now() < ready_deadline, "playback did not prime");
            thread::sleep(Duration::from_millis(1));
        }
        let mut board = [0.0; 1056];
        let mut preview = [0.0; 1056];
        let mut consumed = 0;
        let mut batch = 0;
        while consumed < 7200 {
            let frames = [480, 1056][batch % 2].min(7200 - consumed);
            assert!(stall.blocked.load(Ordering::Acquire));
            assert_eq!(shared.soundboard.pop(&mut board[..frames]), frames);
            assert_eq!(shared.preview.pop(&mut preview[..frames]), frames);
            assert!(board[..frames].iter().all(|sample| *sample == 0.25));
            assert!(preview[..frames].iter().all(|sample| *sample == 0.125));
            consumed += frames;
            batch += 1;
            thread::sleep(Duration::from_secs_f64(frames as f64 / SAMPLE_RATE as f64));
        }
        // More than three 44-ms reserves were consumed while capture stayed blocked.
        assert!(stall.blocked.load(Ordering::Acquire));
        let stop_began = Instant::now();
        worker.stop_clip("board".into())?;
        assert!(stop_began.elapsed() < Duration::from_secs(1));
        assert!(!shared.soundboard_active.load(Ordering::Acquire));
        assert!(shared.preview_active.load(Ordering::Acquire));
        worker.request(|reply| PlaybackCommand::StopAll { reply })?;
        assert!(!shared.preview_active.load(Ordering::Acquire));
        assert_eq!(worker.playing.load(Ordering::Relaxed), 0);
        assert!(stall.blocked.load(Ordering::Acquire));
        drop(stall);
        shared.metrics.active.store(false, Ordering::Release);
        worker.reset(true)?;
        Ok(())
    }
    fn test_paths() -> Paths {
        let p = std::env::temp_dir().join(format!(
            "voice-engine-test-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        Paths {
            data: p.join("data"),
            socket: p.join("runtime/control.sock"),
        }
    }
    #[test]
    fn overlapping_voice_holds_restore_the_live_mix_and_preserve_session_controls() -> Result<()> {
        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        let stop = AtomicBool::new(false);
        let base = DspSettings {
            gain_db: -3.5,
            ..Default::default()
        };
        engine.execute(Command::Configure { settings: base }, &stop)?;
        let session_file = paths.data.join("session.json");
        let bytes_before = fs::read(&session_file)?;
        let hold = |token: &str, id: &str| Command::BeginVoiceHold {
            token: token.into(),
            id: id.into(),
        };
        let end = |token: &str| Command::EndVoiceHold {
            token: token.into(),
        };
        engine.execute(hold("key-1", "builtin.deep"), &stop)?;
        let deep = engine.shared.dsp.load();
        assert_ne!(deep, base);
        engine.execute(hold("key-2", "builtin.robot"), &stop)?;
        engine.execute(hold("key-1", "builtin.deep"), &stop)?;
        let status = engine.execute(Command::Status, &stop)?;
        assert_eq!(status["selected_preset"], "builtin.robot");
        assert_eq!(
            status["settings"],
            serde_json::to_value(engine.shared.dsp.load())?
        );
        assert_eq!(fs::read(&session_file)?, bytes_before);
        engine.execute(end("key-2"), &stop)?;
        assert_eq!(engine.shared.dsp.load(), deep);
        engine.execute(hold("key-3", "builtin.robot"), &stop)?;
        engine.execute(end("key-1"), &stop)?;
        assert_eq!(engine.selected_preset(), Some("builtin.robot"));
        engine.execute(
            Command::SetControls {
                bypass: Some(true),
                muted: Some(true),
                monitor: None,
                monitor_gain: None,
                soundboard_gain: None,
            },
            &stop,
        )?;
        let saved: Session = serde_json::from_slice(&fs::read(&session_file)?)?;
        assert_eq!(saved.settings, base);
        assert!(saved.selected_preset.is_none() && saved.bypass && saved.muted);
        engine.execute(end("key-3"), &stop)?;
        let status = engine.execute(Command::Status, &stop)?;
        assert_eq!(status["selected_preset"], Value::Null);
        assert_eq!(status["settings"], serde_json::to_value(base)?);
        assert_eq!(engine.shared.dsp.load(), base);
        assert_eq!(status["bypass"], true);
        assert_eq!(status["muted"], true);
        drop(engine);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }

    #[test]
    fn explicit_selection_supersedes_holds_only_after_a_valid_commit() -> Result<()> {
        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        let stop = AtomicBool::new(false);
        let select = |id: &str| Command::SelectPreset { id: id.into() };
        engine.execute(select("builtin.clean"), &stop)?;
        engine.begin_voice_hold("first".into(), "builtin.radio".into())?;
        assert!(engine.execute(select("missing"), &stop).is_err());
        assert_eq!(engine.selected_preset(), Some("builtin.radio"));
        engine.execute(select("builtin.radio"), &stop)?;
        assert_eq!(engine.renew_voice_holds(&["first".into()])?, 0);
        assert!(!engine.end_voice_hold("first")?);
        assert_eq!(engine.selected_preset(), Some("builtin.radio"));
        assert_eq!(
            engine.session.selected_preset.as_deref(),
            Some("builtin.radio")
        );
        engine.begin_voice_hold("second".into(), "builtin.robot".into())?;
        let custom = DspSettings {
            gain_db: 4.0,
            ..Default::default()
        };
        engine.execute(Command::Configure { settings: custom }, &stop)?;
        assert!(!engine.end_voice_hold("second")?);
        assert_eq!(engine.shared.dsp.load(), custom);
        assert!(engine.selected_preset().is_none());
        drop(engine);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }

    #[test]
    fn voice_holds_are_bounded_and_expire_without_a_key_release() -> Result<()> {
        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        assert!(
            engine
                .begin_voice_hold("".into(), "builtin.radio".into())
                .is_err()
        );
        for i in 0..MAX_VOICE_HOLDS {
            engine.begin_voice_hold(i.to_string(), "builtin.radio".into())?;
        }
        assert!(
            engine
                .begin_voice_hold("extra".into(), "builtin.deep".into())
                .is_err()
        );
        assert!(
            engine
                .begin_voice_hold("0".into(), "builtin.deep".into())
                .is_err()
        );
        let now = Instant::now();
        // Force the deadlines to elapse in the same maintenance loop the service
        // runs between IPC requests. Leave one live lease eligible for renewal.
        for hold in &mut engine.voice_holds {
            hold.expires = now;
        }
        engine.voice_holds[0].expires = now + Duration::from_secs(60);
        engine.check_audio_health();
        assert_eq!(engine.voice_holds.len(), 1);
        let renewal = engine.execute(
            Command::RenewVoiceHolds {
                tokens: vec!["0".into(), "1".into()],
            },
            &AtomicBool::new(false),
        )?;
        assert_eq!(renewal["renewed"], 1);
        let deadline = engine.voice_holds[0].expires;
        assert!(deadline >= now + HOLD_TIMEOUT);
        engine.expire_voice_holds(deadline - Duration::from_millis(1));
        assert_eq!(engine.selected_preset(), Some("builtin.radio"));
        engine.expire_voice_holds(deadline);
        assert!(engine.voice_holds.is_empty());
        assert_eq!(engine.shared.dsp.load(), DspSettings::default());
        assert_eq!(engine.renew_voice_holds(&["0".into()])?, 0);
        drop(engine);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn session_socket_persistence_and_exclusive_owner() -> Result<()> {
        let paths = test_paths();
        let mut server = spawn_service(paths.clone())?;
        #[cfg(unix)]
        assert_eq!(fs::metadata(&paths.socket)?.mode() & 0o777, 0o600);
        let status = crate::client::send(&paths.socket, Command::Status)?;
        assert_eq!(status["monitor"], false);
        assert_eq!(status["audio_running"], false);
        assert!(spawn_service(paths.clone()).is_err());
        let settings = DspSettings {
            gain_db: 6.0,
            ..Default::default()
        };
        crate::client::send(&paths.socket, Command::Configure { settings })?;
        assert_eq!(
            crate::client::send(&paths.socket, Command::ToggleMute)?,
            json!({"muted":true})
        );
        server.stop()?;
        assert!(crate::client::send(&paths.socket, Command::Status).is_err());
        #[cfg(unix)]
        assert!(!paths.socket.exists());
        let mut server = spawn_service(paths.clone())?;
        let status = crate::client::send(&paths.socket, Command::Status)?;
        assert_eq!(status["settings"]["gain_db"], 6.0);
        assert_eq!(status["muted"], true);
        assert_eq!(
            crate::client::send(&paths.socket, Command::ToggleMute)?,
            json!({"muted":false})
        );
        assert!(
            crate::client::send(
                &paths.socket,
                Command::SaveReplay {
                    path: paths.data.join("empty.wav"),
                    seconds: 30,
                    source: RecordingSource::ProcessedVoice,
                }
            )
            .is_err()
        );
        server.stop()?;
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn malformed_control_frame_returns_error_and_preserves_service() -> Result<()> {
        let paths = test_paths();
        let mut server = spawn_service(paths.clone())?;
        let mut stream = crate::platform::LocalConnection::connect(&paths.socket)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        stream.write_all(b"invalid JSON\n")?;
        let response: Response =
            serde_json::from_slice(&read_local_frame(&mut stream, Duration::from_secs(3))?)?;
        assert!(!response.ok);
        assert_eq!(response.id, 0);
        drop(stream);
        assert_eq!(
            crate::client::send(&paths.socket, Command::Status)?["audio_running"],
            false
        );
        server.stop()?;
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }

    // Consume the call queue in place of a platform callback. Commands may
    // leave a short, already-mixed tail ahead of the expected samples.
    fn expect_mix(shared: &AudioShared, level: f32, gated: bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut audio = [0.; 480];
        let mut mask = [false; 480];
        loop {
            let n = shared.soundboard.pop_with_mute(&mut audio, &mut mask);
            if n == audio.len()
                && mask.iter().all(|v| *v == gated)
                && audio.iter().all(|v| (*v - level).abs() < 0.00001)
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "expected {level} with gate={gated}"
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn clip_mute_follows_live_playback_and_leaves_manual_mute_alone() -> Result<()> {
        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        let clip = engine
            .library
            .save_clip(&[0.25; 7], voice_library::DEFAULT_BOARD_ID, "bell")?;
        let stop = AtomicBool::new(false);
        engine.shared.metrics.active.store(true, Ordering::Release);
        engine.execute(
            Command::BeginSoundHold {
                id: clip.id.clone(),
                token: "hold-bell".into(),
            },
            &stop,
        )?;
        expect_mix(&engine.shared, 0.25, false);
        let setting = |enabled| Command::SetClipMuteMic {
            id: clip.id.clone(),
            enabled,
        };
        assert_eq!(engine.execute(setting(true), &stop)?["mute_mic"], true);
        expect_mix(&engine.shared, 0.25, true);
        assert_eq!(engine.execute(Command::ToggleMute, &stop)?["muted"], true);
        engine.execute(
            Command::Play {
                id: clip.id.clone(),
                preview: true,
                gain: 1.,
                looped: true,
                overlap: true,
            },
            &stop,
        )?;
        engine.execute(
            Command::EndSoundHold {
                token: "hold-bell".into(),
            },
            &stop,
        )?;
        expect_mix(&engine.shared, 0., false); // only the preview remains
        let toggle = || Command::ToggleSoundPause {
            id: clip.id.clone(),
            looped: true,
        };
        engine.execute(toggle(), &stop)?;
        expect_mix(&engine.shared, 0.25, true);
        engine.execute(toggle(), &stop)?;
        expect_mix(&engine.shared, 0., false);
        assert_eq!(engine.execute(setting(false), &stop)?["mute_mic"], false);
        engine.execute(toggle(), &stop)?;
        expect_mix(&engine.shared, 0.25, false);
        assert!(engine.shared.muted.load(Ordering::Relaxed) && engine.session.muted);
        drop(engine);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }

    #[test]
    fn starting_a_marked_sound_replaces_only_other_live_call_plays() -> Result<()> {
        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        let board = voice_library::DEFAULT_BOARD_ID;
        let bell = engine.library.save_clip(&[0.125; 16], board, "Bell")?;
        let song = engine.library.save_clip(&[0.25; 16], board, "Song")?;
        let stop = AtomicBool::new(false);
        let play = |id: &str, preview| Command::Play {
            id: id.into(),
            preview,
            looped: true,
            overlap: false,
            gain: 1.,
        };
        let select = |enabled| Command::SetClipStopOtherSounds {
            id: bell.id.clone(),
            enabled,
        };
        engine.shared.metrics.active.store(true, Ordering::Release);
        engine.execute(
            Command::SetClipMuteMic {
                id: song.id.clone(),
                enabled: true,
            },
            &stop,
        )?;
        engine.execute(
            Command::ToggleSoundPause {
                id: song.id.clone(),
                looped: true,
            },
            &stop,
        )?;
        engine.execute(play(&song.id, true), &stop)?;
        assert_eq!(
            engine.execute(select(true), &stop)?["stop_other_sounds"],
            true
        );

        // A failed decode must leave the current call and headphone preview running.
        let offline = paths.data.join("bell-offline.wav");
        fs::rename(&bell.path, &offline)?;
        assert!(engine.execute(play(&bell.id, false), &stop).is_err());
        assert_eq!(engine.execute(Command::Status, &stop)?["playing"], 2);
        expect_mix(&engine.shared, 0.25, true);
        fs::rename(&offline, &bell.path)?;

        // The same marked file is allowed to layer over other headphone previews.
        engine.execute(play(&bell.id, true), &stop)?;
        assert_eq!(engine.execute(Command::Status, &stop)?["playing"], 3);
        assert_eq!(
            engine.execute(select(false), &stop)?["stop_other_sounds"],
            false
        );
        engine.execute(play(&bell.id, false), &stop)?;
        expect_mix(&engine.shared, 0.375, true);
        engine.execute(select(true), &stop)?; // Takes effect on the next trigger.
        expect_mix(&engine.shared, 0.375, true);
        engine.execute(play(&bell.id, false), &stop)?;
        let status = engine.execute(Command::Status, &stop)?;
        assert_eq!(status["playing"], 3);
        assert_eq!(status["sound_playback"], json!({}));
        assert_eq!(status["muted"], false);
        expect_mix(&engine.shared, 0.125, false);

        // Both copies in the headphones continue after the call has switched.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut preview = [0.; 480];
        loop {
            if engine.shared.preview.pop(&mut preview) == preview.len()
                && preview
                    .iter()
                    .all(|sample| (*sample - 0.375).abs() < 0.00001)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "both preview sounds should still be audible"
            );
            thread::sleep(Duration::from_millis(2));
        }
        drop(engine);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }

    #[test]
    fn pausable_sound_is_independent_and_keeps_its_bookmark_if_pcm_is_unavailable() -> Result<()> {
        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        let clip = engine.library.save_clip(
            &[0.125; 240],
            voice_library::DEFAULT_BOARD_ID,
            "Pausable bell",
        )?;
        let other = engine.library.save_clip(
            &[0.25; 200],
            voice_library::DEFAULT_BOARD_ID,
            "Other bell",
        )?;
        let stop = AtomicBool::new(false);
        let toggle = |id: &str| Command::ToggleSoundPause {
            id: id.into(),
            looped: true,
        };
        let status = |engine: &mut Engine| -> Result<Value> {
            Ok(engine.execute(Command::Status, &stop)?["sound_playback"].clone())
        };
        let default_loop: Command =
            serde_json::from_value(json!({"op":"toggle_sound_pause","id":clip.id}))?;
        assert!(matches!(
            default_loop,
            Command::ToggleSoundPause { looped: false, .. }
        ));
        assert!(engine.execute(toggle(&clip.id), &stop).is_err());
        engine.shared.metrics.active.store(true, Ordering::Release);
        for id in [&clip.id, &other.id] {
            assert_eq!(engine.execute(toggle(id), &stop)?["state"], "playing");
        }
        assert_eq!(engine.execute(toggle(&clip.id), &stop)?["state"], "paused");
        assert_eq!(engine.playing_pcm[&clip.id].strong_count(), 0);
        let unavailable = paths.data.join("clip-held-for-test");
        fs::rename(&clip.path, &unavailable)?;
        assert!(engine.execute(toggle(&clip.id), &stop).is_err());
        assert_eq!(
            status(&mut engine)?,
            json!({(&clip.id):"paused", (&other.id):"playing"})
        );
        fs::rename(&unavailable, &clip.path)?;
        assert_eq!(engine.execute(toggle(&clip.id), &stop)?["state"], "playing");
        for preview in [false, true] {
            engine.execute(
                Command::Play {
                    id: clip.id.clone(),
                    gain: 1.0,
                    looped: true,
                    overlap: false,
                    preview,
                },
                &stop,
            )?;
        }
        engine.execute(
            Command::BeginSoundHold {
                token: "bell-key".into(),
                id: clip.id.clone(),
            },
            &stop,
        )?;
        assert_eq!(engine.playing_pcm[&clip.id].strong_count(), 4);
        assert_eq!(engine.execute(toggle(&clip.id), &stop)?["state"], "paused");
        assert_eq!(engine.playing_pcm[&clip.id].strong_count(), 3);
        engine.execute(
            Command::StopPausableSound {
                id: clip.id.clone(),
            },
            &stop,
        )?;
        assert_eq!(engine.playing_pcm[&clip.id].strong_count(), 3);
        assert_eq!(status(&mut engine)?, json!({(&other.id):"playing"}));
        engine.execute(toggle(&other.id), &stop)?;
        engine.execute(
            Command::RemoveClip {
                id: other.id.clone(),
            },
            &stop,
        )?;
        assert_eq!(status(&mut engine)?, json!({}));
        engine.execute(toggle(&clip.id), &stop)?;
        engine.execute(toggle(&clip.id), &stop)?;
        engine.execute(Command::StopSounds, &stop)?;
        assert_eq!(engine.playing_pcm[&clip.id].strong_count(), 0);
        assert_eq!(status(&mut engine)?, json!({}));
        engine.execute(toggle(&clip.id), &stop)?;
        engine.execute(toggle(&clip.id), &stop)?;
        engine.execute(Command::Stop, &stop)?;
        assert_eq!(status(&mut engine)?, json!({}));
        drop(engine);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }

    #[test]
    fn pausable_status_clears_after_eof_and_loss_of_audio() -> Result<()> {
        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        let clip = engine.library.save_clip(
            &[0.125; 240],
            voice_library::DEFAULT_BOARD_ID,
            "Short play",
        )?;
        let stop = AtomicBool::new(false);
        let toggle = |looped| Command::ToggleSoundPause {
            id: clip.id.clone(),
            looped,
        };
        let wait_for_idle = |engine: &Engine| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !engine.worker.sound_playback.lock().unwrap().is_empty() {
                assert!(
                    Instant::now() < deadline,
                    "worker left a completed or disconnected transport in status"
                );
                // No physical backend is open. This is the only prepared-queue consumer.
                engine.shared.soundboard.discard();
                thread::sleep(Duration::from_millis(2));
            }
        };
        engine.shared.metrics.active.store(true, Ordering::Release);
        assert_eq!(engine.execute(toggle(false), &stop)?["state"], "playing");
        wait_for_idle(&engine);
        assert_eq!(
            engine.execute(Command::Status, &stop)?["sound_playback"],
            json!({})
        );
        assert_eq!(engine.execute(toggle(true), &stop)?["state"], "playing");
        assert_eq!(engine.execute(toggle(true), &stop)?["state"], "paused");
        engine.shared.metrics.active.store(false, Ordering::Release);
        wait_for_idle(&engine);
        assert_eq!(
            engine.execute(Command::Status, &stop)?["sound_playback"],
            json!({})
        );
        drop(engine);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn sound_hold_is_independent_of_same_clip_play_and_preview() -> Result<()> {
        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        let clip = engine.library.save_clip(
            &[0.125; 240],
            voice_library::DEFAULT_BOARD_ID,
            "Held bell",
        )?;
        let stop = AtomicBool::new(false);
        let begin = || Command::BeginSoundHold {
            token: "press-1".into(),
            id: clip.id.clone(),
        };
        let end = || Command::EndSoundHold {
            token: "press-1".into(),
        };
        let renew = || Command::RenewSoundHolds {
            tokens: vec!["press-1".into(), "absent".into()],
        };
        assert!(engine.execute(begin(), &stop).is_err());
        engine.shared.metrics.active.store(true, Ordering::Release);
        assert_eq!(engine.execute(begin(), &stop)?, json!({"held":true}));
        assert_eq!(engine.execute(begin(), &stop)?, json!({"held":true}));
        for preview in [false, true] {
            engine.execute(
                Command::Play {
                    id: clip.id.clone(),
                    gain: 1.0,
                    looped: true,
                    overlap: false,
                    preview,
                },
                &stop,
            )?;
        }
        // One held, one manual and one preview share a single decoded buffer.
        assert_eq!(engine.playing_pcm[&clip.id].strong_count(), 3);
        assert_eq!(engine.execute(renew(), &stop)?, json!({"renewed":1}));
        assert_eq!(engine.execute(end(), &stop)?, json!({"released":true}));
        assert_eq!(engine.playing_pcm[&clip.id].strong_count(), 2);
        assert_eq!(engine.execute(end(), &stop)?, json!({"released":false}));
        assert_eq!(engine.execute(renew(), &stop)?, json!({"renewed":0}));

        // Stop-all cancels the lease, including if the listener is still
        // receiving key repeats. A subsequent renew cannot restart the clip.
        engine.execute(begin(), &stop)?;
        engine.execute(Command::StopSounds, &stop)?;
        assert_eq!(engine.execute(renew(), &stop)?, json!({"renewed":0}));
        assert_eq!(engine.playing_pcm[&clip.id].strong_count(), 0);
        engine.execute(begin(), &stop)?;
        engine.execute(
            Command::RemoveClip {
                id: clip.id.clone(),
            },
            &stop,
        )?;
        assert_eq!(engine.execute(renew(), &stop)?, json!({"renewed":0}));
        assert_eq!(engine.execute(end(), &stop)?, json!({"released":false}));
        assert!(!engine.playing_pcm.contains_key(&clip.id));
        assert!(engine.execute(begin(), &stop).is_err());
        drop(engine);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn remove_clip_stops_only_its_mix_and_preview_instances_and_persists() -> Result<()> {
        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        let target = engine.library.save_clip(
            &[0.1; 480],
            voice_library::DEFAULT_BOARD_ID,
            "Remove this sound",
        )?;
        let other = engine.library.save_clip(
            &[0.2; 480],
            voice_library::DEFAULT_BOARD_ID,
            "Keep this sound",
        )?;
        let target_bytes = fs::read(&target.path)?;
        let other_bytes = fs::read(&other.path)?;
        let stop = AtomicBool::new(false);
        assert_eq!(
            serde_json::to_value(Command::RemoveClip {
                id: target.id.clone(),
            })?,
            json!({"op":"remove_clip","id":target.id})
        );
        // Only the synthetic producer-ready flag is enabled: no device/backend
        // is opened, and this test is the sole consumer of the prepared queues.
        engine.shared.metrics.active.store(true, Ordering::Release);
        for (id, preview) in [
            (&target.id, false),
            (&target.id, false),
            (&target.id, true),
            (&other.id, false),
            (&other.id, true),
        ] {
            engine.execute(
                Command::Play {
                    id: id.clone(),
                    preview,
                    looped: true,
                    overlap: true,
                    gain: 1.0,
                },
                &stop,
            )?;
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while engine.worker.playing.load(Ordering::Relaxed) != 5 {
            assert!(
                Instant::now() < deadline,
                "worker did not start all test voices"
            );
            thread::sleep(Duration::from_millis(1));
        }
        for id in ["../invalid.wav", "clip.missing"] {
            assert!(
                engine
                    .execute(Command::RemoveClip { id: id.into() }, &stop)
                    .is_err()
            );
            assert_eq!(engine.worker.playing.load(Ordering::Relaxed), 5);
        }
        let result = engine.execute(
            Command::RemoveClip {
                id: target.id.clone(),
            },
            &stop,
        )?;
        assert_eq!(result, json!({"removed":true,"id":target.id}));
        // The worker acknowledgment follows both mixer stops and the count update.
        assert_eq!(engine.worker.playing.load(Ordering::Relaxed), 2);
        assert!(engine.library.clip(&target.id).is_err());
        assert_eq!(
            engine.library.clips(voice_library::DEFAULT_BOARD_ID)?,
            vec![other.clone()]
        );
        // Leave the existing bounded mixed tail intact, then consume it as the
        // synthetic callback would. Newly produced audio contains the other ID.
        let maximum_tail = if cfg!(windows) { 4800 } else { 960 };
        let mut tail = vec![0.0; maximum_tail];
        let prepared = engine.shared.soundboard.len();
        assert!((1..=maximum_tail).contains(&prepared));
        assert_eq!(
            engine.shared.soundboard.pop(&mut tail[..prepared]),
            prepared
        );
        let prepared = engine.shared.preview.len();
        assert!((1..=maximum_tail).contains(&prepared));
        assert_eq!(engine.shared.preview.pop(&mut tail[..prepared]), prepared);
        let deadline = Instant::now() + Duration::from_secs(3);
        while engine.shared.soundboard.len() < 480 || engine.shared.preview.len() < 480 {
            assert!(
                Instant::now() < deadline,
                "worker did not resume the remaining voices"
            );
            thread::sleep(Duration::from_millis(1));
        }
        let mut samples = [0.0; 480];
        assert_eq!(engine.shared.soundboard.pop(&mut samples), samples.len());
        assert!(samples.iter().all(|sample| (*sample - 0.2).abs() < 0.00001));
        assert_eq!(engine.shared.preview.pop(&mut samples), samples.len());
        assert!(samples.iter().all(|sample| (*sample - 0.2).abs() < 0.00001));
        assert_eq!(engine.shared.metrics.frames.load(Ordering::Relaxed), 0);
        assert!(
            engine
                .execute(
                    Command::RemoveClip {
                        id: target.id.clone()
                    },
                    &stop
                )
                .is_err()
        );
        assert_eq!(engine.worker.playing.load(Ordering::Relaxed), 2);
        assert_eq!(fs::read(&target.path)?, target_bytes);
        assert_eq!(fs::read(&other.path)?, other_bytes);
        drop(engine);

        let reopened = Engine::new(paths.clone())?;
        assert!(reopened.library.clip(&target.id).is_err());
        assert_eq!(
            reopened.library.clips(voice_library::DEFAULT_BOARD_ID)?,
            vec![other.clone()]
        );
        assert_eq!(fs::read(&target.path)?, target_bytes);
        assert_eq!(fs::read(&other.path)?, other_bytes);
        drop(reopened);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn preset_image_commands_persist_without_changing_the_audio_session() -> Result<()> {
        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        let stop = AtomicBool::new(false);
        assert_eq!(
            engine.execute(Command::Status, &stop)?["preset_image_revision"],
            0
        );
        let baseline = serde_json::to_value(&engine.session)?;
        let source = paths.data.join("source.png");
        // One original RGBA pixel, encoded as a complete PNG fixture.
        fs::write(
            &source,
            [
                137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0,
                1, 8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 80,
                112, 104, 248, 15, 0, 3, 68, 1, 224, 50, 170, 191, 132, 0, 0, 0, 0, 73, 69, 78, 68,
                174, 66, 96, 130,
            ],
        )?;
        assert!(
            engine
                .execute(
                    Command::PresetImage {
                        id: "builtin.clean".into()
                    },
                    &stop
                )?
                .is_null()
        );
        let imported = engine.execute(
            Command::SetPresetImage {
                id: "builtin.clean".into(),
                path: source.clone(),
            },
            &stop,
        )?;
        let managed = PathBuf::from(imported["path"].as_str().context("managed image path")?);
        assert_eq!(
            engine.execute(Command::Status, &stop)?["preset_image_revision"],
            1
        );
        assert!(managed.exists());
        assert_eq!(imported["preset_id"], "builtin.clean");
        assert_eq!(baseline, serde_json::to_value(&engine.session)?);
        assert!(
            engine
                .execute(
                    Command::SetPresetImage {
                        id: "custom.missing".into(),
                        path: source.clone()
                    },
                    &stop
                )
                .is_err()
        );
        assert_eq!(
            engine.execute(Command::Status, &stop)?["preset_image_revision"],
            1
        );
        engine.execute(
            Command::ClearPresetImage {
                id: "builtin.clean".into(),
            },
            &stop,
        )?;
        assert_eq!(
            engine.execute(Command::Status, &stop)?["preset_image_revision"],
            2
        );
        assert!(!managed.exists());
        // Restore an image so the same test also covers persistence across engine restart.
        let imported = engine.execute(
            Command::SetPresetImage {
                id: "builtin.clean".into(),
                path: source.clone(),
            },
            &stop,
        )?;
        let managed = PathBuf::from(imported["path"].as_str().context("managed image path")?);
        assert_eq!(
            engine.execute(Command::Status, &stop)?["preset_image_revision"],
            3
        );
        drop(engine);
        fs::remove_file(source)?;
        let mut engine = Engine::new(paths.clone())?;
        assert_eq!(
            engine.execute(Command::Status, &stop)?["preset_image_revision"],
            0
        );
        assert_eq!(
            engine.execute(
                Command::PresetImage {
                    id: "builtin.clean".into()
                },
                &stop
            )?,
            imported
        );
        assert_eq!(
            engine.execute(
                Command::ClearPresetImage {
                    id: "builtin.clean".into()
                },
                &stop
            )?["cleared"],
            true
        );
        assert_eq!(
            engine.execute(Command::Status, &stop)?["preset_image_revision"],
            1
        );
        assert!(
            engine
                .execute(
                    Command::ClearPresetImage {
                        id: "custom.missing".into()
                    },
                    &stop
                )
                .is_err()
        );
        assert_eq!(
            engine.execute(Command::Status, &stop)?["preset_image_revision"],
            1
        );
        assert!(!managed.exists());
        assert!(
            engine
                .execute(
                    Command::PresetImage {
                        id: "builtin.clean".into()
                    },
                    &stop
                )?
                .is_null()
        );
        assert_eq!(baseline, serde_json::to_value(&engine.session)?);
        drop(engine);
        fs::remove_dir_all(paths.data.parent().context("test root")?)?;
        Ok(())
    }
    #[test]
    fn original_collection_commands_preserve_session_and_definition() -> Result<()> {
        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        let stop = AtomicBool::new(false);
        let id = "custom.curated";
        let settings = DspSettings {
            vocoder_mix: 0.35,
            ..Default::default()
        };
        let saved = engine.execute(
            Command::SavePreset {
                id: id.into(),
                name: "Curated voice".into(),
                settings,
            },
            &stop,
        )?;
        assert_eq!(saved["original"], false);
        let baseline = serde_json::to_value(&engine.session)?;
        let promoted = engine.execute(
            Command::SetPresetOriginal {
                id: id.into(),
                original: true,
            },
            &stop,
        )?;
        assert_eq!(promoted["original"], true);
        assert_eq!(promoted["id"], id);
        assert_eq!(promoted["settings"], serde_json::to_value(settings)?);
        assert_eq!(baseline, serde_json::to_value(&engine.session)?);
        let status = engine.execute(Command::Status, &stop)?;
        assert_eq!(status["preset_revision"], 2);
        assert_eq!(status["capabilities"]["local_preset_collections"], true);
        assert_eq!(status["capabilities"]["vocoder"], true);
        assert_eq!(status["capabilities"]["granular"], true);
        assert_eq!(
            status["capabilities"]["granular_natural_experimental"],
            true
        );
        assert!(
            engine
                .execute(
                    Command::SetPresetOriginal {
                        id: "builtin.clean".into(),
                        original: false,
                    },
                    &stop
                )
                .is_err()
        );
        assert_eq!(
            engine.execute(Command::Status, &stop)?["preset_revision"],
            2
        );
        let updated = engine.execute(
            Command::SavePreset {
                id: id.into(),
                name: "Updated voice".into(),
                settings,
            },
            &stop,
        )?;
        assert_eq!(updated["original"], true);
        drop(engine);
        let mut reopened = Engine::new(paths.clone())?;
        let listed: Vec<Preset> =
            serde_json::from_value(reopened.execute(Command::Presets, &stop)?)?;
        assert!(listed.iter().find(|p| p.id == id).unwrap().is_original());
        drop(reopened);
        fs::remove_dir_all(paths.data.parent().context("test root")?)?;
        Ok(())
    }

    #[test]
    fn voice_blend_and_effect_intensity_roundtrip_and_restore_the_selected_voice() -> Result<()> {
        use voice_core::{EffectKind, GranularMode, VoiceBlend, VoiceLayer};

        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        let stop = AtomicBool::new(false);
        let mut secondary = DspSettings {
            pitch_semitones: 2.0,
            robot_mix: 0.3,
            granular_mode: GranularMode::Natural,
            granular_mix: 0.25,
            granular_pitch_semitones: -2.0,
            granular_grain_ms: 24.0,
            granular_clarity: 0.9,
            ..Default::default()
        };
        secondary.effect_mix[EffectKind::Gate as usize] = 0.65;
        secondary.effect_mix[EffectKind::Granular as usize] = 0.8;
        let mut settings = DspSettings {
            gain_db: -2.0,
            pitch_semitones: -3.5,
            granular_mix: 0.4,
            granular_pitch_semitones: 7.0,
            granular_grain_ms: 48.0,
            granular_scatter: 0.3,
            granular_feedback: 0.2,
            granular_clarity: 0.65,
            blend: Some(VoiceBlend {
                secondary: VoiceLayer::from(secondary),
                primary_mix: 0.6,
                secondary_mix: 0.4,
            }),
            ..Default::default()
        };
        settings.effect_mix[EffectKind::Filter as usize] = 0.45;
        settings.effect_mix[EffectKind::Compressor as usize] = 0.25;
        engine.execute(Command::Configure { settings }, &stop)?;
        assert_eq!(engine.shared.dsp.load(), settings);
        let status = engine.execute(Command::Status, &stop)?;
        assert_eq!(
            serde_json::from_value::<DspSettings>(status["settings"].clone())?,
            settings
        );
        for capability in [
            "preset_images",
            "voice_blend",
            "effect_intensity",
            "granular",
            "granular_natural_experimental",
        ] {
            assert_eq!(status["capabilities"][capability], true);
        }
        let id = "custom.blended";
        let saved = engine.execute(
            Command::SavePreset {
                id: id.into(),
                name: "Two voices".into(),
                settings,
            },
            &stop,
        )?;
        assert_eq!(serde_json::from_value::<Preset>(saved)?.settings, settings);
        let export = paths.data.join("two-voices.json");
        engine.execute(
            Command::ExportPreset {
                id: id.into(),
                path: export.clone(),
            },
            &stop,
        )?;
        engine.execute(
            Command::SavePreset {
                id: id.into(),
                name: "Temporary overwrite".into(),
                settings: DspSettings::default(),
            },
            &stop,
        )?;
        let imported = engine.execute(Command::ImportPreset { path: export }, &stop)?;
        assert_eq!(
            serde_json::from_value::<Preset>(imported)?.settings,
            settings
        );
        engine.execute(Command::SelectPreset { id: id.into() }, &stop)?;
        assert_eq!(engine.session.settings, settings);
        assert_eq!(engine.session.selected_preset.as_deref(), Some(id));
        let persisted = fs::read(paths.data.join("session.json"))?;
        let mut invalid = settings;
        invalid.effect_mix[0] = 1.1;
        assert!(
            engine
                .execute(Command::Configure { settings: invalid }, &stop)
                .is_err()
        );
        let mut invalid = settings;
        invalid.granular_mix = 1.1;
        assert!(
            engine
                .execute(Command::Configure { settings: invalid }, &stop)
                .is_err()
        );
        let mut invalid = settings;
        invalid
            .blend
            .as_mut()
            .expect("blend fixture")
            .secondary
            .granular_feedback = f32::NAN;
        assert!(
            engine
                .execute(Command::Configure { settings: invalid }, &stop)
                .is_err()
        );
        let mut invalid = settings;
        invalid.blend.as_mut().expect("blend fixture").secondary_mix = f32::NAN;
        assert!(
            engine
                .execute(Command::Configure { settings: invalid }, &stop)
                .is_err()
        );
        assert_eq!(fs::read(paths.data.join("session.json"))?, persisted);
        assert_eq!(engine.shared.dsp.load(), settings);
        drop(engine);

        let mut engine = Engine::new(paths.clone())?;
        let status = engine.execute(Command::Status, &stop)?;
        assert_eq!(status["selected_preset"], id);
        assert_eq!(
            serde_json::from_value::<DspSettings>(status["settings"].clone())?,
            settings
        );
        assert_eq!(engine.shared.dsp.load(), settings);
        assert_eq!(status["audio_requested"], false);
        assert_eq!(status["audio_running"], false);
        drop(engine);
        fs::remove_dir_all(paths.data.parent().context("test root")?)?;
        Ok(())
    }
    #[test]
    fn effect_order_commands_persist_and_invalid_orders_leave_session_untouched() -> Result<()> {
        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        let stop = AtomicBool::new(false);
        let mut settings = DspSettings {
            gain_db: 6.0,
            drive: 0.4,
            ..Default::default()
        };
        settings.effect_order.0.swap(
            voice_core::EffectKind::Gain as usize,
            voice_core::EffectKind::Distortion as usize,
        );
        engine.execute(Command::Configure { settings }, &stop)?;
        assert_eq!(engine.shared.dsp.load(), settings);
        engine.execute(
            Command::SavePreset {
                id: "custom.ordered".into(),
                name: "Ordered voice".into(),
                settings,
            },
            &stop,
        )?;
        engine.execute(
            Command::Configure {
                settings: DspSettings::default(),
            },
            &stop,
        )?;
        engine.execute(
            Command::SelectPreset {
                id: "custom.ordered".into(),
            },
            &stop,
        )?;
        assert_eq!(engine.shared.dsp.load(), settings);
        let baseline = serde_json::to_value(&engine.session)?;
        let persisted = fs::read(paths.data.join("session.json"))?;
        let mut invalid = settings;
        invalid.effect_order.0[0] = invalid.effect_order.0[1];
        for command in [
            Command::Configure { settings: invalid },
            Command::SavePreset {
                id: "custom.ordered".into(),
                name: "Must not replace the preset".into(),
                settings: invalid,
            },
        ] {
            assert!(engine.execute(command, &stop).is_err());
            assert_eq!(serde_json::to_value(&engine.session)?, baseline);
            assert_eq!(engine.shared.dsp.load(), settings);
            assert_eq!(fs::read(paths.data.join("session.json"))?, persisted);
        }
        let saved = engine
            .library
            .presets()?
            .into_iter()
            .find(|preset| preset.id == "custom.ordered")
            .unwrap();
        assert_eq!(saved.name, "Ordered voice");
        assert_eq!(saved.settings, settings);
        drop(engine);
        let mut reopened = Engine::new(paths.clone())?;
        assert_eq!(reopened.session.settings, settings);
        assert_eq!(reopened.shared.dsp.load(), settings);
        assert_eq!(
            reopened.session.selected_preset.as_deref(),
            Some("custom.ordered")
        );
        let status = reopened.execute(Command::Status, &stop)?;
        assert_eq!(status["capabilities"]["reorder_effects"], true);
        assert_eq!(
            status["settings"]["effect_order"],
            serde_json::to_value(settings.effect_order)?
        );
        assert!(!reopened.shared.metrics.active.load(Ordering::Acquire));
        drop(reopened);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn version_one_session_without_effect_order_loads_the_original_chain() -> Result<()> {
        let paths = test_paths();
        private_directory(&paths.data)?;
        let original = br#"{"version":1,"settings":{"gain_db":4.0,"drive":0.25}}"#;
        fs::write(paths.data.join("session.json"), original)?;
        let engine = Engine::new(paths.clone())?;
        assert_eq!(
            engine.session.settings.effect_order,
            voice_core::EffectOrder::default()
        );
        assert_eq!(
            engine.shared.dsp.load().effect_order,
            voice_core::EffectOrder::default()
        );
        assert_eq!(engine.session.settings.gain_db, 4.0);
        assert_eq!(fs::read(paths.data.join("session.json"))?, original);
        assert!(!engine.shared.metrics.active.load(Ordering::Acquire));
        drop(engine);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn saved_routes_keep_automatic_intent_and_replace_transient_ids_with_names() {
        let config = AudioConfig {
            input_device: Some("52".into()),
            output_device: None,
            ..Default::default()
        };
        let resolved = AudioConfig {
            input_device: Some("usb-microphone".into()),
            output_device: Some("headphones".into()),
            ..Default::default()
        };
        let saved = stable_audio_preferences(&config, &resolved);
        assert_eq!(saved.input_device.as_deref(), Some("usb-microphone"));
        assert!(saved.output_device.is_none());
    }
    #[test]
    fn virtual_route_preferences_pin_the_explicit_id_and_preserve_legacy_defaults() -> Result<()> {
        let legacy: Session = serde_json::from_value(json!({
            "config":{"input_device":null,"output_device":"headphones","sample_rate":48000,"quantum":256}
        }))?;
        assert!(legacy.config.virtual_output_device.is_none());
        let config = AudioConfig {
            output_device: Some("headphones".into()),
            virtual_output_device: Some("owned-render-id".into()),
            ..Default::default()
        };
        let resolved = AudioConfig {
            input_device: Some("physical-microphone".into()),
            output_device: Some("headphones".into()),
            virtual_output_device: Some("another-render-id".into()),
            ..Default::default()
        };
        let saved = stable_audio_preferences(&config, &resolved);
        assert!(saved.input_device.is_none());
        assert_eq!(saved.output_device.as_deref(), Some("headphones"));
        assert_eq!(
            saved.virtual_output_device.as_deref(),
            Some("owned-render-id")
        );
        let automatic = stable_audio_preferences(&legacy.config, &resolved);
        assert!(automatic.virtual_output_device.is_none());
        Ok(())
    }
    #[test]
    fn virtual_microphone_status_distinguishes_discovery_from_transmission() -> Result<()> {
        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        // Inject discovery results so this contract test never opens a device or relies
        // on the test machine having the kernel driver installed.
        engine.virtual_microphone = VirtualMicrophoneStatus {
            available: true,
            render_device: Some("owned-render-id".into()),
            capture_device: Some("owned-capture-id".into()),
            targets: vec![voice_core::VirtualMicrophoneTarget {
                provider: "vb_cable".into(),
                render_device: "external-render-id".into(),
                capture_device: "external-capture-id".into(),
                render_description: "CABLE Input".into(),
                capture_description: "CABLE Output".into(),
            }],
            ..Default::default()
        };
        engine.next_virtual_probe = Instant::now() + Duration::from_secs(60);
        let status = engine.execute(Command::Status, &AtomicBool::new(false))?;
        assert_eq!(status["capabilities"]["virtual_microphone"], true);
        assert_eq!(status["virtual_microphone"]["available"], true);
        assert_eq!(status["virtual_microphone"]["active"], false);
        assert_eq!(
            status["virtual_microphone"]["targets"][0]["provider"],
            "vb_cable"
        );
        assert_eq!(
            status["virtual_microphone"]["targets"][0]["render_device"],
            "external-render-id"
        );
        assert_eq!(
            status["virtual_microphone"]["capture_device"],
            "owned-capture-id"
        );
        engine.shared.metrics.active.store(true, Ordering::Release);
        engine
            .shared
            .metrics
            .virtual_microphone_active
            .store(true, Ordering::Release);
        engine.resolved_config = Some(AudioConfig {
            virtual_output_device: Some("owned-render-id".into()),
            ..Default::default()
        });
        assert!(engine.virtual_microphone_status().active);
        engine.stop_audio(false)?;
        assert!(!engine.virtual_microphone_status().active);
        assert!(
            !engine
                .shared
                .metrics
                .virtual_microphone_active
                .load(Ordering::Acquire)
        );
        engine.virtual_microphone = VirtualMicrophoneStatus {
            diagnostic: Some("driver unavailable".into()),
            ..Default::default()
        };
        let status = engine.execute(Command::Status, &AtomicBool::new(false))?;
        assert_eq!(status["capabilities"]["virtual_microphone"], false);
        assert_eq!(status["virtual_microphone"]["active"], false);
        assert_eq!(
            status["virtual_microphone"]["diagnostic"],
            "driver unavailable"
        );
        drop(engine);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn stop_disables_capture_and_retries_even_when_session_cannot_be_saved() -> Result<()> {
        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        engine.session.audio_enabled = true;
        engine.shared.metrics.active.store(true, Ordering::Release);
        let path = paths.data.join("stop-with-full-disk.wav");
        record_on_worker(&engine.worker, path.clone())?;
        engine.shared.recording.push(&[0.1, 0.2]);
        fs::create_dir(paths.data.join("session.json.tmp"))?;
        let result = engine.execute(Command::Stop, &AtomicBool::new(false));
        assert!(result.is_err());
        assert!(!engine.session.audio_enabled);
        assert!(!engine.shared.metrics.active.load(Ordering::Acquire));
        assert!(!engine.worker.recording.load(Ordering::Acquire));
        assert_eq!(wav_samples(&path)?.len(), 2);
        engine.check_audio_health();
        assert!(engine.audio.is_none());
        drop(engine);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn connection_intent_is_persisted_but_stop_cancels_it_without_starting_capture() -> Result<()> {
        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        assert!(!engine.session.audio_enabled);
        let mut candidate = engine.session.clone();
        candidate.audio_enabled = true;
        candidate.config.input_device = Some("saved-usb-microphone".into());
        candidate.config.output_device = Some("saved-headphones".into());
        candidate.config.virtual_output_device = Some("saved-owned-render-id".into());
        candidate.monitor_gain = 0.35;
        engine.commit_session(candidate)?;
        drop(engine);

        // Engine::new only loads intent; the service loop owns discovery/recovery.
        // Stop must be able to cancel that saved intent before any hardware is opened.
        let mut engine = Engine::new(paths.clone())?;
        assert!(engine.session.audio_enabled);
        assert!(engine.audio.is_none());
        assert_eq!(engine.session.monitor_gain, 0.35);
        assert!(!engine.shared.monitor_enabled.load(Ordering::Relaxed));
        engine.execute(Command::Stop, &AtomicBool::new(false))?;
        assert!(!engine.session.audio_enabled);
        assert!(engine.audio.is_none());
        drop(engine);
        let engine = Engine::new(paths.clone())?;
        assert!(!engine.session.audio_enabled);
        assert_eq!(
            engine.session.config.input_device.as_deref(),
            Some("saved-usb-microphone")
        );
        assert_eq!(
            engine.session.config.output_device.as_deref(),
            Some("saved-headphones")
        );
        assert_eq!(
            engine.session.config.virtual_output_device.as_deref(),
            Some("saved-owned-render-id")
        );
        drop(engine);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }
    #[test]
    fn reject_future_session_without_overwrite() -> Result<()> {
        let paths = test_paths();
        private_directory(&paths.data)?;
        let bytes = b"{\"version\":999}";
        fs::write(paths.data.join("session.json"), bytes)?;
        assert!(spawn_service(paths.clone()).is_err());
        assert_eq!(fs::read(paths.data.join("session.json"))?, bytes);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }

    fn record_on_worker(worker: &Worker, path: PathBuf) -> Result<()> {
        let (reply, received) = mpsc::channel();
        worker.send(WorkerCommand::Record {
            path,
            source: RecordingSource::ProcessedVoice,
            reply,
        })?;
        received.recv_timeout(Duration::from_secs(3))??;
        Ok(())
    }

    fn replay_from_worker(worker: &Worker, path: PathBuf) -> Result<Value> {
        let (reply, received) = mpsc::channel();
        worker.send(WorkerCommand::Replay {
            path,
            seconds: 30,
            source: RecordingSource::ProcessedVoice,
            reply,
        })?;
        received.recv_timeout(Duration::from_secs(3))?
    }

    fn wav_samples(path: &Path) -> Result<Vec<i16>> {
        Ok(hound::WavReader::open(path)?
            .into_samples::<i16>()
            .collect::<std::result::Result<Vec<_>, _>>()?)
    }

    #[test]
    fn worker_finish_includes_tail_and_sanitizes_non_finite_audio() -> Result<()> {
        let paths = test_paths();
        private_directory(&paths.data)?;
        let shared = Arc::new(AudioShared::default());
        let worker = Worker::spawn(shared.clone(), Arc::new(DesktopShared::default()));
        let recorded = paths.data.join("recorded.wav");
        record_on_worker(&worker, recorded.clone())?;
        assert_eq!(
            shared
                .recording
                .push(&[0.25, f32::NAN, f32::INFINITY, -2.0, 2.0]),
            5
        );
        let (reply, received) = mpsc::channel();
        worker.send(WorkerCommand::Finish { reply })?;
        assert_eq!(received.recv_timeout(Duration::from_secs(3))??["frames"], 5);
        assert!(!worker.recording.load(Ordering::Acquire));
        assert_eq!(wav_samples(&recorded)?, [8191, 0, 0, -32767, 32767]);
        worker.reset(false)?;
        let replay = paths.data.join("replay.wav");
        assert_eq!(replay_from_worker(&worker, replay.clone())?["frames"], 5);
        assert_eq!(wav_samples(&replay)?, wav_samples(&recorded)?);
        // A new session discards every old replay sample and acknowledges before Start.
        shared.recording.push(&[0.5]);
        worker.reset(true)?;
        assert!(shared.recording.is_empty());
        assert!(replay_from_worker(&worker, paths.data.join("empty.wav")).is_err());
        drop(worker);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }

    #[test]
    fn worker_drop_drains_and_finalizes_recording() -> Result<()> {
        let paths = test_paths();
        private_directory(&paths.data)?;
        let shared = Arc::new(AudioShared::default());
        let worker = Worker::spawn(shared.clone(), Arc::new(DesktopShared::default()));
        let recording = worker.recording.clone();
        let path = paths.data.join("drop.wav");
        record_on_worker(&worker, path.clone())?;
        let samples = [0.1; 1024];
        assert_eq!(shared.recording.push(&samples), samples.len());
        drop(worker);
        assert_eq!(wav_samples(&path)?.len(), samples.len());
        assert!(!recording.load(Ordering::Acquire));
        #[cfg(unix)]
        assert_eq!(fs::metadata(&path)?.mode() & 0o777, 0o600);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }

    #[test]
    fn stop_and_shutdown_finalize_recording_and_preserve_replay() -> Result<()> {
        for shutdown in [false, true] {
            let paths = test_paths();
            let mut engine = Engine::new(paths.clone())?;
            let stop = AtomicBool::new(false);
            engine.shared.metrics.active.store(true, Ordering::Release);
            let path = paths.data.join("capture.wav");
            engine.execute(
                Command::StartRecording {
                    path: path.clone(),
                    source: RecordingSource::ProcessedVoice,
                },
                &stop,
            )?;
            assert_eq!(engine.shared.recording.push(&[0.2; 512]), 512);
            engine.execute(
                if shutdown {
                    Command::Shutdown
                } else {
                    Command::Stop
                },
                &stop,
            )?;
            assert_eq!(stop.load(Ordering::Acquire), shutdown);
            assert!(!engine.worker.recording.load(Ordering::Acquire));
            assert!(!engine.shared.metrics.active.load(Ordering::Acquire));
            assert_eq!(wav_samples(&path)?.len(), 512);
            let replay = paths.data.join("stopped-replay.wav");
            assert_eq!(
                engine.execute(
                    Command::SaveReplay {
                        path: replay.clone(),
                        seconds: 30,
                        source: RecordingSource::ProcessedVoice,
                    },
                    &stop
                )?["frames"],
                512
            );
            assert_eq!(wav_samples(&replay)?, wav_samples(&path)?);
            drop(engine);
            fs::remove_dir_all(paths.data.parent().unwrap())?;
        }
        Ok(())
    }

    #[test]
    fn persistence_failure_changes_neither_session_nor_live_controls() -> Result<()> {
        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        let stop = AtomicBool::new(false);
        engine.execute(
            Command::SelectPreset {
                id: "builtin.radio".into(),
            },
            &stop,
        )?;
        let baseline = serde_json::to_value(&engine.session)?;
        let persisted = fs::read(paths.data.join("session.json"))?;
        // Deterministic failure also when tests run as root: opening a directory as
        // the temporary session file fails without relying on Unix write permissions.
        fs::create_dir(paths.data.join("session.json.tmp"))?;
        for command in [
            Command::Configure {
                settings: DspSettings {
                    gain_db: 12.0,
                    ..Default::default()
                },
            },
            Command::SelectPreset {
                id: "builtin.robot".into(),
            },
            Command::SetControls {
                bypass: Some(true),
                muted: Some(true),
                monitor: Some(true),
                monitor_gain: Some(1.5),
                soundboard_gain: Some(0.3),
            },
            Command::ToggleMute,
        ] {
            assert!(engine.execute(command, &stop).is_err());
            assert_eq!(serde_json::to_value(&engine.session)?, baseline);
            assert_eq!(engine.shared.dsp.load(), engine.session.settings);
            assert!(!engine.shared.bypass.load(Ordering::Relaxed));
            assert!(!engine.shared.muted.load(Ordering::Relaxed));
            assert!(!engine.shared.monitor_enabled.load(Ordering::Relaxed));
            assert_eq!(
                f32::from_bits(engine.shared.monitor_gain.load(Ordering::Relaxed)),
                0.5
            );
            assert_eq!(
                f32::from_bits(engine.shared.soundboard_gain.load(Ordering::Relaxed)),
                1.0
            );
            assert_eq!(fs::read(paths.data.join("session.json"))?, persisted);
        }
        fs::remove_dir(paths.data.join("session.json.tmp"))?;
        engine.execute(
            Command::SetControls {
                bypass: Some(true),
                muted: Some(true),
                monitor: Some(true),
                monitor_gain: Some(1.5),
                soundboard_gain: Some(0.3),
            },
            &stop,
        )?;
        assert!(engine.shared.bypass.load(Ordering::Relaxed));
        assert!(engine.shared.monitor_enabled.load(Ordering::Relaxed));
        assert_eq!(engine.session.monitor_gain, 1.5);
        drop(engine);
        let restarted = Engine::new(paths.clone())?;
        assert!(restarted.shared.bypass.load(Ordering::Relaxed));
        assert!(!restarted.shared.monitor_enabled.load(Ordering::Relaxed));
        assert_eq!(restarted.session.monitor_gain, 1.5);
        drop(restarted);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }

    #[test]
    fn invalid_controls_and_config_leave_recording_untouched() -> Result<()> {
        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        let stop = AtomicBool::new(false);
        engine.shared.metrics.active.store(true, Ordering::Release);
        let path = paths.data.join("valid.wav");
        engine.execute(
            Command::StartRecording {
                path: path.clone(),
                source: RecordingSource::ProcessedVoice,
            },
            &stop,
        )?;
        for command in [
            Command::SetControls {
                bypass: Some(true),
                muted: Some(true),
                monitor: Some(true),
                monitor_gain: Some(f32::NAN),
                soundboard_gain: None,
            },
            Command::Configure {
                settings: DspSettings {
                    gain_db: f32::INFINITY,
                    ..Default::default()
                },
            },
            Command::Start {
                config: AudioConfig {
                    sample_rate: 0,
                    ..Default::default()
                },
            },
        ] {
            assert!(engine.execute(command, &stop).is_err());
            assert!(engine.worker.recording.load(Ordering::Acquire));
            assert!(engine.shared.metrics.active.load(Ordering::Acquire));
            assert!(!engine.shared.bypass.load(Ordering::Relaxed));
            assert!(!engine.shared.monitor_enabled.load(Ordering::Relaxed));
            assert_eq!(engine.shared.dsp.load(), DspSettings::default());
        }
        engine.shared.recording.push(&[0.1, 0.2]);
        drop(engine);
        assert_eq!(wav_samples(&path)?.len(), 2);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }

    #[test]
    fn desktop_recording_is_stereo_isolated_and_survives_microphone_stop() -> Result<()> {
        let paths = test_paths();
        let mut engine = Engine::new(paths.clone())?;
        let stop = AtomicBool::new(false);
        assert_eq!(
            engine.execute(Command::Status, &stop)?["desktop"]["active"],
            false
        );
        // Fake only the backend-ready flag; no user audio graph is opened by this test.
        engine.desktop_shared.active.store(true, Ordering::Release);
        let path = paths.data.join("desktop.wav");
        engine.execute(
            Command::StartRecording {
                path: path.clone(),
                source: RecordingSource::Desktop,
            },
            &stop,
        )?;
        assert!(
            engine
                .execute(
                    Command::StartRecording {
                        path: paths.data.join("second.wav"),
                        source: RecordingSource::Desktop
                    },
                    &stop
                )
                .is_err()
        );
        assert!(!paths.data.join("second.wav").exists());
        engine.shared.recording.push(&[0.9; 128]);
        engine
            .desktop_shared
            .samples
            .push(&[0.25, -0.5, f32::NAN, f32::INFINITY]);
        engine.execute(Command::Stop, &stop)?;
        let status = engine.execute(Command::Status, &stop)?;
        assert_eq!(status["recording_source"], "desktop");
        assert_eq!(status["desktop"]["active"], true);
        engine.execute(Command::StopDesktopCapture, &stop)?;
        let reader = hound::WavReader::open(&path)?;
        assert_eq!(reader.spec().channels, 2);
        assert_eq!(reader.duration(), 2);
        assert_eq!(wav_samples(&path)?, [8191, -16383, 0, 0]);
        let replay = paths.data.join("desktop-replay.wav");
        assert_eq!(
            engine.execute(
                Command::SaveReplay {
                    path: replay.clone(),
                    seconds: 30,
                    source: RecordingSource::Desktop
                },
                &stop
            )?["frames"],
            2
        );
        assert_eq!(wav_samples(&replay)?, wav_samples(&path)?);
        assert_eq!(
            engine.execute(Command::Status, &stop)?["recording_source"],
            Value::Null
        );
        drop(engine);
        let mut reopened = Engine::new(paths.clone())?;
        assert_eq!(
            reopened.execute(Command::Status, &stop)?["desktop"]["active"],
            false
        );
        drop(reopened);
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }

    #[test]
    fn legacy_record_and_replay_commands_keep_processed_source() -> Result<()> {
        let record: Command = serde_json::from_str(r#"{"op":"start_recording","path":"x.wav"}"#)?;
        assert!(matches!(
            record,
            Command::StartRecording {
                source: RecordingSource::ProcessedVoice,
                ..
            }
        ));
        let replay: Command =
            serde_json::from_str(r#"{"op":"save_replay","path":"x.wav","seconds":30}"#)?;
        assert!(matches!(
            replay,
            Command::SaveReplay {
                source: RecordingSource::ProcessedVoice,
                ..
            }
        ));
        assert!(
            serde_json::from_str::<Command>(
                r#"{"op":"start_recording","path":"x.wav","source":"microphone"}"#
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn recording_size_limit_finalizes_whole_frames_and_keeps_replay() -> Result<()> {
        let paths = test_paths();
        private_directory(&paths.data)?;
        for (source, expected_limit) in [
            (RecordingSource::ProcessedVoice, 2_147_483_629),
            (RecordingSource::Desktop, 1_073_741_814),
        ] {
            let channels = usize::from(source.channels());
            let recording = Arc::new(AtomicBool::new(false));
            let recording_source = Arc::new(AtomicUsize::new(0));
            let error = Arc::new(std::sync::Mutex::new(None));
            let mut capture = CaptureState::new(
                source,
                recording.clone(),
                recording_source.clone(),
                Arc::new(AtomicUsize::new(0)),
                error.clone(),
            );
            assert_eq!(capture.wav_frame_limit(), expected_limit);
            let path = paths.data.join(format!("bounded-{channels}.wav"));
            capture.record(&path)?;
            // Advance the counter without creating a multi-gigabyte test file.
            capture.frame_count = expected_limit - 1;
            let queue = SampleQueue::new(8);
            queue.push(&[0.25; 2][..channels]);
            queue.push(&[0.50; 2][..channels]);
            capture.drain(&queue);
            assert!(!recording.load(Ordering::Acquire));
            assert_eq!(recording_source.load(Ordering::Acquire), 0);
            assert!(capture.writer.is_none());
            assert_eq!(capture.frame_count, expected_limit);
            assert_eq!(wav_samples(&path)?, vec![8191; channels]);
            assert_eq!(capture.replay.len(), 2 * channels);
            let diagnostic = error.lock().unwrap();
            assert!(
                diagnostic
                    .as_ref()
                    .is_some_and(|text| text.contains("WAV size limit"))
            );
        }
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }

    #[test]
    fn recording_finalization_failure_is_visible_and_clears_active_flag() -> Result<()> {
        let paths = test_paths();
        private_directory(&paths.data)?;
        let path = paths.data.join("readonly.wav");
        fs::write(&path, b"original")?;
        let recording = Arc::new(AtomicBool::new(true));
        let error = Arc::new(std::sync::Mutex::new(None));
        let mut capture = CaptureState::new(
            RecordingSource::ProcessedVoice,
            recording.clone(),
            Arc::new(AtomicUsize::new(1)),
            Arc::new(AtomicUsize::new(0)),
            error.clone(),
        );
        // Buffering accepts the header locally; flushing the read-only FD fails.
        capture.writer = Some(hound::WavWriter::new(
            std::io::BufWriter::new(File::open(&path)?),
            hound::WavSpec {
                channels: 1,
                sample_rate: SAMPLE_RATE,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )?);
        assert!(capture.finish(true).is_err());
        assert!(!recording.load(Ordering::Acquire));
        assert!(capture.writer.is_none());
        assert!(error.lock().unwrap().is_some());
        assert_eq!(fs::read(&path)?, b"original");
        assert!(new_recording(&path, 1).is_err());
        fs::remove_dir_all(paths.data.parent().unwrap())?;
        Ok(())
    }
}
