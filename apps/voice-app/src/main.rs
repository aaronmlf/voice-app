#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use anyhow::{Context, Result, ensure};
use eframe::egui::{self, Color32, RichText, Vec2};
use serde_json::Value;
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::PathBuf;
use std::sync::mpsc;
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use voice_core::{
    AudioConfig, DeviceInfo, DeviceKind, DspSettings, EFFECT_COUNT, EffectKind, EffectOrder,
    GranularMode, RecordingSource, VoiceBlend, VoiceLayer,
};
use voice_engine::{Paths, ServiceHandle, client, protocol::Command};
use voice_library::{
    Board, Clip, MAX_PRESET_IMAGE_BYTES, PRESET_IMAGE_SIDE, Preset, PresetImage, catalog_thumbnail,
};
pub mod art;
#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
enum ShortcutKind {
    Voice,
    Sound,
}

#[cfg(target_os = "linux")]
impl ShortcutKind {
    fn bindings_mut(self, config: &mut shortcuts::Config) -> &mut BTreeMap<String, String> {
        match self {
            Self::Voice => &mut config.voices,
            Self::Sound => &mut config.sounds,
        }
    }

    fn holds_mut(self, config: &mut shortcuts::Config) -> &mut BTreeSet<String> {
        match self {
            Self::Voice => &mut config.hold_voices,
            Self::Sound => &mut config.hold_sounds,
        }
    }

    fn remove(self, config: &mut shortcuts::Config, id: &str) -> bool {
        self.holds_mut(config).remove(id);
        self.bindings_mut(config).remove(id).is_some()
    }
}
#[cfg(target_os = "linux")]
mod desktop;
#[cfg(target_os = "linux")]
mod shortcuts;
use art::Icon;
use std::collections::{BTreeMap, BTreeSet};

const BG: Color32 = Color32::from_rgb(11, 14, 15);
const SIDEBAR: Color32 = Color32::from_rgb(21, 25, 26);
const CARD: Color32 = Color32::from_rgb(26, 31, 32);
const LINE: Color32 = Color32::from_rgb(44, 51, 53);
const ACCENT: Color32 = Color32::from_rgb(0, 222, 231);
const TEXT: Color32 = Color32::from_rgb(237, 242, 242);
const MUTED: Color32 = Color32::from_rgb(139, 151, 153);
const PRESET_IMAGE_CACHE_SIZE: usize = 64;

const MAX_PENDING_PRESET_IMAGES: usize = 4;
const STATUS_POLL_INTERVAL: Duration = Duration::from_millis(400);
const DEVICE_POLL_INTERVAL: Duration = Duration::from_secs(2);
const FAST_REPAINT_INTERVAL: Duration = Duration::from_millis(100);
#[cfg(any(windows, test))]
const WINDOWS_ACTIVE_REPAINT_INTERVAL: Duration = Duration::from_millis(200);

/// Software DX12 rendering is costly even when the displayed state is unchanged.
/// Native input still wakes egui immediately. Pending edits already schedule a
/// 100 ms frame; other background replies can share the 200 ms active cadence.
fn repaint_after_background_reply(ctx: &egui::Context) {
    #[cfg(windows)]
    ctx.request_repaint_after(WINDOWS_ACTIVE_REPAINT_INTERVAL);
    #[cfg(not(windows))]
    ctx.request_repaint();
}

#[cfg(any(windows, test))]
fn windows_repaint_delay(
    status: &Value,
    pending_controls: bool,
    timed_qa: bool,
    next_status_poll: Option<Duration>,
    next_devices_poll: Option<Duration>,
) -> Duration {
    let live = ["audio_running", "audio_connecting", "recording"]
        .into_iter()
        .any(|key| status[key].as_bool().unwrap_or(false))
        || status["desktop"]["active"].as_bool().unwrap_or(false)
        || status["playing"].as_u64().unwrap_or(0) > 0;
    let cadence = if pending_controls || timed_qa {
        FAST_REPAINT_INTERVAL
    } else if live {
        WINDOWS_ACTIVE_REPAINT_INTERVAL
    } else {
        STATUS_POLL_INTERVAL
    };
    [next_status_poll, next_devices_poll]
        .into_iter()
        .flatten()
        .fold(cadence, Duration::min)
        // A pending/full IPC queue can leave a deadline overdue. Retry at the
        // existing fast cadence instead of creating a zero-delay repaint loop.
        .max(FAST_REPAINT_INTERVAL)
}

#[cfg(target_os = "linux")]
type RepaintTarget = Arc<Mutex<Option<egui::Context>>>;

#[cfg(target_os = "linux")]
fn request_repaint(target: &RepaintTarget) {
    let ctx = target.lock().unwrap().clone();
    if let Some(ctx) = ctx {
        repaint_after_background_reply(&ctx);
    }
}

struct CachedPresetImage {
    id: String,
    texture: Option<egui::TextureHandle>,
    has_override: bool,
}

struct PresetImageReply {
    id: String,
    serial: u64,
    image: Result<Option<egui::ColorImage>, String>,
    has_override: bool,
}

/// Decode managed and catalog thumbnails on the command worker rather than a UI frame.
fn read_preset_thumbnail(id: &str, value: &Value) -> Result<Option<egui::ColorImage>> {
    let Some(image) = serde_json::from_value::<Option<PresetImage>>(value.clone())? else {
        let default = match id {
            "builtin.broadcast" => Some(include_bytes!("../artwork/broadcast.png").as_slice()),
            "builtin.monster" => Some(include_bytes!("../artwork/monster.png").as_slice()),
            _ => catalog_thumbnail(id),
        };
        return default.map(decode_preset_thumbnail).transpose();
    };
    let mut bytes = Vec::new();
    File::open(&image.path)?
        .take(MAX_PRESET_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    decode_preset_thumbnail(&bytes).map(Some)
}

fn decode_preset_thumbnail(bytes: &[u8]) -> Result<egui::ColorImage> {
    ensure!(
        bytes.len() <= MAX_PRESET_IMAGE_BYTES as usize,
        "miniatura excede 300 KiB"
    );
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(PRESET_IMAGE_SIDE);
    limits.max_image_height = Some(PRESET_IMAGE_SIDE);
    limits.max_alloc = Some(1024 * 1024);
    reader.limits(limits);
    let image = reader.decode()?.into_rgba8();
    ensure!(
        image.dimensions() == (PRESET_IMAGE_SIDE, PRESET_IMAGE_SIDE),
        "miniatura deve ter 256×256 pixels"
    );
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [PRESET_IMAGE_SIDE as usize, PRESET_IMAGE_SIDE as usize],
        image.as_raw(),
    ))
}

#[cfg(test)]
mod preset_thumbnail_tests {
    use super::*;

    #[test]
    fn catalog_portraits_decode_and_builtin_voices_can_use_the_vector_default() -> Result<()> {
        for id in [
            "custom.fiction.espectro",
            "builtin.monster",
            "builtin.broadcast",
        ] {
            let portrait = read_preset_thumbnail(id, &Value::Null)?
                .with_context(|| format!("missing portrait for {id}"))?;
            assert_eq!(portrait.size, [256, 256]);
            assert!(portrait.pixels.iter().any(|pixel| pixel.a() != 0));
        }
        assert!(read_preset_thumbnail("builtin.clean", &Value::Null)?.is_none());
        assert!(read_preset_thumbnail("custom.unknown", &Value::Null)?.is_none());
        Ok(())
    }

    #[test]
    fn personal_image_overrides_the_builtin_portrait() -> Result<()> {
        let id = "builtin.broadcast";
        let default = read_preset_thumbnail(id, &Value::Null)?.context("missing broadcast")?;
        let monster =
            read_preset_thumbnail("builtin.monster", &Value::Null)?.context("missing monster")?;
        let personal_image = serde_json::json!({
            "preset_id": id,
            "path": PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("artwork/monster.png")
        });
        let chosen = read_preset_thumbnail(id, &personal_image)?.context("missing override")?;
        assert!(chosen.pixels == monster.pixels);
        assert!(chosen.pixels != default.pixels);
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Voices,
    Soundboard,
    Lab,
    Recorder,
    Settings,
}
impl Page {
    fn title(self) -> &'static str {
        match self {
            Self::Voices => "Vozes",
            Self::Soundboard => "Soundboard",
            Self::Lab => "Laboratório de voz",
            Self::Recorder => "Gravador",
            Self::Settings => "Configurações",
        }
    }
}
#[derive(Clone, Copy)]
enum Tag {
    Status,
    Devices,
    Presets,
    Boards,
    Clips,
    #[cfg(target_os = "linux")]
    ShortcutClips,
    Action,
    AudioStart,
    MonitorGain,
    Configure,
    DesktopCapture,
    RemoveClip,
    ClipOptions,
    #[cfg(target_os = "linux")]
    LeavePauseMode,
    PresetImage(u64),
}
struct Reply {
    tag: Tag,
    value: Result<Value, String>,
    refresh_library: bool,
    preset_image: Option<PresetImageReply>,
    changed_preset_image: Option<String>,
}

struct ClipList {
    board_id: String,
    clips: Vec<Clip>,
    requested_board: Option<String>,
    needs_refresh: bool,
}

impl ClipList {
    fn new(board_id: String) -> Self {
        Self {
            board_id,
            clips: Vec::new(),
            requested_board: None,
            needs_refresh: true,
        }
    }

    fn select_board(&mut self, board_id: String) {
        if self.board_id != board_id {
            self.board_id = board_id;
            self.clips.clear();
        }
        self.needs_refresh = true;
    }

    fn request(&mut self, tx: &mpsc::SyncSender<(Tag, Command)>, tag: Tag) {
        if self.needs_refresh && self.requested_board.is_none() {
            let board_id = self.board_id.clone();
            let command = Command::Clips {
                board_id: board_id.clone(),
            };
            if tx.try_send((tag, command)).is_ok() {
                self.requested_board = Some(board_id);
                self.needs_refresh = false;
            }
        }
    }

    fn finish(&mut self, clips: Option<Vec<Clip>>) -> bool {
        if self.requested_board.take().as_ref() != Some(&self.board_id) {
            return false;
        }
        if let Some(clips) = clips {
            self.clips = clips;
        }
        true
    }

    fn loading(&self) -> bool {
        self.needs_refresh || self.requested_board.is_some()
    }
}

#[cfg(test)]
mod clip_list_tests {
    use super::*;

    fn clip(board_id: &str) -> Clip {
        Clip {
            id: format!("clip.{board_id}"),
            board_id: board_id.into(),
            name: board_id.into(),
            path: PathBuf::new(),
            frames: 48_000,
            duration_seconds: 1.,
            mute_mic: false,
            stop_other_sounds: false,
        }
    }

    #[test]
    fn switching_boards_discards_old_replies_and_retries_a_full_queue() {
        let (tx, rx) = mpsc::sync_channel(1);
        let mut list = ClipList::new("first".into());
        list.request(&tx, Tag::Clips);
        assert!(
            matches!(rx.try_recv(), Ok((Tag::Clips, Command::Clips { board_id })) if board_id == "first")
        );
        assert!(list.finish(Some(vec![clip("first")])));

        list.select_board("first".into());
        list.request(&tx, Tag::Clips);
        assert!(
            matches!(rx.try_recv(), Ok((Tag::Clips, Command::Clips { board_id })) if board_id == "first")
        );
        list.select_board("second".into());
        assert!(list.clips.is_empty());
        assert!(list.loading());
        assert!(!list.finish(Some(vec![clip("first")])));
        assert!(list.clips.is_empty());

        assert!(tx.try_send((Tag::Status, Command::Status)).is_ok());
        list.request(&tx, Tag::Clips);
        assert!(list.loading());
        assert!(matches!(rx.try_recv(), Ok((Tag::Status, Command::Status))));
        list.request(&tx, Tag::Clips);
        assert!(
            matches!(rx.try_recv(), Ok((Tag::Clips, Command::Clips { board_id })) if board_id == "second")
        );
        assert!(list.finish(Some(vec![clip("second")])));
        assert_eq!(list.clips, vec![clip("second")]);
        assert!(!list.loading());
    }
}

struct App {
    _service: Option<ServiceHandle>,
    #[cfg(target_os = "linux")]
    repaint: RepaintTarget,
    #[cfg(target_os = "linux")]
    tray: Option<desktop::Tray>,
    #[cfg(target_os = "linux")]
    tray_window_size: Option<egui::Vec2>,
    #[cfg(target_os = "linux")]
    hide_requested: bool,
    paths: Paths,
    page: Page,
    tx: mpsc::SyncSender<(Tag, Command)>,
    rx: mpsc::Receiver<Reply>,
    last_poll: Instant,
    poll_pending: bool,
    last_devices_poll: Instant,
    devices_pending: bool,
    status: Value,
    presets: Vec<Preset>,
    boards: Vec<Board>,
    soundboard_clips: ClipList,
    #[cfg(target_os = "linux")]
    shortcuts: shortcuts::Shortcuts,
    #[cfg(target_os = "linux")]
    shortcut_clips: ClipList,
    devices: Vec<DeviceInfo>,
    audio_config: AudioConfig,
    audio_config_dirty: bool,
    audio_start_pending: Option<AudioConfig>,
    recorder_source: RecordingSource,
    desktop_output: Option<String>,
    desktop_capture_pending: bool,
    monitor_gain: f32,
    monitor_gain_dirty: bool,
    monitor_gain_pending: bool,
    monitor_gain_dragging: bool,
    monitor_gain_last_edit: Instant,
    settings: DspSettings,
    settings_dirty: bool,
    settings_pending: bool,
    last_edit: Instant,
    new_board: String,
    search: String,
    preset_name: String,
    favorites: BTreeSet<String>,
    voice_filter: u8,
    preset_images: Vec<CachedPresetImage>,
    pending_preset_images: BTreeMap<String, u64>,
    preset_image_serial: u64,
    preset_image_revision: Option<u64>,
    preset_revision: Option<u64>,
    looped: bool,
    overlap: bool,
    notice: Option<(String, bool)>,
    trim_id: Option<String>,
    trim_start: f64,
    trim_end: f64,
    trim_name: String,
    remove_clip_confirmation: Option<(String, String)>,
    remove_clip_pending: Option<String>,
    #[cfg(target_os = "linux")]
    leave_pause_pending: Option<(String, String, bool)>,
    started: Instant,
    smoke_seconds: Option<f32>,
    screenshot: Option<PathBuf>,
    screenshot_requested: bool,
}
fn configure_window(ctx: &egui::Context) {
    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();
    style.visuals = egui::Visuals::dark();
    style.visuals.panel_fill = BG;
    style.visuals.window_fill = CARD;
    style.visuals.override_text_color = Some(TEXT);
    style.visuals.selection.bg_fill = Color32::from_rgb(0, 83, 87);
    style.visuals.selection.stroke = egui::Stroke::new(1.0, ACCENT);
    style.visuals.widgets.inactive.bg_fill = Color32::from_rgb(37, 44, 46);
    style.visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(37, 44, 46);
    style.visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, LINE);
    style.visuals.widgets.hovered.bg_fill = Color32::from_rgb(45, 56, 59);
    style.spacing.item_spacing = Vec2::new(10., 10.);
    style.spacing.button_padding = Vec2::new(12., 8.);
    style
        .text_styles
        .insert(egui::TextStyle::Body, egui::FontId::proportional(15.));
    style
        .text_styles
        .insert(egui::TextStyle::Heading, egui::FontId::proportional(28.));
    ctx.set_theme(egui::Theme::Dark);
    ctx.set_style_of(egui::Theme::Dark, style);
}
impl App {
    fn new(
        cc: &eframe::CreationContext<'_>,
        paths: Paths,
        service: Option<ServiceHandle>,
        smoke_seconds: Option<f32>,
        screenshot: Option<PathBuf>,
        page: Page,
        recorder_source: RecordingSource,
    ) -> Self {
        configure_window(&cc.egui_ctx);
        let (tx, requests) = mpsc::sync_channel::<(Tag, Command)>(32);
        let (replies, rx) = mpsc::sync_channel(8);
        let socket = paths.socket.clone();
        #[cfg(target_os = "linux")]
        let repaint = Arc::new(Mutex::new(Some(cc.egui_ctx.clone())));
        #[cfg(target_os = "linux")]
        let worker_repaint = repaint.clone();
        #[cfg(target_os = "linux")]
        let pause_dispatch = Arc::new(shortcuts::PauseDispatch::default());
        #[cfg(target_os = "linux")]
        let worker_pause = pause_dispatch.clone();
        #[cfg(not(target_os = "linux"))]
        let ctx = cc.egui_ctx.clone();
        std::thread::spawn(move || {
            while let Ok((tag, command)) = requests.recv() {
                let requested_image = match &command {
                    Command::PresetImage { id } => Some(id.clone()),
                    _ => None,
                };
                let changed_preset_image = match &command {
                    Command::SetPresetImage { id, .. } | Command::ClearPresetImage { id } => {
                        Some(id.clone())
                    }
                    _ => None,
                };
                let refresh_library = matches!(
                    &command,
                    Command::SavePreset { .. }
                        | Command::SetPresetOriginal { .. }
                        | Command::ImportPreset { .. }
                        | Command::CreateBoard { .. }
                        | Command::ImportClip { .. }
                        | Command::TrimClip { .. }
                        | Command::RemoveClip { .. }
                );
                #[cfg(target_os = "linux")]
                let value = worker_pause.send(&socket, command, |_| true);
                #[cfg(not(target_os = "linux"))]
                let value = client::send(&socket, command);
                let value = value.map_err(|e| format!("{e:#}"));
                let preset_image = requested_image.and_then(|id| {
                    let Tag::PresetImage(serial) = tag else {
                        return None;
                    };
                    let has_override = value.as_ref().is_ok_and(|value| !value.is_null());
                    let image = value.as_ref().map_err(Clone::clone).and_then(|value| {
                        read_preset_thumbnail(&id, value).map_err(|error| format!("{error:#}"))
                    });
                    Some(PresetImageReply {
                        id,
                        serial,
                        image,
                        has_override,
                    })
                });
                if replies
                    .send(Reply {
                        tag,
                        value,
                        refresh_library,
                        preset_image,
                        changed_preset_image,
                    })
                    .is_err()
                {
                    break;
                }
                #[cfg(target_os = "linux")]
                request_repaint(&worker_repaint);
                #[cfg(not(target_os = "linux"))]
                repaint_after_background_reply(&ctx);
            }
        });
        #[cfg(target_os = "linux")]
        let shortcuts = shortcuts::Shortcuts::new(&paths, repaint.clone(), pause_dispatch);
        let mut app = Self {
            _service: service,
            #[cfg(target_os = "linux")]
            shortcut_clips: ClipList::new(shortcuts.config().board_id),
            #[cfg(target_os = "linux")]
            shortcuts,
            #[cfg(target_os = "linux")]
            repaint,
            #[cfg(target_os = "linux")]
            tray: None,
            #[cfg(target_os = "linux")]
            tray_window_size: None,
            #[cfg(target_os = "linux")]
            hide_requested: false,
            paths,
            page,
            tx,
            rx,
            last_poll: Instant::now(),
            poll_pending: false,
            last_devices_poll: Instant::now(),
            devices_pending: false,
            status: Value::Null,
            presets: Vec::new(),
            boards: Vec::new(),
            soundboard_clips: ClipList::new("default".into()),
            devices: Vec::new(),
            audio_config: AudioConfig::default(),
            audio_config_dirty: false,
            audio_start_pending: None,
            recorder_source,
            desktop_output: None,
            desktop_capture_pending: false,
            monitor_gain: 0.5,
            monitor_gain_dirty: false,
            monitor_gain_pending: false,
            monitor_gain_dragging: false,
            monitor_gain_last_edit: Instant::now(),
            settings: DspSettings::default(),
            settings_dirty: false,
            settings_pending: false,
            last_edit: Instant::now(),
            new_board: String::new(),
            search: String::new(),
            preset_name: String::new(),
            favorites: BTreeSet::new(),
            voice_filter: 0,
            preset_images: Vec::new(),
            pending_preset_images: BTreeMap::new(),
            preset_image_serial: 0,
            preset_image_revision: None,
            preset_revision: None,
            looped: false,
            overlap: true,
            notice: None,
            trim_id: None,
            trim_start: 0.,
            trim_end: 1.,
            trim_name: String::new(),
            remove_clip_confirmation: None,
            remove_clip_pending: None,
            #[cfg(target_os = "linux")]
            leave_pause_pending: None,
            started: Instant::now(),
            smoke_seconds,
            screenshot,
            screenshot_requested: false,
        };
        if let Ok(bytes) = std::fs::read(app.paths.data.join("ui-favorites.json"))
            && let Ok(ids) = serde_json::from_slice(&bytes)
        {
            app.favorites = ids;
        }
        app.request_status();
        app.send(Tag::Presets, Command::Presets);
        app.send(Tag::Boards, Command::Boards);
        app.request_clips();
        app.request_devices();
        app
    }
    fn send(&self, tag: Tag, command: Command) {
        let _ = self.tx.try_send((tag, command));
    }
    fn paint_preset_avatar(&mut self, ui: &egui::Ui, rect: egui::Rect, id: &str, selected: bool) {
        if self.presets.iter().any(|preset| preset.id == id) {
            if let Some(index) = self.preset_images.iter().position(|image| image.id == id) {
                let cached = self.preset_images.remove(index);
                let texture = cached.texture.as_ref().map(egui::TextureHandle::id);
                self.preset_images.push(cached);
                if let Some(texture) = texture {
                    art::paint_custom_avatar(ui.painter(), rect, texture, selected);
                    return;
                }
            } else if ui.is_rect_visible(rect)
                && !self.pending_preset_images.contains_key(id)
                && self.pending_preset_images.len() < MAX_PENDING_PRESET_IMAGES
            {
                self.preset_image_serial = self.preset_image_serial.wrapping_add(1);
                let serial = self.preset_image_serial;
                if self
                    .tx
                    .try_send((
                        Tag::PresetImage(serial),
                        Command::PresetImage { id: id.into() },
                    ))
                    .is_ok()
                {
                    self.pending_preset_images.insert(id.into(), serial);
                }
            }
        }
        art::paint_avatar(ui.painter(), rect, id, selected);
    }
    fn invalidate_preset_image(&mut self, id: &str) {
        self.preset_images.retain(|image| image.id != id);
        // An older response cannot overwrite a freshly changed image.
        self.pending_preset_images.remove(id);
    }
    fn voice_card_menu(&mut self, ui: &mut egui::Ui, preset: &Preset) {
        #[cfg(target_os = "linux")]
        {
            self.shortcut_menu_item(
                ui,
                ShortcutKind::Voice,
                &preset.id,
                voice_name(&preset.id, &preset.name),
            );
            ui.separator();
        }
        self.preset_image_menu(ui, &preset.id);
    }
    #[cfg(target_os = "linux")]
    fn shortcut_menu_item(&mut self, ui: &mut egui::Ui, kind: ShortcutKind, id: &str, name: &str) {
        let saved = self.shortcuts.snapshot();
        let is_sound = matches!(kind, ShortcutKind::Sound);
        if is_sound
            && (self.leave_pause_pending.is_some()
                || self.remove_clip_pending.as_deref() == Some(id))
        {
            ui.label("Alterando o modo de reprodução…");
            return;
        }
        let assigned = match kind {
            ShortcutKind::Voice => saved.voices.contains_key(id),
            ShortcutKind::Sound => saved.sounds.contains_key(id),
        };
        let toggle_binding = ui
            .button(if assigned {
                "Remover atalho individual"
            } else {
                "Adicionar atalho individual"
            })
            .clicked();
        let (mut hold, mode_label, hint) = match kind {
            ShortcutKind::Voice => (
                saved.hold_voices.contains(id),
                "Segurar para usar esta voz",
                "Ao soltar a tecla, a voz anterior volta.",
            ),
            ShortcutKind::Sound => (
                saved.hold_sounds.contains(id),
                "Segurar para repetir",
                "Ao soltar a tecla, só a reprodução iniciada por ela para.",
            ),
        };
        let change_mode = ui
            .checkbox(&mut hold, mode_label)
            .on_hover_text(hint)
            .changed();
        if is_sound {
            let mut pausable = saved.pause_sounds.contains(id);
            let change_pause = ui
                .checkbox(&mut pausable, "Tocar / pausar")
                .on_hover_text(
                    "O botão e o atalho alternam entre tocar, pausar e retomar do mesmo ponto.",
                )
                .changed();
            if change_pause || (change_mode && hold && pausable) {
                ui.close();
                if change_pause && pausable {
                    let mut config = (*saved).clone();
                    config.hold_sounds.remove(id);
                    config.pause_sounds.insert(id.into());
                    self.notice = self
                        .shortcuts
                        .save(config)
                        .err()
                        .map(|e| (format!("{e:#}"), true));
                } else {
                    self.shortcuts.pause_dispatch.changing(Some(id.into()));
                    match self.tx.try_send((
                        Tag::LeavePauseMode,
                        Command::StopPausableSound { id: id.into() },
                    )) {
                        Ok(()) => {
                            self.leave_pause_pending =
                                Some((id.into(), name.into(), change_mode && hold))
                        }
                        Err(e) => {
                            self.shortcuts.pause_dispatch.changing(None);
                            self.notice = Some((format!("O serviço está ocupado: {e}"), true));
                        }
                    }
                }
                return;
            }
        }
        if !toggle_binding && !change_mode {
            return;
        }
        ui.close();
        let mut config = (*saved).clone();
        let removing = toggle_binding && assigned;
        if removing {
            kind.remove(&mut config, id);
        } else {
            kind.bindings_mut(&mut config)
                .insert(id.into(), name.into());
            if change_mode {
                let holds = kind.holds_mut(&mut config);
                if hold {
                    holds.insert(id.into());
                } else {
                    holds.remove(id);
                }
            }
        }
        self.notice = Some(match self.shortcuts.save(config) {
            Err(error) => (format!("{error:#}"), true),
            Ok(()) if removing => (format!("Atalho removido de {name}."), false),
            Ok(()) if !saved.enabled => (
                format!(
                    "Atalho de {name} salvo. Ative os atalhos em Configurações → Atalhos globais."
                ),
                false,
            ),
            Ok(()) if assigned && change_mode => (
                match (kind, hold) {
                    (ShortcutKind::Voice, true) => {
                        format!("{name} ficará ativa enquanto você segurar a tecla.")
                    }
                    (ShortcutKind::Voice, false) => format!("Um toque selecionará {name}."),
                    (ShortcutKind::Sound, true) => {
                        format!("{name} vai se repetir enquanto você segurar a tecla.")
                    }
                    (ShortcutKind::Sound, false) => format!("Um toque reproduzirá {name} uma vez."),
                },
                false,
            ),
            Ok(()) => (
                format!(
                    "Defina as teclas para {name} no diálogo do KDE ou em Configurações do Sistema → Atalhos → Voice App."
                ),
                false,
            ),
        });
    }
    fn preset_image_menu(&mut self, ui: &mut egui::Ui, id: &str) {
        let has_override = self
            .preset_images
            .iter()
            .any(|image| image.id == id && image.has_override);
        if ui
            .button(if has_override {
                "Trocar imagem…"
            } else {
                "Escolher imagem…"
            })
            .clicked()
        {
            ui.close();
            if let Some(path) = rfd::FileDialog::new()
                .set_title("Imagem do preset")
                .add_filter("Imagem", &["png", "jpg", "jpeg", "webp"])
                .pick_file()
            {
                self.action(Command::SetPresetImage {
                    id: id.into(),
                    path,
                });
            }
        }
        if ui
            .add_enabled(has_override, egui::Button::new("Restaurar imagem padrão"))
            .clicked()
        {
            self.action(Command::ClearPresetImage { id: id.into() });
            ui.close();
        }
    }
    fn action(&mut self, command: Command) {
        let configure = matches!(&command, Command::Configure { .. });
        let removed_clip = match &command {
            Command::RemoveClip { id } => {
                if self.remove_clip_pending.is_some() {
                    return;
                }
                Some(id.clone())
            }
            _ => None,
        };
        let desktop = matches!(
            &command,
            Command::StartDesktopCapture { .. } | Command::StopDesktopCapture
        );
        if desktop && self.desktop_capture_pending {
            return;
        }
        let config = match &command {
            Command::Start { config } => {
                if self.audio_start_pending.is_some() {
                    return;
                }
                Some(config.clone())
            }
            _ => None,
        };
        let tag = if configure {
            Tag::Configure
        } else if config.is_some() {
            Tag::AudioStart
        } else if desktop {
            Tag::DesktopCapture
        } else if removed_clip.is_some() {
            Tag::RemoveClip
        } else if matches!(
            &command,
            Command::SetClipMuteMic { .. } | Command::SetClipStopOtherSounds { .. }
        ) {
            Tag::ClipOptions
        } else {
            Tag::Action
        };
        if let Err(e) = self.tx.try_send((tag, command)) {
            if configure {
                self.settings_dirty = true;
                self.last_edit = Instant::now();
            }
            self.notice = Some((format!("O serviço está ocupado: {e}"), true));
        } else if configure {
            self.settings_pending = true;
        } else if let Some(config) = config {
            self.audio_start_pending = Some(config);
        } else if desktop {
            self.desktop_capture_pending = true;
        } else if let Some(id) = removed_clip {
            self.remove_clip_pending = Some(id);
        }
    }
    fn refresh_library(&mut self) {
        self.send(Tag::Presets, Command::Presets);
        self.send(Tag::Boards, Command::Boards);
        self.soundboard_clips.needs_refresh = true;
        #[cfg(target_os = "linux")]
        {
            self.shortcut_clips.needs_refresh = true;
        }
        self.request_clips();
    }
    fn request_clips(&mut self) {
        self.soundboard_clips.request(&self.tx, Tag::Clips);
        #[cfg(target_os = "linux")]
        self.shortcut_clips.request(&self.tx, Tag::ShortcutClips);
    }
    fn request_status(&mut self) {
        if !self.poll_pending && self.tx.try_send((Tag::Status, Command::Status)).is_ok() {
            self.poll_pending = true;
            self.last_poll = Instant::now();
        }
    }
    fn request_devices(&mut self) {
        if !self.devices_pending && self.tx.try_send((Tag::Devices, Command::Devices)).is_ok() {
            self.devices_pending = true;
            self.last_devices_poll = Instant::now();
        }
    }
    fn audio_requested(&self) -> bool {
        self.status["audio_requested"]
            .as_bool()
            .unwrap_or(self.running())
            || self.audio_start_pending.is_some()
    }
    fn virtual_microphone(&self) -> bool {
        self.status["capabilities"]["virtual_microphone"]
            .as_bool()
            .unwrap_or(voice_engine::VIRTUAL_MICROPHONE)
    }
    fn connection_label(&self) -> &'static str {
        if self.status.is_null() {
            "Carregando áudio…"
        } else if self.running() {
            "Áudio conectado"
        } else if self.audio_start_pending.is_some()
            || self.status["audio_connecting"].as_bool().unwrap_or(false)
        {
            "Conectando áudio…"
        } else if self.audio_requested() {
            "Aguardando dispositivos…"
        } else {
            "Áudio desconectado"
        }
    }
    fn route_description(&self) -> String {
        let input = device_selection_label(
            &self.devices,
            DeviceKind::Input,
            self.status["config"]["input_device"].as_str(),
            self.status["resolved_config"]["input_device"].as_str(),
        );
        let output = device_selection_label(
            &self.devices,
            DeviceKind::Output,
            self.status["config"]["output_device"].as_str(),
            self.status["resolved_config"]["output_device"].as_str(),
        );
        format!("Microfone: {input}\nFones: {output}")
    }
    fn monitor_volume(&mut self, ui: &mut egui::Ui, compact: bool) {
        let mut percent = self.monitor_gain * 100.;
        let response = ui
            .scope(|ui| {
                ui.spacing_mut().item_spacing.x = 4.;
                ui.spacing_mut().slider_width = if compact {
                    66.
                } else {
                    (ui.available_width() - 75.).max(100.)
                };
                ui.add(
                    egui::Slider::new(&mut percent, 0.0..=200.)
                        .fixed_decimals(0)
                        .suffix("%"),
                )
                .on_hover_text(
                    "Volume de Ouvir-me nos fones. Não altera a gravação nem o envio ao microfone virtual.",
                )
            })
            .inner;
        self.monitor_gain_dragging |= response.dragged();
        if response.changed() {
            self.monitor_gain = percent / 100.;
            self.monitor_gain_dirty = true;
            self.monitor_gain_last_edit = Instant::now();
        }
    }
    fn flush_monitor_volume(&mut self) {
        if self.monitor_gain_dirty
            && !self.monitor_gain_pending
            && !self.monitor_gain_dragging
            && self.monitor_gain_last_edit.elapsed() >= Duration::from_millis(180)
        {
            let command = control(None, None, None, Some(self.monitor_gain), None);
            match self.tx.try_send((Tag::MonitorGain, command)) {
                Ok(()) => {
                    self.monitor_gain_dirty = false;
                    self.monitor_gain_pending = true;
                }
                Err(e) => {
                    self.monitor_gain_last_edit = Instant::now();
                    self.notice = Some((format!("O serviço está ocupado: {e}"), true));
                }
            }
        }
    }
    fn selected_id(&self) -> &str {
        self.status["selected_preset"].as_str().unwrap_or(
            if self.settings == DspSettings::default() {
                "builtin.clean"
            } else {
                "custom.current"
            },
        )
    }
    fn running(&self) -> bool {
        self.status["audio_running"].as_bool().unwrap_or(false)
    }
    fn update_replies(&mut self, ctx: &egui::Context) {
        while let Ok(reply) = self.rx.try_recv() {
            if let Some(image) = reply.preset_image {
                if self.pending_preset_images.get(&image.id) == Some(&image.serial) {
                    self.pending_preset_images.remove(&image.id);
                    let serial = image.serial;
                    let texture = match image.image {
                        Ok(image) => image.map(|image| {
                            ctx.load_texture(
                                format!("preset-image-{serial}"),
                                image,
                                egui::TextureOptions::LINEAR,
                            )
                        }),
                        Err(error) => {
                            self.notice = Some((
                                format!("Não foi possível carregar a imagem: {error}"),
                                true,
                            ));
                            None
                        }
                    };
                    self.preset_images.retain(|cached| cached.id != image.id);
                    if self.preset_images.len() == PRESET_IMAGE_CACHE_SIZE {
                        self.preset_images.remove(0);
                    }
                    self.preset_images.push(CachedPresetImage {
                        id: image.id,
                        texture,
                        has_override: image.has_override,
                    });
                }
                continue;
            }
            if reply.value.is_ok()
                && let Some(id) = &reply.changed_preset_image
            {
                self.invalidate_preset_image(id);
            }
            match reply.value {
                Err(message) => {
                    if matches!(reply.tag, Tag::Clips) && !self.soundboard_clips.finish(None) {
                        continue;
                    }
                    #[cfg(target_os = "linux")]
                    if matches!(reply.tag, Tag::ShortcutClips) && !self.shortcut_clips.finish(None)
                    {
                        continue;
                    }
                    if matches!(reply.tag, Tag::Status) {
                        self.poll_pending = false;
                    }
                    if matches!(reply.tag, Tag::Devices) {
                        self.devices_pending = false;
                        continue;
                    }
                    if matches!(reply.tag, Tag::AudioStart) {
                        self.audio_start_pending = None;
                    }
                    if matches!(reply.tag, Tag::DesktopCapture) {
                        self.desktop_capture_pending = false;
                        self.request_status();
                    }
                    if matches!(reply.tag, Tag::RemoveClip) {
                        self.remove_clip_pending = None;
                    }
                    #[cfg(target_os = "linux")]
                    if matches!(reply.tag, Tag::LeavePauseMode) {
                        self.leave_pause_pending = None;
                        self.shortcuts.pause_dispatch.changing(None);
                        self.request_status();
                    }
                    if matches!(reply.tag, Tag::Configure) {
                        self.settings_pending = false;
                        if !self.settings_dirty
                            && let Ok(settings) =
                                serde_json::from_value(self.status["settings"].clone())
                        {
                            self.settings = settings;
                        }
                    }
                    if matches!(reply.tag, Tag::MonitorGain) {
                        self.monitor_gain_pending = false;
                        if !self.monitor_gain_dirty {
                            self.monitor_gain =
                                self.status["monitor_gain"].as_f64().unwrap_or(0.5) as f32;
                        }
                    }
                    self.notice = Some((message, true));
                }
                Ok(value) => match reply.tag {
                    Tag::Status => {
                        self.poll_pending = false;
                        if let Some(revision) = value["preset_revision"].as_u64() {
                            if self.preset_revision.is_some_and(|old| old != revision) {
                                self.send(Tag::Presets, Command::Presets);
                            }
                            self.preset_revision = Some(revision);
                        }
                        if let Some(revision) = value["preset_image_revision"].as_u64() {
                            if self
                                .preset_image_revision
                                .is_some_and(|old| old != revision)
                            {
                                self.preset_images.clear();
                                self.pending_preset_images.clear();
                            }
                            self.preset_image_revision = Some(revision);
                        }
                        if !self.settings_dirty
                            && !self.settings_pending
                            && let Ok(v) = serde_json::from_value(value["settings"].clone())
                        {
                            self.settings = v;
                        }
                        if !self.audio_config_dirty
                            && self.audio_start_pending.is_none()
                            && let Ok(v) = serde_json::from_value(value["config"].clone())
                        {
                            self.audio_config = v;
                        }
                        if !self.monitor_gain_dirty
                            && !self.monitor_gain_pending
                            && !self.monitor_gain_dragging
                        {
                            self.monitor_gain =
                                value["monitor_gain"].as_f64().unwrap_or(0.5) as f32;
                        }
                        if value["recording"].as_bool().unwrap_or(false)
                            && let Ok(source) =
                                serde_json::from_value(value["recording_source"].clone())
                        {
                            self.recorder_source = source;
                        }
                        if value["desktop"]["active"].as_bool().unwrap_or(false)
                            && let Some(output) = value["desktop"]["output_device"].as_str()
                        {
                            self.desktop_output = Some(output.into());
                        }
                        if value["last_audio_error"] != self.status["last_audio_error"]
                            && let Some(error) = value["last_audio_error"].as_str()
                        {
                            self.notice = Some((error.into(), true));
                        } else if value["last_audio_error"].is_null()
                            && self.status["last_audio_error"]
                                .as_str()
                                .is_some_and(|error| {
                                    self.notice
                                        .as_ref()
                                        .is_some_and(|(message, _)| message == error)
                                })
                        {
                            self.notice = None;
                        }
                        self.status = value;
                    }
                    Tag::Devices => {
                        self.devices_pending = false;
                        if let Ok(v) = serde_json::from_value(value) {
                            self.devices = v;
                        }
                    }
                    Tag::Presets => {
                        if let Ok(v) = serde_json::from_value(value) {
                            self.presets = v;
                        }
                    }
                    Tag::Boards => {
                        if let Ok(v) = serde_json::from_value(value) {
                            self.boards = v;
                        }
                    }
                    #[cfg(target_os = "linux")]
                    Tag::ShortcutClips => {
                        self.shortcut_clips
                            .finish(serde_json::from_value(value).ok());
                    }
                    Tag::Clips => {
                        self.soundboard_clips
                            .finish(serde_json::from_value(value).ok());
                    }
                    Tag::ClipOptions => match serde_json::from_value::<Clip>(value) {
                        Ok(updated) => {
                            if let Some(clip) = self
                                .soundboard_clips
                                .clips
                                .iter_mut()
                                .find(|clip| clip.id == updated.id)
                            {
                                *clip = updated;
                            }
                            self.notice = None;
                        }
                        Err(error) => {
                            self.notice = Some((
                                format!("Resposta inválida ao atualizar o som: {error}"),
                                true,
                            ));
                            self.soundboard_clips.needs_refresh = true;
                        }
                    },
                    Tag::PresetImage(_) => {}
                    Tag::MonitorGain => {
                        self.monitor_gain_pending = false;
                        self.request_status();
                    }
                    Tag::Configure => {
                        self.settings_pending = false;
                        self.notice = None;
                        self.request_status();
                    }
                    Tag::DesktopCapture => {
                        self.desktop_capture_pending = false;
                        self.notice = None;
                        self.request_status();
                    }
                    #[cfg(target_os = "linux")]
                    Tag::LeavePauseMode => {
                        if let Some((id, name, hold)) = self.leave_pause_pending.take() {
                            let mut config = self.shortcuts.config();
                            config.pause_sounds.remove(&id);
                            if hold {
                                config.sounds.insert(id.clone(), name);
                                config.hold_sounds.insert(id);
                            }
                            self.notice = self
                                .shortcuts
                                .save(config)
                                .err()
                                .map(|e| (format!("{e:#}"), true));
                        }
                        self.shortcuts.pause_dispatch.changing(None);
                        self.request_status();
                    }
                    Tag::RemoveClip => {
                        let requested = self.remove_clip_pending.take();
                        if value["removed"].as_bool() == Some(true)
                            && value["id"].as_str() == requested.as_deref()
                            && let Some(id) = requested
                        {
                            self.soundboard_clips.clips.retain(|clip| clip.id != id);
                            if self.trim_id.as_deref() == Some(id.as_str()) {
                                self.trim_id = None;
                                self.trim_name.clear();
                                self.trim_start = 0.;
                                self.trim_end = 1.;
                            }
                            self.notice = None;
                            #[cfg(target_os = "linux")]
                            {
                                self.shortcut_clips.clips.retain(|clip| clip.id != id);
                                let mut config = self.shortcuts.config();
                                let individual = ShortcutKind::Sound.remove(&mut config, &id);
                                let pausable = config.pause_sounds.remove(&id);
                                let general = config.clip_id.as_ref() == Some(&id);
                                if general {
                                    config.clip_id = None;
                                }
                                if (individual || general || pausable)
                                    && let Err(error) = self.shortcuts.save(config)
                                {
                                    self.notice = Some((
                                        format!(
                                            "Som removido. Falha ao atualizar os atalhos: {error:#}"
                                        ),
                                        true,
                                    ));
                                }
                            }
                            self.request_status();
                            if reply.refresh_library {
                                self.refresh_library();
                            }
                        } else {
                            self.notice = Some((
                                "O serviço não confirmou a remoção do som. Atualize o painel antes de tentar novamente.".into(),
                                true,
                            ));
                        }
                    }
                    Tag::Action | Tag::AudioStart => {
                        if matches!(reply.tag, Tag::AudioStart)
                            && let Some(applied) = self.audio_start_pending.take()
                            && same_audio_config(&self.audio_config, &applied)
                        {
                            self.audio_config_dirty = false;
                        }
                        self.notice = None;
                        self.request_status();
                        if reply.refresh_library {
                            self.refresh_library();
                        }
                    }
                },
            }
        }
    }
    fn sidebar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("rail")
            .exact_size(66.)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(SIDEBAR)
                    .inner_margin(egui::Margin::symmetric(10, 16)),
            )
            .show(ui, |ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::new(44., 42.), egui::Sense::hover());
                art::paint_icon(ui.painter(), rect.shrink(6.), Icon::Wave, ACCENT);
                ui.add_space(20.);
                for (page, icon) in [
                    (Page::Voices, Icon::Mic),
                    (Page::Soundboard, Icon::Grid),
                    (Page::Lab, Icon::Flask),
                    (Page::Recorder, Icon::Record),
                ] {
                    if icon_button(ui, icon, self.page == page, page.title()).clicked() {
                        self.page = page;
                    }
                    ui.add_space(7.);
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                    if icon_button(
                        ui,
                        Icon::Settings,
                        self.page == Page::Settings,
                        "Configurações",
                    )
                    .clicked()
                    {
                        self.page = Page::Settings;
                    }
                });
            });
        if matches!(self.page, Page::Voices | Page::Soundboard) {
            egui::Panel::left("library_navigation")
                .exact_size(186.)
                .resizable(false)
                .frame(
                    egui::Frame::new()
                        .fill(Color32::from_rgb(18, 22, 23))
                        .inner_margin(egui::Margin::symmetric(14, 22)),
                )
                .show(ui, |ui| {
                    ui.label(RichText::new("voice app").size(20.).strong());
                    ui.add_space(28.);
                    ui.label(RichText::new("BIBLIOTECA").size(10.).color(MUTED));
                    ui.add_space(5.);
                    if self.page == Page::Voices {
                        for (index, label, count) in [
                            (0, "Todas as vozes", self.presets.len()),
                            (
                                3,
                                "Vozes originais",
                                self.presets.iter().filter(|p| p.is_original()).count(),
                            ),
                            (1, "Favoritas", self.favorites.len()),
                            (
                                2,
                                "Minhas vozes",
                                self.presets.iter().filter(|p| !p.is_original()).count(),
                            ),
                        ] {
                            let active = self.voice_filter == index;
                            let text = format!("{label}   {count}");
                            if ui
                                .add_sized(
                                    [156., 37.],
                                    egui::Button::new(
                                        RichText::new(text).size(13.).color(if active {
                                            TEXT
                                        } else {
                                            MUTED
                                        }),
                                    )
                                    .fill(if active {
                                        Color32::from_rgb(35, 43, 45)
                                    } else {
                                        Color32::TRANSPARENT
                                    })
                                    .stroke(egui::Stroke::NONE),
                                )
                                .clicked()
                            {
                                self.voice_filter = index;
                            }
                        }
                        ui.add_space(23.);
                        ui.separator();
                        ui.add_space(14.);
                        if ui
                            .add_sized([156., 34.], egui::Button::new("+  Criar voz"))
                            .clicked()
                        {
                            self.page = Page::Lab;
                        }
                        if ui
                            .add_sized([156., 34.], egui::Button::new("Importar preset"))
                            .clicked()
                            && let Some(path) = rfd::FileDialog::new()
                                .add_filter("Preset JSON", &["json"])
                                .pick_file()
                        {
                            self.action(Command::ImportPreset { path });
                        }
                    } else {
                        for board in self.boards.clone() {
                            let active = self.soundboard_clips.board_id == board.id;
                            if ui
                                .add_sized(
                                    [156., 37.],
                                    egui::Button::new(
                                        RichText::new(if board.id == "default" {
                                            "Meu soundboard"
                                        } else {
                                            &board.name
                                        })
                                        .size(13.)
                                        .color(if active { TEXT } else { MUTED }),
                                    )
                                    .fill(if active {
                                        Color32::from_rgb(35, 43, 45)
                                    } else {
                                        Color32::TRANSPARENT
                                    })
                                    .stroke(egui::Stroke::NONE),
                                )
                                .clicked()
                            {
                                self.soundboard_clips.select_board(board.id);
                                self.request_clips();
                            }
                        }
                        ui.add_space(16.);
                        ui.collapsing("Novo painel", |ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.new_board)
                                    .hint_text("Nome")
                                    .desired_width(140.),
                            );
                            if ui
                                .add_enabled(
                                    !self.new_board.trim().is_empty(),
                                    egui::Button::new("Criar"),
                                )
                                .clicked()
                            {
                                let name = std::mem::take(&mut self.new_board);
                                self.action(Command::CreateBoard { name });
                            }
                        });
                    }
                });
        }
    }
    fn footer(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("master")
            .exact_size(82.)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(24, 29, 30))
                    .inner_margin(egui::Margin::symmetric(20, 14)),
            )
            .show(ui, |ui| {
                let compact = ui.available_width() < 900.;
                ui.horizontal(|ui| {
                    let selected = self.selected_id().to_owned();
                    let name = self
                        .presets
                        .iter()
                        .find(|p| p.id == selected)
                        .map(|p| voice_name(&p.id, &p.name))
                        .unwrap_or(if selected == "builtin.clean" {
                            "Natural"
                        } else {
                            "Personalizada"
                        })
                        .to_owned();
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(48.), egui::Sense::hover());
                    self.paint_preset_avatar(ui, rect, &selected, true);
                    ui.allocate_ui_with_layout(
                        Vec2::new(if compact { 128. } else { 160. }, 48.),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.add(
                                egui::Label::new(RichText::new(&name).size(14.).strong())
                                    .truncate(),
                            )
                            .on_hover_text(&name);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(self.connection_label())
                                        .size(11.)
                                        .color(if self.running() { ACCENT } else { MUTED }),
                                )
                                .truncate(),
                            )
                            .on_hover_text(self.route_description());
                        },
                    );
                    ui.add_space(10.);
                    ui.separator();
                    let mut transform = !self.status["bypass"].as_bool().unwrap_or(false);
                    let mut monitor = self.status["monitor"].as_bool().unwrap_or(false);
                    let muted = self.status["muted"].as_bool().unwrap_or(false);
                    let muted_by_sound = self.status["soundboard_mutes_mic"].as_bool().unwrap_or(false);
                    if switch(ui, &mut transform, "Modificar voz") {
                        self.action(control(Some(!transform), None, None, None, None));
                    }
                    if switch(ui, &mut monitor, "Ouvir-me") {
                        self.action(control(None, None, Some(monitor), None, None));
                    }
                    self.monitor_volume(ui, true);
                    let mic_action = match (muted, muted_by_sound) {
                        (false, true) => "Microfone silenciado pelo som. Clique para manter o microfone silenciado depois.",
                        (true, true) => "Reativar microfone quando o som terminar",
                        (true, false) => "Ativar microfone",
                        (false, false) => "Silenciar microfone",
                    };
                    let mic_button = icon_button(ui, Icon::Mic, muted || muted_by_sound, mic_action);
                    mic_button.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, mic_action));
                    if mic_button.clicked() {
                        self.action(Command::ToggleMute);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icon_button(ui, Icon::Stop, false, "Parar todos os sons").clicked() {
                            self.action(Command::StopSounds);
                        }
                        if !compact {
                            let peak =
                                self.status["metrics"]["output_peak"].as_f64().unwrap_or(0.) as f32;
                            let (rect, _) =
                                ui.allocate_exact_size(Vec2::new(90., 20.), egui::Sense::hover());
                            for i in 0..18 {
                                let x = rect.left() + i as f32 * 5.;
                                let on = self.running() && peak > i as f32 / 18.;
                                ui.painter().rect_filled(
                                    egui::Rect::from_min_size(
                                        egui::pos2(x, rect.top() + 4.),
                                        Vec2::new(3., 12.),
                                    ),
                                    1.,
                                    if on {
                                        ACCENT
                                    } else {
                                        Color32::from_rgb(49, 59, 60)
                                    },
                                );
                            }
                            ui.label(RichText::new("SAÍDA").size(9.).color(MUTED));
                        }
                    });
                });
            });
    }
    fn inspector(&mut self, ui: &mut egui::Ui) {
        if self.page != Page::Voices {
            return;
        }
        egui::Panel::right("voice_inspector")
            .exact_size(242.)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(18, 22, 23))
                    .inner_margin(egui::Margin::same(22)),
            )
            .show(ui, |ui| {
                ui.label(RichText::new("VOZ SELECIONADA").size(10.).color(MUTED));
                ui.add_space(24.);
                let selected = self.selected_id().to_owned();
                let preset = self.presets.iter().find(|p| p.id == selected).cloned();
                ui.vertical_centered(|ui| {
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(124.), egui::Sense::hover());
                    self.paint_preset_avatar(ui, rect, &selected, true);
                    ui.add_space(10.);
                    ui.label(
                        RichText::new(
                            preset
                                .as_ref()
                                .map(|p| voice_name(&p.id, &p.name))
                                .unwrap_or(if selected == "builtin.clean" {
                                    "Natural"
                                } else {
                                    "Personalizada"
                                }),
                        )
                        .size(22.)
                        .strong(),
                    );
                    if let Some(description) = voice_description(&selected) {
                        ui.label(RichText::new(description).size(12.).color(MUTED));
                    }
                });
                if preset.is_some() {
                    ui.add_space(12.);
                    ui.menu_button("Imagem do preset", |ui| {
                        self.preset_image_menu(ui, &selected)
                    });
                }
                ui.add_space(24.);
                ui.separator();
                ui.add_space(16.);
                ui.label(RichText::new("Ganho da voz").size(12.).color(MUTED));
                let mut gain = self.settings.gain_db;
                if ui
                    .add(egui::Slider::new(&mut gain, -60.0..=24.0).suffix(" dB"))
                    .changed()
                {
                    self.settings.gain_db = gain;
                    self.settings_dirty = true;
                    self.last_edit = Instant::now();
                }
                ui.add_space(14.);
                if ui
                    .add_sized([198., 36.], egui::Button::new("Editar no laboratório"))
                    .clicked()
                {
                    self.page = Page::Lab;
                }
                if ui
                    .add_enabled(
                        preset.is_some(),
                        egui::Button::new(if self.favorites.contains(&selected) {
                            "Remover dos favoritos"
                        } else {
                            "Adicionar aos favoritos"
                        }),
                    )
                    .clicked()
                {
                    self.toggle_favorite(&selected);
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.label(
                        RichText::new(if self.virtual_microphone() {
                            "Entrada do aplicativo de chamada:"
                        } else {
                            "Saída desta versão:"
                        })
                        .size(10.)
                        .color(MUTED),
                    );
                    let capture_label = if self.virtual_microphone() {
                        #[cfg(windows)]
                        {
                            let render =
                                self.status["virtual_microphone"]["render_device"].as_str();
                            self.status["virtual_microphone"]["targets"]
                                .as_array()
                                .and_then(|targets| {
                                    targets
                                        .iter()
                                        .find(|target| target["render_device"].as_str() == render)
                                })
                                .and_then(|target| target["capture_description"].as_str())
                                .unwrap_or("Saída virtual selecionada")
                        }
                        #[cfg(not(windows))]
                        {
                            "Voice App Virtual Microphone"
                        }
                    } else {
                        "Monitoração e gravação locais"
                    };
                    ui.label(RichText::new(capture_label).size(11.));
                    #[cfg(windows)]
                    if self.virtual_microphone() {
                        ui.label(
                            RichText::new(
                                if self.status["virtual_microphone"]["active"]
                                    .as_bool()
                                    .unwrap_or(false)
                                {
                                    "Envio ativo"
                                } else {
                                    "Envio desligado"
                                },
                            )
                            .size(10.)
                            .color(MUTED),
                        );
                    }
                });
            });
    }
    fn header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let search_width = (ui.available_width() - 158.).max(180.);
            if matches!(self.page, Page::Voices | Page::Soundboard) {
                egui::Frame::new()
                    .fill(Color32::from_rgb(26, 32, 33))
                    .corner_radius(18)
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (rect, _) =
                                ui.allocate_exact_size(Vec2::splat(16.), egui::Sense::hover());
                            art::paint_icon(ui.painter(), rect, Icon::Search, MUTED);
                            ui.add(
                                egui::TextEdit::singleline(&mut self.search)
                                    .hint_text(if self.page == Page::Voices {
                                        "Buscar vozes"
                                    } else {
                                        "Buscar sons"
                                    })
                                    .frame(egui::Frame::new())
                                    .desired_width(search_width - 55.),
                            );
                        });
                    });
            } else {
                ui.label(RichText::new(self.page.title()).size(20.).strong());
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let requested = self.audio_requested();
                if ui
                    .add_enabled(
                        !self.status.is_null(),
                        egui::Button::new(
                            RichText::new(if self.running() {
                                "Desconectar"
                            } else if requested {
                                "Cancelar conexão"
                            } else {
                                "Conectar áudio"
                            })
                            .size(12.)
                            .color(if requested { TEXT } else { BG }),
                        )
                        .fill(if requested { CARD } else { ACCENT })
                        .corner_radius(20),
                    )
                    .clicked()
                {
                    if requested {
                        self.action(Command::Stop);
                    } else {
                        self.action(Command::Start {
                            config: self.audio_config.clone(),
                        });
                    }
                }
            });
        });
        ui.add_space(22.);
        if let Some((message, error)) = self.notice.clone() {
            egui::Frame::new()
                .fill(if error {
                    Color32::from_rgb(54, 30, 33)
                } else {
                    CARD
                })
                .inner_margin(egui::Margin::same(10))
                .corner_radius(5)
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(message).size(12.).color(if error {
                            Color32::from_rgb(255, 169, 177)
                        } else {
                            TEXT
                        }));
                        if ui.small_button("×").clicked() {
                            self.notice = None;
                        }
                    });
                });
            ui.add_space(10.);
        }
    }
    fn toggle_favorite(&mut self, id: &str) {
        let mut candidate = self.favorites.clone();
        if !candidate.remove(id) {
            candidate.insert(id.into());
        }
        let result = serde_json::to_vec(&candidate)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| {
                let path = self.paths.data.join("ui-favorites.json");
                voice_engine::persist_private_file(&path, &bytes)
            });
        if let Err(e) = result {
            self.notice = Some((format!("Não foi possível salvar favoritos: {e}"), true));
        } else {
            self.favorites = candidate;
        }
    }
    fn voices(&mut self, ui: &mut egui::Ui) {
        let selected = self.selected_id().to_owned();
        let presets: Vec<_> = self
            .presets
            .iter()
            .filter(|p| {
                let matches_search = format!("{} {}", p.name, voice_name(&p.id, &p.name))
                    .to_lowercase()
                    .contains(&self.search.to_lowercase());
                matches_search
                    && match self.voice_filter {
                        1 => self.favorites.contains(&p.id),
                        2 => !p.is_original(),
                        3 => p.is_original(),
                        _ => true,
                    }
            })
            .cloned()
            .collect();
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(match self.voice_filter {
                    1 => "Favoritas",
                    2 => "Minhas vozes",
                    3 => "Vozes originais",
                    _ => "Todas as vozes",
                })
                .size(20.)
                .strong(),
            );
            ui.label(
                RichText::new(format!("{}", presets.len()))
                    .size(12.)
                    .color(MUTED),
            );
        });
        ui.add_space(24.);
        if presets.is_empty() {
            ui.add_space(40.);
            ui.label(RichText::new("Nenhuma voz nesta seleção.").color(MUTED));
            return;
        }
        let columns = ((ui.available_width() / 132.).floor() as usize).clamp(2, 6);
        let width = (ui.available_width() - (columns - 1) as f32 * 10.) / columns as f32;
        for row in presets.chunks(columns) {
            ui.horizontal_top(|ui| {
                for preset in row {
                    ui.allocate_ui_with_layout(
                        Vec2::new(width, 170.),
                        egui::Layout::top_down(egui::Align::Center),
                        |ui| {
                            let active = selected == preset.id;
                            let (rect, response) =
                                ui.allocate_exact_size(Vec2::splat(108.), egui::Sense::click());
                            self.paint_preset_avatar(ui, rect, &preset.id, active);
                            let response = response
                                .on_hover_text("Selecionar voz")
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                            response.context_menu(|ui| self.voice_card_menu(ui, preset));
                            if response.clicked() {
                                self.settings_dirty = false;
                                self.action(Command::SelectPreset {
                                    id: preset.id.clone(),
                                });
                            }
                            ui.add_space(7.);
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(voice_name(&preset.id, &preset.name))
                                            .size(13.)
                                            .color(if active { ACCENT } else { TEXT }),
                                    )
                                    .frame(false),
                                )
                                .clicked()
                            {
                                self.settings_dirty = false;
                                self.action(Command::SelectPreset {
                                    id: preset.id.clone(),
                                });
                            }
                            ui.allocate_ui_with_layout(
                                Vec2::new(100., 24.),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    let fav = self.favorites.contains(&preset.id);
                                    let (rect, response) = ui.allocate_exact_size(
                                        Vec2::new(24., 18.),
                                        egui::Sense::click(),
                                    );
                                    art::paint_icon(
                                        ui.painter(),
                                        rect.shrink(2.),
                                        Icon::Heart,
                                        if fav {
                                            ACCENT
                                        } else {
                                            Color32::from_rgb(74, 87, 89)
                                        },
                                    );
                                    if response
                                        .on_hover_text(if fav {
                                            "Remover dos favoritos"
                                        } else {
                                            "Favoritar"
                                        })
                                        .clicked()
                                    {
                                        self.toggle_favorite(&preset.id);
                                    }
                                    let label = if cfg!(target_os = "linux") {
                                        "Opções"
                                    } else {
                                        "Imagem"
                                    };
                                    ui.menu_button(label, |ui| self.voice_card_menu(ui, preset));
                                },
                            );
                        },
                    );
                }
            });
            ui.add_space(24.);
        }
    }
    fn soundboard(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(
                    self.boards
                        .iter()
                        .find(|b| b.id == self.soundboard_clips.board_id)
                        .map(|b| {
                            if b.id == "default" {
                                "Meu soundboard"
                            } else {
                                b.name.as_str()
                            }
                        })
                        .unwrap_or("Soundboard"),
                )
                .size(20.)
                .strong(),
            );
            ui.label(
                RichText::new(
                    if self.soundboard_clips.loading() && self.soundboard_clips.clips.is_empty() {
                        "Carregando sons…".to_owned()
                    } else {
                        format!("{} sons", self.soundboard_clips.clips.len())
                    },
                )
                .size(12.)
                .color(MUTED),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("+  Adicionar som").clicked()
                    && let Some(path) = rfd::FileDialog::new()
                        .add_filter("Áudio", &["wav", "mp3", "ogg", "flac"])
                        .pick_file()
                {
                    self.import_clip(path);
                }
            });
        });
        ui.add_space(10.);
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.looped, "Repetir");
            ui.checkbox(&mut self.overlap, "Sobrepor sons");
        });
        ui.add_space(22.);
        let clips: Vec<_> = self
            .soundboard_clips
            .clips
            .iter()
            .filter(|c| c.name.to_lowercase().contains(&self.search.to_lowercase()))
            .cloned()
            .collect();
        let columns = ((ui.available_width() / 152.).floor() as usize).clamp(2, 6);
        let width = (ui.available_width() - (columns - 1) as f32 * 14.) / columns as f32;
        #[cfg(target_os = "linux")]
        let modes = self.shortcuts.snapshot();
        for row in clips.chunks(columns) {
            ui.horizontal_top(|ui| {
                for clip in row {
                    ui.allocate_ui_with_layout(
                        Vec2::new(width, 172.),
                        egui::Layout::top_down(egui::Align::Center),
                        |ui| {
                            #[cfg(target_os = "linux")]
                            let pausable = modes.pause_sounds.contains(&clip.id);
                            #[cfg(not(target_os = "linux"))]
                            let pausable = false;
                            let verb = match (
                                pausable,
                                self.status["sound_playback"][&clip.id].as_str(),
                            ) {
                                (true, Some("playing")) => "Pausar",
                                (true, Some("paused")) => "Retomar",
                                _ => "Tocar",
                            };
                            let (rect, response) = ui.allocate_exact_size(
                                Vec2::new(width.min(144.), 116.),
                                egui::Sense::click(),
                            );
                            let color = Color32::from_rgb(44, 68, 75);
                            ui.painter().rect_filled(
                                rect,
                                10.,
                                if response.hovered() || response.has_focus() {
                                    color
                                } else {
                                    Color32::from_rgb(31, 44, 49)
                                },
                            );
                            if response.has_focus() {
                                ui.painter().rect_stroke(
                                    rect,
                                    10.,
                                    egui::Stroke::new(2., ACCENT),
                                    egui::StrokeKind::Inside,
                                );
                            }
                            if pausable {
                                ui.painter().text(
                                    rect.left_top() + Vec2::new(8., 7.),
                                    egui::Align2::LEFT_TOP,
                                    verb,
                                    egui::FontId::proportional(13.),
                                    TEXT,
                                );
                            }
                            art::paint_icon(
                                ui.painter(),
                                egui::Rect::from_center_size(rect.center(), Vec2::splat(45.)),
                                Icon::Wave,
                                Color32::from_rgb(112, 184, 193),
                            );
                            ui.painter().text(
                                rect.right_bottom() - Vec2::new(8., 8.),
                                egui::Align2::RIGHT_BOTTOM,
                                format!("{:.1}s", clip.duration_seconds),
                                egui::FontId::proportional(10.),
                                MUTED,
                            );
                            response.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::Role::Button,
                                    ui.is_enabled(),
                                    format!("{verb} {}", clip.name),
                                )
                            });
                            if response
                                .clone()
                                .on_hover_text(verb)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.play(&clip.id, false);
                            }
                            response.context_menu(|ui| self.clip_menu(ui, clip));
                            ui.add_space(5.);
                            ui.horizontal(|ui| {
                                ui.add_sized(
                                    Vec2::new((width.min(144.) - 42.).max(20.), 24.),
                                    egui::Label::new(RichText::new(&clip.name).size(13.))
                                        .truncate(),
                                );
                                ui.menu_button("⋮", |ui| self.clip_menu(ui, clip))
                                    .response
                                    .on_hover_text("Opções do som");
                            });
                        },
                    );
                }
            });
            ui.add_space(12.);
        }
        if self.soundboard_clips.clips.is_empty() && !self.soundboard_clips.loading() {
            let (rect, response) =
                ui.allocate_exact_size(Vec2::new(144., 116.), egui::Sense::click());
            ui.painter().rect_filled(rect, 10., CARD);
            ui.painter().rect_stroke(
                rect,
                10.,
                egui::Stroke::new(1., LINE),
                egui::StrokeKind::Inside,
            );
            art::paint_icon(
                ui.painter(),
                egui::Rect::from_center_size(rect.center(), Vec2::splat(28.)),
                Icon::Plus,
                MUTED,
            );
            if response
                .on_hover_text("Importar arquivo de áudio")
                .clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .add_filter("Áudio", &["wav", "mp3", "ogg", "flac"])
                    .pick_file()
            {
                self.import_clip(path);
            }
            ui.add_space(12.);
            ui.label(
                RichText::new("Adicione um som ou arraste um arquivo para este painel.")
                    .size(12.)
                    .color(MUTED),
            );
        }
        if let Some(id) = self.trim_id.clone() {
            egui::Window::new("Cortar áudio")
                .collapsible(false)
                .resizable(false)
                .show(ui.ctx(), |ui| {
                    ui.label("O corte será salvo como um novo som.");
                    ui.add_space(12.);
                    ui.horizontal(|ui| {
                        ui.label("Início (s)");
                        ui.add(egui::DragValue::new(&mut self.trim_start).speed(0.1));
                        ui.label("Fim (s)");
                        ui.add(egui::DragValue::new(&mut self.trim_end).speed(0.1));
                    });
                    ui.text_edit_singleline(&mut self.trim_name);
                    ui.horizontal(|ui| {
                        if ui.button("Salvar corte").clicked() {
                            self.action(Command::TrimClip {
                                id,
                                start_seconds: self.trim_start,
                                end_seconds: self.trim_end,
                                name: self.trim_name.clone(),
                            });
                            self.trim_id = None;
                        }
                        if ui.button("Cancelar").clicked() {
                            self.trim_id = None;
                        }
                    });
                });
        }
    }
    fn clip_menu(&mut self, ui: &mut egui::Ui, clip: &Clip) {
        let mut stop_others = clip.stop_other_sounds;
        if ui.checkbox(&mut stop_others, "Parar os outros sons")
            .on_hover_text("Ao tocar ou retomar este clipe na chamada, os outros clipes em reprodução param. A pré-escuta continua nos fones.")
            .changed()
        {
            self.action(Command::SetClipStopOtherSounds {
                id: clip.id.clone(),
                enabled: stop_others,
            });
            ui.close();
        }
        let mut mute_mic = clip.mute_mic;
        if ui.checkbox(&mut mute_mic, "Silenciar microfone durante o som")
            .on_hover_text("Enquanto este som tocar na chamada, só o microfone será silenciado. O mute manual e a pré-escuta continuam independentes.")
            .changed()
        {
            self.action(Command::SetClipMuteMic { id: clip.id.clone(), enabled: mute_mic });
            ui.close();
        }
        if ui.button("Pré-escutar nos fones").clicked() {
            self.play(&clip.id, true);
            ui.close();
        }
        if ui.button("Cortar áudio").clicked() {
            self.trim_id = Some(clip.id.clone());
            self.trim_start = 0.;
            self.trim_end = clip.duration_seconds;
            self.trim_name = format!("{} — corte", clip.name);
            ui.close();
        }
        #[cfg(target_os = "linux")]
        {
            let board = self.boards.iter().find(|b| b.id == clip.board_id);
            let label = match board {
                Some(board) if board.id == "default" => format!("{} · Meu soundboard", clip.name),
                Some(board) => format!("{} · {}", clip.name, board.name),
                None => clip.name.clone(),
            };
            self.shortcut_menu_item(ui, ShortcutKind::Sound, &clip.id, &label);
        }
        ui.separator();
        if ui
            .add_enabled(
                self.remove_clip_pending.is_none(),
                egui::Button::new("Remover do soundboard"),
            )
            .clicked()
        {
            self.remove_clip_confirmation = Some((clip.id.clone(), clip.name.clone()));
            ui.close();
        }
    }
    fn confirm_clip_removal(&mut self, ctx: &egui::Context) {
        let Some((id, name)) = self.remove_clip_confirmation.clone() else {
            return;
        };
        let mut cancel = false;
        let mut confirm = false;
        let modal = egui::Modal::new(egui::Id::unique("remove-soundboard-clip")).show(ctx, |ui| {
            ui.set_max_width(360.);
            ui.horizontal(|ui| {
                ui.heading("Remover som?");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    cancel = ui.small_button("×").on_hover_text("Cancelar").clicked();
                });
            });
            ui.label(RichText::new(&name).strong());
            ui.label("O som sairá do soundboard. O arquivo de áudio original será mantido.");
            ui.add_space(12.);
            ui.horizontal(|ui| {
                cancel |= ui.button("Cancelar").clicked();
                confirm = ui.button("Remover").clicked();
            });
        });
        if cancel || modal.should_close() {
            self.remove_clip_confirmation = None;
        } else if confirm {
            self.action(Command::RemoveClip { id });
            // Queue failures are reported by action in the main notification area.
            self.remove_clip_confirmation = None;
        }
    }
    fn import_clip(&mut self, path: PathBuf) {
        let name = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        self.action(Command::ImportClip {
            path,
            board_id: self.soundboard_clips.board_id.clone(),
            name,
        });
    }
    fn play(&mut self, id: &str, preview: bool) {
        #[cfg(target_os = "linux")]
        if !preview && self.shortcuts.snapshot().pause_sounds.contains(id) {
            if self
                .leave_pause_pending
                .as_ref()
                .is_none_or(|(changing, _, _)| changing != id)
            {
                self.action(Command::ToggleSoundPause {
                    id: id.into(),
                    looped: self.looped,
                });
            }
            return;
        }
        self.action(Command::Play {
            id: id.into(),
            preview,
            looped: self.looped,
            overlap: self.overlap,
            gain: 1.,
        });
    }
    fn lab(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.preset_name)
                    .hint_text("Nome do preset")
                    .desired_width(240.),
            );
            if ui
                .add_enabled(
                    !self.preset_name.trim().is_empty(),
                    egui::Button::new("Salvar preset"),
                )
                .clicked()
            {
                self.action(Command::SavePreset {
                    id: format!("custom.{}", stamp()),
                    name: self.preset_name.clone(),
                    settings: self.settings,
                });
            }
            if ui.button("Importar").clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .add_filter("Preset JSON", &["json"])
                    .pick_file()
            {
                self.action(Command::ImportPreset { path });
            }
            if ui.button("Exportar").clicked() {
                if let Some(id) = self.status["selected_preset"].as_str().map(str::to_owned) {
                    if let Some(path) = rfd::FileDialog::new().set_file_name("voz.json").save_file()
                    {
                        self.action(Command::ExportPreset { id, path });
                    }
                } else {
                    self.notice = Some(("Selecione um preset antes de exportar.".into(), true));
                }
            }
        });
        let id = self.selected_id().to_owned();
        if self.presets.iter().any(|preset| preset.id == id) {
            ui.add_space(10.);
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(40.), egui::Sense::hover());
                self.paint_preset_avatar(ui, rect, &id, true);
                ui.menu_button("Imagem do preset", |ui| self.preset_image_menu(ui, &id));
            });
        }
        ui.add_space(22.);
        let mut changed = voice_blend_editor(ui, &mut self.settings, &self.presets);
        ui.add_space(18.);
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                Vec2::new(238., 0.),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    changed |= effect_order_editor(
                        ui,
                        &mut self.settings.effect_order,
                        &mut self.settings.effect_mix,
                    );
                },
            );
            ui.add_space(8.);
            let controls_width = ui.available_width().max(280.);
            ui.allocate_ui_with_layout(
                Vec2::new(controls_width, 0.),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.columns(2, |columns| {
                        card().show(&mut columns[0], |ui| {
                            ui.label(RichText::new("VOZ").size(11.).color(ACCENT));
                            ui.add_space(8.);
                            changed |= parameter(
                                ui,
                                "Pitch",
                                &mut self.settings.pitch_semitones,
                                -24.0..=24.0,
                                " st",
                            );
                            changed |= parameter(
                                ui,
                                "Formante",
                                &mut self.settings.formant_semitones,
                                -12.0..=12.0,
                                " st",
                            );
                            changed |= parameter(
                                ui,
                                "Ganho",
                                &mut self.settings.gain_db,
                                -60.0..=24.0,
                                " dB",
                            );
                        });
                        columns[0].add_space(14.);
                        card().show(&mut columns[0], |ui| {
                            ui.label(RichText::new("FILTROS").size(11.).color(ACCENT));
                            ui.add_space(8.);
                            changed |= parameter(
                                ui,
                                "Passa-altas",
                                &mut self.settings.highpass_hz,
                                10.0..=10000.0,
                                " Hz",
                            );
                            changed |= parameter(
                                ui,
                                "Passa-baixas",
                                &mut self.settings.lowpass_hz,
                                100.0..=23000.0,
                                " Hz",
                            );
                            changed |=
                                parameter(ui, "Saturação", &mut self.settings.drive, 0.0..=1.0, "");
                        });
                        columns[0].add_space(14.);
                        card().show(&mut columns[0], |ui| {
                            ui.label(RichText::new("DINÂMICA").size(11.).color(ACCENT));
                            ui.add_space(8.);
                            changed |= parameter(
                                ui,
                                "Gate",
                                &mut self.settings.gate_db,
                                -100.0..=0.0,
                                " dB",
                            );
                            changed |= ui
                                .checkbox(&mut self.settings.compressor, "Compressor")
                                .changed();
                            changed |= ui
                                .checkbox(&mut self.settings.denoise, "Redução de ruído")
                                .changed();
                        });
                        card().show(&mut columns[1], |ui| {
                            ui.label(RichText::new("MODULAÇÃO").size(11.).color(ACCENT));
                            ui.add_space(8.);
                            changed |=
                                parameter(ui, "Robô", &mut self.settings.robot_mix, 0.0..=1.0, "");
                            changed |= parameter(
                                ui,
                                "Frequência",
                                &mut self.settings.robot_hz,
                                1.0..=2000.0,
                                " Hz",
                            );
                            changed |= parameter(
                                ui,
                                "Chorus",
                                &mut self.settings.chorus_mix,
                                0.0..=1.0,
                                "",
                            );
                        });
                        columns[1].add_space(14.);
                        card().show(&mut columns[1], |ui| {
                            ui.label(RichText::new("VOCODER").size(11.).color(ACCENT));
                            ui.add_space(8.);
                            changed |= parameter(
                                ui,
                                "Intensidade",
                                &mut self.settings.vocoder_mix,
                                0.0..=1.0,
                                "",
                            );
                            changed |= parameter(
                                ui,
                                "Portadora",
                                &mut self.settings.vocoder_carrier_hz,
                                55.0..=440.0,
                                " Hz",
                            );
                            changed |= parameter(
                                ui,
                                "Consoantes",
                                &mut self.settings.vocoder_unvoiced,
                                0.0..=1.0,
                                "",
                            );
                            changed |= parameter(
                                ui,
                                "Soltura",
                                &mut self.settings.vocoder_release_ms,
                                10.0..=200.0,
                                " ms",
                            );
                        });
                        columns[1].add_space(14.);
                        card().show(&mut columns[1], |ui| {
                            ui.label(RichText::new("GRANULAR").size(11.).color(ACCENT));
                            ui.add_space(8.);
                            changed |= granular_controls(ui, &mut self.settings);
                        });
                        columns[1].add_space(14.);
                        card().show(&mut columns[1], |ui| {
                            ui.label(RichText::new("AMBIÊNCIA").size(11.).color(ACCENT));
                            ui.add_space(8.);
                            changed |=
                                parameter(ui, "Eco", &mut self.settings.echo_mix, 0.0..=1.0, "");
                            changed |= parameter(
                                ui,
                                "Atraso",
                                &mut self.settings.echo_delay_ms,
                                10.0..=1500.0,
                                " ms",
                            );
                            changed |= parameter(
                                ui,
                                "Retorno",
                                &mut self.settings.echo_feedback,
                                0.0..=0.9,
                                "",
                            );
                            changed |= parameter(
                                ui,
                                "Reverb",
                                &mut self.settings.reverb_mix,
                                0.0..=1.0,
                                "",
                            );
                        });
                    });
                },
            );
        });
        if changed {
            self.settings_dirty = true;
            self.last_edit = Instant::now();
        }
    }
    fn recorder(&mut self, ui: &mut egui::Ui) {
        let recording = self.status["recording"].as_bool().unwrap_or(false);
        let desktop_active = self.status["desktop"]["active"].as_bool().unwrap_or(false);
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(RichText::new("Fonte de áudio").size(18.).strong());
            ui.add_space(10.);
            ui.add_enabled_ui(!recording, |ui| {
                ui.horizontal(|ui| {
                    ui.selectable_value(
                        &mut self.recorder_source,
                        RecordingSource::ProcessedVoice,
                        "Voz processada",
                    );
                    ui.selectable_value(
                        &mut self.recorder_source,
                        RecordingSource::Desktop,
                        "Áudio do desktop",
                    );
                });
            });
            ui.add_space(12.);
            if self.recorder_source == RecordingSource::Desktop {
                ui.label(RichText::new("Saída para capturar").size(12.).color(MUTED));
                let selected_text = self
                    .desktop_output
                    .as_ref()
                    .map(|name| {
                        self.devices
                            .iter()
                            .find(|device| {
                                device.kind == DeviceKind::Output && &device.name == name
                            })
                            .map(|device| device.description.clone())
                            .unwrap_or_else(|| format!("{name} (indisponível)"))
                    })
                    .unwrap_or_else(|| "Selecione uma saída de áudio".into());
                ui.add_enabled_ui(!desktop_active && !self.desktop_capture_pending, |ui| {
                    egui::ComboBox::from_id_salt("desktop-output")
                        .width(ui.available_width().min(650.))
                        .truncate()
                        .selected_text(selected_text)
                        .show_ui(ui, |ui| {
                            for device in self
                                .devices
                                .iter()
                                .filter(|device| device.kind == DeviceKind::Output)
                            {
                                ui.selectable_value(
                                    &mut self.desktop_output,
                                    Some(device.name.clone()),
                                    &device.description,
                                );
                            }
                        });
                });
                ui.horizontal(|ui| {
                    if desktop_active {
                        ui.label(
                            RichText::new("Capturando em estéreo")
                                .size(12.)
                                .color(ACCENT),
                        );
                        if ui
                            .add_enabled(
                                !self.desktop_capture_pending,
                                egui::Button::new("Parar captura"),
                            )
                            .clicked()
                        {
                            self.action(Command::StopDesktopCapture);
                        }
                    } else if ui
                        .add_enabled(
                            self.desktop_output.as_ref().is_some_and(|name| {
                                self.devices.iter().any(|device| {
                                    device.kind == DeviceKind::Output && &device.name == name
                                })
                            }) && !self.desktop_capture_pending,
                            egui::Button::new(if self.desktop_capture_pending {
                                "Iniciando captura…"
                            } else {
                                "Ativar captura"
                            }),
                        )
                        .clicked()
                        && let Some(output_device) = self.desktop_output.clone()
                    {
                        self.action(Command::StartDesktopCapture { output_device });
                    }
                });
                ui.label(
                    RichText::new(
                        "Captura o áudio da saída selecionada, incluindo chamadas e Ouvir-me.",
                    )
                    .size(11.)
                    .color(MUTED),
                );
                if desktop_active {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Nível capturado").size(11.).color(MUTED));
                        let peak = self.status["desktop"]["metrics"]["peak"]
                            .as_f64()
                            .unwrap_or(0.)
                            .clamp(0., 1.) as f32;
                        ui.add(
                            egui::ProgressBar::new(peak)
                                .desired_width(120.)
                                .desired_height(6.)
                                .fill(ACCENT),
                        );
                    });
                }
                let overruns = self.status["desktop"]["metrics"]["overruns"]
                    .as_u64()
                    .unwrap_or(0);
                if overruns > 0 {
                    ui.label(
                        RichText::new(format!(
                            "A captura perdeu áudio ({overruns} ocorrências). A gravação e o replay podem conter cortes."
                        ))
                        .size(11.)
                        .color(Color32::from_rgb(255, 184, 112)),
                    );
                }
                if let Some(error) = self.status["desktop"]["error"].as_str() {
                    ui.label(
                        RichText::new(error)
                            .size(11.)
                            .color(Color32::from_rgb(255, 139, 150)),
                    );
                }
            } else {
                ui.label(
                    RichText::new("Microfone com os efeitos e sons do soundboard.")
                        .size(12.)
                        .color(MUTED),
                );
                if desktop_active {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Captura do desktop ativa")
                                .size(11.)
                                .color(ACCENT),
                        );
                        if ui
                            .add_enabled(
                                !self.desktop_capture_pending,
                                egui::Button::new("Parar captura"),
                            )
                            .clicked()
                        {
                            self.action(Command::StopDesktopCapture);
                        }
                    });
                }
            }
        });
        ui.add_space(16.);
        let desktop = self.recorder_source == RecordingSource::Desktop;
        let ready = if desktop {
            desktop_active
        } else {
            self.running()
        };
        let replay_seconds = if desktop {
            self.status["desktop"]["replay_seconds"].as_f64()
        } else {
            self.status["replay_seconds"].as_f64()
        }
        .unwrap_or(0.);
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(24.), egui::Sense::hover());
                art::paint_icon(
                    ui.painter(),
                    rect,
                    Icon::Record,
                    if recording {
                        Color32::from_rgb(255, 92, 113)
                    } else {
                        MUTED
                    },
                );
                ui.label(
                    RichText::new(if recording {
                        "Gravação em andamento"
                    } else {
                        "Gravação e replay"
                    })
                    .size(18.)
                    .strong(),
                );
            });
            ui.label(
                RichText::new(if desktop {
                    "Desktop · WAV estéreo · 48 kHz"
                } else {
                    "Voz processada · WAV mono · 48 kHz"
                })
                .size(12.)
                .color(MUTED),
            );
            ui.add_space(16.);
            ui.horizontal_wrapped(|ui| {
                if recording {
                    if ui
                        .add(
                            egui::Button::new("Finalizar gravação")
                                .fill(Color32::from_rgb(101, 36, 49)),
                        )
                        .clicked()
                    {
                        self.action(Command::StopRecording);
                    }
                } else if ui
                    .add_enabled(ready, egui::Button::new("Iniciar gravação"))
                    .clicked()
                    && let Some(path) = rfd::FileDialog::new()
                        .set_file_name(format!(
                            "{}-{}.wav",
                            if desktop { "desktop" } else { "gravacao" },
                            stamp()
                        ))
                        .save_file()
                {
                    self.action(Command::StartRecording {
                        path,
                        source: self.recorder_source,
                    });
                }
                if ui
                    .add_enabled(replay_seconds > 0., egui::Button::new("Salvar replay"))
                    .clicked()
                    && let Some(path) = rfd::FileDialog::new()
                        .set_file_name(format!("replay-{}.wav", stamp()))
                        .save_file()
                {
                    self.action(Command::SaveReplay {
                        path,
                        seconds: 30,
                        source: self.recorder_source,
                    });
                }
            });
            if !ready && !recording {
                ui.label(
                    RichText::new(if desktop {
                        "Ative a captura da saída para gravar."
                    } else {
                        "Conecte o áudio para gravar."
                    })
                    .size(11.)
                    .color(MUTED),
                );
            }
            ui.add_space(8.);
            ui.label(
                RichText::new(format!(
                    "Replay disponível: {:.1} s de 30 s",
                    replay_seconds.clamp(0., 30.)
                ))
                .size(12.)
                .color(MUTED),
            );
            if let Some(error) = self.status["recording_error"].as_str() {
                ui.label(
                    RichText::new(error)
                        .size(11.)
                        .color(Color32::from_rgb(255, 139, 150)),
                );
            }
            ui.add_space(12.);
            if ui.button("Importar gravação no soundboard").clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .add_filter("Áudio", &["wav"])
                    .pick_file()
            {
                self.import_clip(path);
                self.page = Page::Soundboard;
            }
        });
    }
    #[cfg(target_os = "linux")]
    fn shortcut_settings(&mut self, ui: &mut egui::Ui) {
        use shortcuts::State;

        card().show(ui, |ui| {
            ui.label(RichText::new("Atalhos globais").size(16.).strong());
            ui.label(
                RichText::new("Escolha os destinos de “Trocar para a voz escolhida” e “Tocar o som escolhido”.")
                    .size(12.)
                    .color(MUTED),
            );
            ui.add_space(10.);

            let previous = self.shortcuts.snapshot();
            let mut voice_id = previous.voice_id.clone();
            let mut board_id = previous.board_id.clone();
            let mut clip_id = previous.clip_id.clone();
            let voice = self
                .presets
                .iter()
                .find(|p| Some(&p.id) == voice_id.as_ref());
            let voice_label = voice.map_or_else(
                || {
                    if voice_id.is_some() {
                        "Voz indisponível"
                    } else {
                        "Escolher voz"
                    }
                },
                |p| voice_name(&p.id, &p.name),
            );
            egui::ComboBox::from_id_salt("global-shortcut-voice")
                .width(200.)
                .selected_text(voice_label)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut voice_id, None, "Escolher voz");
                    for preset in &self.presets {
                        ui.selectable_value(
                            &mut voice_id,
                            Some(preset.id.clone()),
                            voice_name(&preset.id, &preset.name),
                        );
                    }
                });

            let board_label = self
                .boards
                .iter()
                .find(|b| b.id == board_id)
                .map_or("Escolher painel", |b| b.name.as_str());
            ui.horizontal_wrapped(|ui| {
                egui::ComboBox::from_id_salt("global-shortcut-board")
                    .width(136.)
                    .selected_text(board_label)
                    .show_ui(ui, |ui| {
                        for board in &self.boards {
                            ui.selectable_value(
                                &mut board_id,
                                board.id.clone(),
                                &board.name,
                            );
                        }
                    });
                if board_id != previous.board_id {
                    clip_id = None;
                }
                let clips = self
                    .shortcut_clips
                    .clips
                    .iter()
                    .filter(|c| c.board_id == board_id);
                let clip = clips
                    .clone()
                    .find(|c| Some(&c.id) == clip_id.as_ref());
                let clip_label = clip.map_or_else(
                    || {
                        if self.shortcut_clips.loading()
                            && board_id == self.shortcut_clips.board_id
                        {
                            "Carregando sons…"
                        } else if clip_id.is_some() {
                            "Som indisponível"
                        } else if clips.clone().next().is_none() {
                            "Painel sem sons"
                        } else {
                            "Escolher som"
                        }
                    },
                    |c| c.name.as_str(),
                );
                egui::ComboBox::from_id_salt("global-shortcut-sound")
                    .width(166.)
                    .selected_text(clip_label)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut clip_id, None, "Escolher som");
                        for clip in clips {
                            ui.selectable_value(
                                &mut clip_id,
                                Some(clip.id.clone()),
                                &clip.name,
                            );
                        }
                    });
            });
            let board_changed = board_id != previous.board_id;
            if board_changed || voice_id != previous.voice_id || clip_id != previous.clip_id {
                let mut config = (*previous).clone();
                config.voice_id = voice_id;
                config.board_id = board_id.clone();
                config.clip_id = clip_id;
                match self.shortcuts.save(config) {
                    Ok(()) if board_changed => {
                        self.shortcut_clips.select_board(board_id);
                        self.request_clips();
                    }
                    Ok(()) => {}
                    Err(error) => self.notice = Some((format!("{error:#}"), true)),
                }
            }

            ui.add_space(10.);
            let (state, action_error) = self.shortcuts.status();
            let mut result = Ok(());
            match &state {
                State::Disabled => {
                    if ui.button("Ativar atalhos").clicked() {
                        result = self.shortcuts.enable();
                    }
                }
                State::Connecting => {
                    ui.label("Aguardando o portal de atalhos…");
                }
                State::Active(triggers) => {
                    egui::Grid::new("global-shortcut-keys").show(ui, |ui| {
                        for (id, label) in shortcuts::ACTIONS.into_iter().zip(shortcuts::LABELS) {
                            ui.label(label);
                            ui.label(triggers.get(id).and_then(Option::as_deref).unwrap_or("Sem combinação"));
                            ui.end_row();
                        }
                    });
                    ui.label(
                        RichText::new(
                            "Para escolher as teclas, abra Configurações do Sistema → Atalhos → Voice App no KDE.",
                        )
                        .size(12.)
                        .color(MUTED),
                    );
                }
                State::Failed(message) => {
                    ui.colored_label(Color32::LIGHT_RED, message);
                    if ui.button("Tentar novamente").clicked() {
                        result = self.shortcuts.enable();
                    }
                }
            }
            if previous.enabled && ui.button("Desativar atalhos").clicked() {
                result = self.shortcuts.disable();
            }

            ui.add_space(12.);
            ui.label(RichText::new("Atalhos individuais").strong());
            ui.label(RichText::new("Na voz, abra Opções. No som, abra ⋮. Escolha “Adicionar atalho individual”.").size(12.).color(MUTED));
            if let Some((kind, id)) = individual_shortcut_list(ui, &previous, &state) {
                let mut config = self.shortcuts.config();
                kind.remove(&mut config, &id);
                result = self.shortcuts.save(config);
            }
            if let Err(error) = result {
                self.notice = Some((format!("{error:#}"), true));
            }
            if let Some(error) = action_error {
                ui.colored_label(Color32::LIGHT_RED, error);
            }
        });
    }

    fn settings_page(&mut self, ui: &mut egui::Ui) {
        #[cfg(target_os = "linux")]
        if let Some(tray) = &self.tray {
            if ui
                .add_enabled(tray.available(), egui::Button::new("Recolher na bandeja"))
                .on_disabled_hover_text("Bandeja do KDE indisponível")
                .clicked()
            {
                self.hide_in_tray(ui.ctx());
            }
            ui.add_space(12.);
        }
        ui.label(RichText::new("Dispositivos de áudio").size(18.).strong());
        ui.add_space(18.);
        card().show(ui, |ui| {
            let resolved_input = self.status["resolved_config"]["input_device"].as_str();
            let resolved_output = self.status["resolved_config"]["output_device"].as_str();
            for (kind, selected, label, icon, resolved) in [
                (
                    DeviceKind::Input,
                    &mut self.audio_config.input_device,
                    "Microfone",
                    Icon::Mic,
                    resolved_input,
                ),
                (
                    DeviceKind::Output,
                    &mut self.audio_config.output_device,
                    "Fones de ouvido",
                    Icon::Headphones,
                    resolved_output,
                ),
            ] {
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(18.), egui::Sense::hover());
                    art::paint_icon(ui.painter(), rect, icon, ACCENT);
                    ui.label(RichText::new(label).size(13.).strong());
                });
                let selected_text = device_selection_label(
                    &self.devices,
                    kind.clone(),
                    selected.as_deref(),
                    resolved,
                );
                let previous = selected.clone();
                egui::ComboBox::from_id_salt(label)
                    .width(ui.available_width().min(570.))
                    .selected_text(selected_text)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(selected, None, "Automático (padrão do sistema)");
                        for device in self.devices.iter().filter(|d| d.kind == kind) {
                            ui.selectable_value(
                                selected,
                                Some(device.name.clone()),
                                &device.description,
                            );
                        }
                    });
                if *selected != previous {
                    self.audio_config_dirty = true;
                }
                ui.add_space(16.);
            }
            ui.horizontal(|ui| {
                if ui.add_enabled(!self.devices_pending, egui::Button::new("Atualizar lista")).clicked() {
                    self.request_devices();
                }
                if ui
                    .add_enabled(
                        !self.status.is_null() && self.audio_start_pending.is_none(),
                        egui::Button::new(if self.audio_requested() {
                            "Aplicar e reconectar"
                        } else {
                            "Conectar áudio"
                        }),
                    )
                    .clicked()
                {
                    self.action(Command::Start {
                        config: self.audio_config.clone(),
                    });
                }
            });
            ui.add_space(8.);
            ui.label(
                RichText::new("Automático usa os dispositivos padrão do sistema. A lista é atualizada continuamente.")
                    .size(11.)
                    .color(MUTED),
            );
        });
        ui.add_space(18.);
        card().show(ui, |ui| {
            ui.label(RichText::new("Volumes").size(16.).strong());
            ui.add_space(10.);
            let mut soundboard_gain = self.status["soundboard_gain"].as_f64().unwrap_or(1.) as f32;
            ui.label(RichText::new("Ouvir-me").size(12.).color(MUTED));
            self.monitor_volume(ui, false);
            if parameter(ui, "Soundboard", &mut soundboard_gain, 0.0..=2., "") {
                self.action(control(None, None, None, None, Some(soundboard_gain)));
            }
        });
        ui.add_space(18.);
        #[cfg(target_os = "linux")]
        {
            self.shortcut_settings(ui);
            ui.add_space(18.);
        }
        ui.label(RichText::new("Microfone virtual").size(16.).strong());
        #[cfg(windows)]
        self.windows_virtual_microphone_settings(ui);
        #[cfg(not(windows))]
        if self.virtual_microphone() {
            ui.label(
                RichText::new("Voice App Virtual Microphone")
                    .color(ACCENT)
                    .size(13.),
            );
            ui.label(
                RichText::new("Selecione esta entrada no Discord, OBS ou jogo.")
                    .size(12.)
                    .color(MUTED),
            );
        }
        ui.add_space(22.);
        ui.collapsing("Diagnóstico", |ui| {
            ui.label(format!("Biblioteca: {}", self.paths.data.display()));
            ui.label(format!(
                "{} · voz mono · fones estéreo · 48 kHz",
                self.status["backend"]
                    .as_str()
                    .unwrap_or(voice_engine::BACKEND_NAME)
            ));
            if let Some(error) = self.status["last_audio_error"].as_str() {
                ui.colored_label(Color32::LIGHT_RED, error);
            }
            let frames = self.status["metrics"]["algorithmic_latency_frames"]
                .as_u64()
                .unwrap_or(0);
            ui.label(format!(
                "Atraso do algoritmo: {:.1} ms",
                frames as f64 / 48.
            ));
            ui.label(
                RichText::new(
                    "Este valor não inclui a latência do dispositivo e do aplicativo de destino.",
                )
                .size(11.)
                .color(MUTED),
            );
            ui.monospace(serde_json::to_string_pretty(&self.status["metrics"]).unwrap_or_default());
        });
    }
}
impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.update_replies(ui.ctx());
        self.request_clips();
        if self.last_poll.elapsed() > STATUS_POLL_INTERVAL && !self.poll_pending {
            self.request_status();
        }
        if self.last_devices_poll.elapsed() > DEVICE_POLL_INTERVAL {
            self.request_devices();
        }
        if self.settings_dirty
            && !self.settings_pending
            && self.last_edit.elapsed() > Duration::from_millis(180)
        {
            match self.settings.validate() {
                Ok(()) => {
                    self.settings_dirty = false;
                    self.action(Command::Configure {
                        settings: self.settings,
                    });
                }
                Err(e) => {
                    self.notice = Some((e, true));
                    self.settings_dirty = false;
                }
            }
        }
        let dropped = ui.ctx().input(|i| i.raw.dropped_files.clone());
        for dropped in dropped {
            self.import_clip(dropped.path().to_owned());
            self.page = Page::Soundboard;
        }
        self.monitor_gain_dragging = false;
        self.sidebar(ui);
        self.footer(ui);
        self.inspector(ui);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG)
                    .inner_margin(egui::Margin::same(24)),
            )
            .show(ui, |ui| {
                self.header(ui);
                egui::ScrollArea::vertical().show(ui, |ui| match self.page {
                    Page::Voices => self.voices(ui),
                    Page::Soundboard => self.soundboard(ui),
                    Page::Lab => self.lab(ui),
                    Page::Recorder => self.recorder(ui),
                    Page::Settings => self.settings_page(ui),
                });
            });
        self.confirm_clip_removal(ui.ctx());
        self.flush_monitor_volume();
        if !self.screenshot_requested
            && self.started.elapsed() > Duration::from_secs(2)
            && let Some(path) = self.screenshot.clone()
        {
            self.screenshot_requested = true;
            ui.ctx().request_screenshot(move |image| {
                let bytes: Vec<u8> = image.pixels.iter().flat_map(|p| p.to_array()).collect();
                if let Err(e) = image::save_buffer(
                    &path,
                    &bytes,
                    image.size[0] as u32,
                    image.size[1] as u32,
                    image::ColorType::Rgba8,
                ) {
                    eprintln!("screenshot: {e}");
                }
            });
        }
        if self
            .smoke_seconds
            .is_some_and(|s| self.started.elapsed().as_secs_f32() > s)
        {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
        #[cfg(windows)]
        {
            let pending_controls = self.settings_dirty
                || self.settings_pending
                || self.monitor_gain_dirty
                || self.monitor_gain_pending
                || self.monitor_gain_dragging
                || self.audio_start_pending.is_some()
                || self.desktop_capture_pending
                || self.remove_clip_pending.is_some()
                || !self.pending_preset_images.is_empty();
            let next_status_poll = (!self.poll_pending)
                .then(|| STATUS_POLL_INTERVAL.saturating_sub(self.last_poll.elapsed()));
            let next_devices_poll = (!self.devices_pending)
                .then(|| DEVICE_POLL_INTERVAL.saturating_sub(self.last_devices_poll.elapsed()));
            ui.ctx().request_repaint_after(windows_repaint_delay(
                &self.status,
                pending_controls,
                self.smoke_seconds.is_some()
                    || (self.screenshot.is_some() && !self.screenshot_requested),
                next_status_poll,
                next_devices_poll,
            ));
        }
        #[cfg(not(windows))]
        ui.ctx().request_repaint_after(FAST_REPAINT_INTERVAL);
    }
}

#[cfg(windows)]
impl App {
    fn windows_virtual_microphone_settings(&mut self, ui: &mut egui::Ui) {
        let status = serde_json::from_value::<voice_core::VirtualMicrophoneStatus>(
            self.status["virtual_microphone"].clone(),
        )
        .unwrap_or_default();
        ui.label(
            RichText::new(if status.active {
                "Envio ativo na conexão atual"
            } else if status.available {
                "Saída virtual detectada · envio desligado"
            } else if self.status.is_null() {
                "Verificando saídas virtuais…"
            } else {
                "Saída virtual ausente ou indisponível"
            })
            .size(13.)
            .color(if status.active { ACCENT } else { TEXT }),
        );
        if let Some(diagnostic) = status.diagnostic.as_deref() {
            ui.label(RichText::new(diagnostic).size(11.).color(MUTED));
        }
        ui.add_space(8.);
        ui.label(
            RichText::new("Enviar voz e soundboard para")
                .size(12.)
                .color(MUTED),
        );
        let mut selected = self.audio_config.virtual_output_device.clone();
        egui::ComboBox::from_id_salt("windows-virtual-output")
            .width(ui.available_width().min(570.))
            .selected_text(virtual_output_selection_label(
                &status.targets,
                selected.as_deref(),
            ))
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut selected, None, "Desligado");
                if let Some(saved) = self.audio_config.virtual_output_device.as_deref()
                    && !status
                        .targets
                        .iter()
                        .any(|target| target.render_device == saved)
                {
                    ui.selectable_value(
                        &mut selected,
                        Some(saved.to_owned()),
                        format!("Indisponível · {saved}"),
                    );
                }
                for target in &status.targets {
                    ui.push_id(&target.render_device, |ui| {
                        ui.selectable_value(
                            &mut selected,
                            Some(target.render_device.clone()),
                            virtual_output_selection_label(
                                &status.targets,
                                Some(&target.render_device),
                            ),
                        )
                        .on_hover_text(&target.render_device);
                    });
                }
            });
        if set_virtual_output(&mut self.audio_config, selected.as_deref(), &status.targets) {
            self.audio_config_dirty = true;
        }
        if let Some(selected) = self.audio_config.virtual_output_device.as_deref() {
            if let Some(target) = status
                .targets
                .iter()
                .find(|target| target.render_device == selected)
            {
                ui.label(
                    RichText::new(format!("Saída: {}", target.render_description))
                        .size(12.)
                        .color(MUTED),
                );
                ui.label(
                    RichText::new(format!(
                        "No Discord, escolha {} como entrada. No Audacity/Tenacity, escolha essa entrada para gravar em modo compartilhado.",
                        target.capture_description,
                    ))
                    .size(12.)
                    .color(MUTED),
                );
            } else {
                ui.label(
                    RichText::new("O dispositivo salvo não foi detectado. A conexão aguardará esse dispositivo sem trocar a saída.")
                        .size(11.)
                        .color(Color32::LIGHT_RED),
                );
            }
        }
        ui.label(
            RichText::new("Use Conectar áudio ou Aplicar e reconectar após alterar esta opção.")
                .size(11.)
                .color(MUTED),
        );
        ui.label(
            RichText::new("Ouvir-me e a pré-escuta ficam nos fones selecionados acima, com volume independente do envio.")
                .size(11.)
                .color(MUTED),
        );
        ui.add_space(8.);
        ui.hyperlink_to(
            "Baixar VB-CABLE (site oficial)",
            "https://vb-audio.com/Cable/",
        );
        ui.label(
            RichText::new("Instale o cabo separadamente e atualize a lista. O Voice App mantém os dispositivos padrão do Windows.")
                .size(11.)
                .color(MUTED),
        );
    }
}
fn same_audio_config(left: &AudioConfig, right: &AudioConfig) -> bool {
    left.input_device == right.input_device
        && left.output_device == right.output_device
        && left.virtual_output_device == right.virtual_output_device
        && left.sample_rate == right.sample_rate
        && left.quantum == right.quantum
}

#[cfg(any(windows, test))]
fn set_virtual_output(
    config: &mut AudioConfig,
    selected: Option<&str>,
    targets: &[voice_core::VirtualMicrophoneTarget],
) -> bool {
    let desired = if let Some(id) = selected {
        if id.is_empty() || !targets.iter().any(|target| target.render_device == id) {
            return false;
        }
        Some(id.to_owned())
    } else {
        None
    };
    if config.virtual_output_device == desired {
        return false;
    }
    config.virtual_output_device = desired;
    true
}

#[cfg(any(windows, test))]
fn virtual_output_selection_label(
    targets: &[voice_core::VirtualMicrophoneTarget],
    selected: Option<&str>,
) -> String {
    let Some(selected) = selected else {
        return "Desligado".into();
    };
    targets
        .iter()
        .find(|target| target.render_device == selected)
        .map(|target| {
            let provider = match target.provider.as_str() {
                "vb_cable" => "VB-CABLE",
                "voice_app" => "Voice App",
                other => other,
            };
            format!("{} · {}", target.render_description, provider)
        })
        .unwrap_or_else(|| format!("Indisponível · {selected}"))
}

#[cfg(target_os = "linux")]
fn individual_shortcut_list(
    ui: &mut egui::Ui,
    config: &shortcuts::Config,
    state: &shortcuts::State,
) -> Option<(ShortcutKind, String)> {
    let count = config.voices.len() + config.sounds.len();
    if count == 0 {
        return None;
    }
    let mut removed = None;
    let row_height = ui.spacing().interact_size.y;
    egui::ScrollArea::vertical()
        .id_salt("individual-shortcuts")
        .max_height(230.)
        .auto_shrink([false, true])
        .show_rows(ui, row_height, count, |ui, range| {
            let voices = config
                .voices
                .iter()
                .map(|(id, name)| (ShortcutKind::Voice, id, name));
            let sounds = config
                .sounds
                .iter()
                .map(|(id, name)| (ShortcutKind::Sound, id, name));
            for (kind, id, name) in voices.chain(sounds).skip(range.start).take(range.len()) {
                let (category, prefix) = match kind {
                    ShortcutKind::Voice if config.hold_voices.contains(id) => {
                        ("Voz ao segurar", "voice")
                    }
                    ShortcutKind::Voice => ("Voz", "voice"),
                    ShortcutKind::Sound if config.hold_sounds.contains(id) => {
                        ("Som ao segurar", "sound")
                    }
                    ShortcutKind::Sound if config.pause_sounds.contains(id) => {
                        ("Som com pausa", "sound")
                    }
                    ShortcutKind::Sound => ("Som", "sound"),
                };
                ui.push_id((prefix, id), |ui| {
                    ui.horizontal(|ui| {
                        let width = (ui.available_width() - 80.).max(60.);
                        ui.add_sized(
                            [width * 0.58, row_height],
                            egui::Label::new(format!("{category} · {name}")).truncate(),
                        )
                        .on_hover_text(name);
                        let trigger = match state {
                            shortcuts::State::Active(triggers) => triggers
                                .get(&format!("{prefix}-{id}"))
                                .and_then(Option::as_deref)
                                .unwrap_or("Sem combinação"),
                            shortcuts::State::Connecting => "Aguardando o KDE",
                            shortcuts::State::Disabled | shortcuts::State::Failed(_) => "Inativo",
                        };
                        ui.add_sized(
                            [width * 0.42, row_height],
                            egui::Label::new(trigger).truncate(),
                        )
                        .on_hover_text(trigger);
                        if ui
                            .small_button("Remover")
                            .on_hover_text(format!("Remover o atalho de {name}"))
                            .clicked()
                        {
                            removed = Some((kind, id.clone()));
                        }
                    });
                });
            }
        });
    removed
}

fn device_selection_label(
    devices: &[DeviceInfo],
    kind: DeviceKind,
    selected: Option<&str>,
    resolved: Option<&str>,
) -> String {
    let description = |name: &str| {
        devices
            .iter()
            .find(|device| {
                device.kind == kind && (device.name == name || device.id.to_string() == name)
            })
            .map(|device| device.description.as_str())
    };
    match selected {
        Some(name) => description(name)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Indisponível · {name}")),
        None => match resolved {
            Some(name) => format!("Automático · {}", description(name).unwrap_or(name)),
            None => "Automático (padrão do sistema)".to_owned(),
        },
    }
}

fn control(
    bypass: Option<bool>,
    muted: Option<bool>,
    monitor: Option<bool>,
    monitor_gain: Option<f32>,
    soundboard_gain: Option<f32>,
) -> Command {
    Command::SetControls {
        bypass,
        muted,
        monitor,
        monitor_gain,
        soundboard_gain,
    }
}
fn card() -> egui::Frame {
    egui::Frame::new()
        .fill(CARD)
        .stroke(egui::Stroke::new(1., LINE))
        .corner_radius(12)
        .inner_margin(egui::Margin::same(20))
}
fn stamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
fn voice_name<'a>(id: &str, fallback: &'a str) -> &'a str {
    match id {
        "builtin.clean" => "Natural",
        "builtin.radio" => "Rádio",
        "builtin.robot" => "Robô",
        "builtin.echo" => "Eco",
        "builtin.space" => "Espacial",
        "builtin.megaphone" => "Megafone",
        "builtin.deep" => "Grave",
        "builtin.high" => "Aguda",
        "builtin.alien" => "Alien",
        "builtin.chorus" => "Chorus",
        "builtin.broadcast" => "Locução",
        "builtin.monster" => "Monstro",
        _ => fallback,
    }
}
fn voice_description(id: &str) -> Option<&'static str> {
    Some(match id {
        "builtin.clean" => "Voz sem efeitos adicionais.",
        "builtin.radio" => "Filtro de rádio e compressão.",
        "builtin.robot" => "Modulação de voz robótica.",
        "builtin.echo" => "Repetições com atraso.",
        "builtin.space" => "Reverb e eco.",
        "builtin.megaphone" => "Banda limitada e saturação.",
        "builtin.deep" => "Pitch e formante graves.",
        "builtin.high" => "Pitch e formante agudos.",
        "builtin.alien" => "Formante elevado e modulação.",
        "builtin.chorus" => "Modulação com vozes em paralelo.",
        "builtin.broadcast" => "Limpeza e compressão de voz.",
        "builtin.monster" => "Pitch grave com saturação.",
        _ => return None,
    })
}
fn effect_name(effect: EffectKind) -> &'static str {
    match effect {
        EffectKind::Denoise => "Redução de ruído",
        EffectKind::PitchFormant => "Pitch / formante",
        EffectKind::Gate => "Gate",
        EffectKind::Gain => "Ganho",
        EffectKind::Filter => "Filtros",
        EffectKind::Compressor => "Compressor",
        EffectKind::Distortion => "Saturação",
        EffectKind::Robot => "Robô",
        EffectKind::Chorus => "Chorus",
        EffectKind::Echo => "Eco",
        EffectKind::Reverb => "Reverb",
        EffectKind::Vocoder => "Vocoder",
        EffectKind::Granular => "Granular",
    }
}
fn voice_blend_editor(ui: &mut egui::Ui, settings: &mut DspSettings, presets: &[Preset]) -> bool {
    let mut changed = false;
    card().inner_margin(egui::Margin::same(14)).show(ui, |ui| {
        ui.label(RichText::new("MISTURAR VOZES").size(11.).color(ACCENT));
        let mut enabled = settings.blend.is_some();
        if ui.checkbox(&mut enabled, "Misturar duas vozes").changed() {
            settings.blend = enabled.then(|| VoiceBlend {
                secondary: presets
                    .iter()
                    .filter(|preset| preset.settings.blend.is_none())
                    .map(|preset| VoiceLayer::from(preset.settings))
                    .find(|layer| *layer != VoiceLayer::from(*settings))
                    .unwrap_or_default(),
                ..VoiceBlend::default()
            });
            changed = true;
        }
        let Some(mut blend) = settings.blend else {
            return;
        };
        let primary = VoiceLayer::from(*settings);
        let name_for = |layer: VoiceLayer, fallback: &str| -> String {
            presets
                .iter()
                .find(|preset| {
                    preset.settings.blend.is_none() && VoiceLayer::from(preset.settings) == layer
                })
                .map(|preset| voice_name(&preset.id, &preset.name).to_owned())
                .unwrap_or_else(|| fallback.to_owned())
        };
        ui.add_space(8.);
        ui.columns(2, |columns| {
            columns[0].label(RichText::new("Voz A").size(12.).color(MUTED));
            egui::ComboBox::from_id_salt("blend-primary")
                .width(columns[0].available_width().min(280.))
                .truncate()
                .selected_text(name_for(primary, "Cadeia atual"))
                .show_ui(&mut columns[0], |ui| {
                    ui.label(
                        RichText::new("Usar um preset como voz A")
                            .size(11.)
                            .color(MUTED),
                    );
                    for preset in presets
                        .iter()
                        .filter(|preset| preset.settings.blend.is_none())
                    {
                        let layer = VoiceLayer::from(preset.settings);
                        if ui
                            .selectable_label(
                                layer == primary,
                                voice_name(&preset.id, &preset.name),
                            )
                            .clicked()
                        {
                            *settings = layer.to_settings();
                            changed = true;
                        }
                    }
                });
            let mut percent = blend.primary_mix * 100.;
            if columns[0]
                .add(
                    egui::Slider::new(&mut percent, 0.0..=100.)
                        .text("Nível A")
                        .suffix("%")
                        .fixed_decimals(0),
                )
                .changed()
            {
                blend.primary_mix = percent / 100.;
                changed = true;
            }
            columns[1].label(RichText::new("Voz B").size(12.).color(MUTED));
            egui::ComboBox::from_id_salt("blend-secondary")
                .width(columns[1].available_width().min(280.))
                .truncate()
                .selected_text(name_for(blend.secondary, "Voz personalizada"))
                .show_ui(&mut columns[1], |ui| {
                    for preset in presets
                        .iter()
                        .filter(|preset| preset.settings.blend.is_none())
                    {
                        changed |= ui
                            .selectable_value(
                                &mut blend.secondary,
                                VoiceLayer::from(preset.settings),
                                voice_name(&preset.id, &preset.name),
                            )
                            .changed();
                    }
                });
            let mut percent = blend.secondary_mix * 100.;
            if columns[1]
                .add(
                    egui::Slider::new(&mut percent, 0.0..=100.)
                        .text("Nível B")
                        .suffix("%")
                        .fixed_decimals(0),
                )
                .changed()
            {
                blend.secondary_mix = percent / 100.;
                changed = true;
            }
        });
        ui.collapsing("Intensidade dos efeitos da voz B", |ui| {
            for effect in blend.secondary.effect_order.0 {
                let mut percent = blend.secondary.effect_mix[effect as usize] * 100.;
                if parameter(ui, effect_name(effect), &mut percent, 0.0..=100.0, "%") {
                    blend.secondary.effect_mix[effect as usize] = percent / 100.;
                    changed = true;
                }
            }
        });
        ui.collapsing("Granular da voz B", |ui| {
            ui.push_id("granular-secondary", |ui| {
                let mut secondary = blend.secondary.to_settings();
                if granular_controls(ui, &mut secondary) {
                    blend.secondary = VoiceLayer::from(secondary);
                    changed = true;
                }
            });
        });
        ui.label(
            RichText::new("Os controles abaixo editam a voz A.")
                .size(11.)
                .color(MUTED),
        );
        if blend.primary_mix + blend.secondary_mix > 1.0 {
            ui.label(
                RichText::new("Níveis combinados acima de 100% são equilibrados automaticamente.")
                    .size(11.)
                    .color(MUTED),
            );
        } else if blend.primary_mix == 0.0 && blend.secondary_mix == 0.0 {
            ui.label(
                RichText::new("As duas vozes estão em 0%: saída silenciosa.")
                    .size(11.)
                    .color(MUTED),
            );
        }
        settings.blend = Some(blend);
    });
    changed
}

fn granular_controls(ui: &mut egui::Ui, settings: &mut DspSettings) -> bool {
    let mut changed = false;
    let previous_mode = settings.granular_mode;
    egui::ComboBox::from_id_salt("granular-mode")
        .selected_text(match settings.granular_mode {
            GranularMode::Stylized => "Estilizado",
            GranularMode::Natural => "Natural (experimental)",
        })
        .show_ui(ui, |ui| {
            changed |= ui
                .selectable_value(
                    &mut settings.granular_mode,
                    GranularMode::Stylized,
                    "Estilizado",
                )
                .changed();
            changed |= ui
                .selectable_value(
                    &mut settings.granular_mode,
                    GranularMode::Natural,
                    "Natural (experimental)",
                )
                .changed();
        });
    let natural = settings.granular_mode == GranularMode::Natural;
    if natural && previous_mode != settings.granular_mode {
        settings.granular_pitch_semitones = settings.granular_pitch_semitones.clamp(-4., 4.);
        settings.granular_grain_ms = settings.granular_grain_ms.min(40.);
    }
    ui.add_space(6.);
    changed |= parameter(ui, "Intensidade", &mut settings.granular_mix, 0.0..=1.0, "");
    let pitch_limit = if natural { 4. } else { 12. };
    let mut pitch = settings
        .granular_pitch_semitones
        .clamp(-pitch_limit, pitch_limit);
    if parameter(ui, "Pitch", &mut pitch, -pitch_limit..=pitch_limit, " st") {
        settings.granular_pitch_semitones = pitch;
        changed = true;
    }
    changed |= parameter(
        ui,
        "Proteção da fala",
        &mut settings.granular_clarity,
        0.0..=1.0,
        "",
    );
    let grain_limit = if natural { 40. } else { 80. };
    let mut grain_ms = settings.granular_grain_ms.clamp(12., grain_limit);
    if parameter(
        ui,
        "Tamanho do grão",
        &mut grain_ms,
        12.0..=grain_limit,
        " ms",
    ) {
        settings.granular_grain_ms = grain_ms;
        changed = true;
    }
    if !natural {
        changed |= parameter(
            ui,
            "Dispersão",
            &mut settings.granular_scatter,
            0.0..=1.0,
            "",
        );
        changed |= parameter(
            ui,
            "Repetição",
            &mut settings.granular_feedback,
            0.0..=0.65,
            "",
        );
    }
    ui.label(
        RichText::new(if natural {
            "Para mudanças sutis de tom, até 4 semitons. Avalie a clareza na sua voz."
        } else {
            "Grãos e repetições criam texturas. Comece com intensidade baixa."
        })
        .size(11.)
        .color(MUTED),
    );
    changed
}

fn effect_order_editor(
    ui: &mut egui::Ui,
    order: &mut EffectOrder,
    mix: &mut [f32; EFFECT_COUNT],
) -> bool {
    let mut changed = false;
    card().inner_margin(egui::Margin::same(14)).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 2.;
        ui.label(RichText::new("CADEIA DE EFEITOS").size(11.).color(ACCENT));
        ui.label(RichText::new("De cima para baixo").size(11.).color(MUTED));
        ui.add_space(8.);
        if ui
            .add_enabled(
                *order != EffectOrder::default(),
                egui::Button::new(RichText::new("Ordem padrão").size(11.)),
            )
            .on_hover_text("Restaura somente a ordem. Os parâmetros serão mantidos.")
            .clicked()
        {
            *order = EffectOrder::default();
            changed = true;
        }
        ui.add_space(8.);
        let mut movement = None;
        for (index, effect) in order.0.iter().enumerate() {
            ui.push_id(index, |ui| {
                egui::Frame::new()
                    .fill(BG)
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(7, 3))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.x = 4.;
                        ui.spacing_mut().button_padding = Vec2::new(4., 3.);
                        ui.horizontal(|ui| {
                            let label_width = (ui.available_width() - 74.).max(75.);
                            ui.add_sized(
                                [18., 24.],
                                egui::Label::new(
                                    RichText::new(format!("{:02}", index + 1))
                                        .size(10.)
                                        .monospace()
                                        .color(MUTED),
                                ),
                            );
                            ui.add_sized(
                                [label_width, 24.],
                                egui::Label::new(RichText::new(effect_name(*effect)).size(12.))
                                    .truncate(),
                            )
                            .on_hover_text(effect_name(*effect));
                            if order_arrow_button(ui, Icon::ChevronUp, index > 0, "Processar antes")
                                .clicked()
                            {
                                movement = Some((index, index - 1));
                            }
                            if order_arrow_button(
                                ui,
                                Icon::ChevronDown,
                                index + 1 < order.0.len(),
                                "Processar depois",
                            )
                            .clicked()
                            {
                                movement = Some((index, index + 1));
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Intensidade").size(10.).color(MUTED));
                            ui.spacing_mut().slider_width = (ui.available_width() - 55.).max(30.);
                            let mut percent = mix[*effect as usize] * 100.;
                            if ui
                                .add(
                                    egui::Slider::new(&mut percent, 0.0..=100.)
                                        .suffix("%")
                                        .fixed_decimals(0),
                                )
                                .changed()
                            {
                                mix[*effect as usize] = percent / 100.;
                                changed = true;
                            }
                        });
                    });
            });
        }
        if let Some((from, to)) = movement {
            order.0.swap(from, to);
            changed = true;
        }
        ui.add_space(8.);
        ui.label(
            RichText::new("Pitch e formante compartilham um bloco. Os dois filtros também.")
                .size(11.)
                .color(MUTED),
        );
        ui.label(
            RichText::new("Teto de segurança sempre ao final.")
                .size(11.)
                .color(MUTED),
        );
    });
    changed
}
fn order_arrow_button(
    ui: &mut egui::Ui,
    icon: Icon,
    enabled: bool,
    tooltip: &str,
) -> egui::Response {
    let response = ui.add_enabled(enabled, egui::Button::new("").min_size(Vec2::splat(22.)));
    art::paint_icon(
        ui.painter(),
        response.rect.shrink(4.),
        icon,
        if enabled {
            TEXT
        } else {
            MUTED.gamma_multiply(0.4)
        },
    );
    response.on_hover_text(tooltip)
}
fn parameter(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    suffix: &str,
) -> bool {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(105., 26.),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.label(RichText::new(label).size(12.).color(MUTED));
            },
        );
        ui.scope(|ui| {
            ui.spacing_mut().slider_width = (ui.available_width() - 85.).max(90.);
            ui.add(egui::Slider::new(value, range).suffix(suffix))
                .changed()
        })
        .inner
    })
    .inner
}
fn icon_button(ui: &mut egui::Ui, icon: Icon, active: bool, tooltip: &str) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(44., 40.), egui::Sense::click());
    if active || response.hovered() {
        ui.painter().rect_filled(
            rect,
            7.,
            if active {
                Color32::from_rgb(0, 83, 86)
            } else {
                Color32::from_rgb(38, 46, 48)
            },
        );
    }
    art::paint_icon(
        ui.painter(),
        rect.shrink2(Vec2::new(11., 9.)),
        icon,
        if active { ACCENT } else { MUTED },
    );
    response
        .on_hover_text(tooltip)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}
fn switch(ui: &mut egui::Ui, value: &mut bool, label: &str) -> bool {
    ui.horizontal(|ui| {
        let (rect, response) = ui.allocate_exact_size(Vec2::new(31., 18.), egui::Sense::click());
        let changed = response.clicked();
        if changed {
            *value = !*value;
        }
        ui.painter().rect_filled(
            rect,
            9.,
            if *value {
                ACCENT
            } else {
                Color32::from_rgb(55, 65, 67)
            },
        );
        ui.painter().circle_filled(
            egui::pos2(
                if *value {
                    rect.right() - 9.
                } else {
                    rect.left() + 9.
                },
                rect.center().y,
            ),
            6.,
            if *value {
                BG
            } else {
                Color32::from_rgb(180, 190, 192)
            },
        );
        if ui
            .add(egui::Label::new(RichText::new(label).size(12.)).sense(egui::Sense::click()))
            .clicked()
        {
            *value = !*value;
            return true;
        }
        changed
    })
    .inner
}
#[cfg(not(windows))]
fn native_options(qa_size: Option<[f32; 2]>, _qa_software: bool) -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("voice app")
            .with_inner_size(qa_size.unwrap_or([1280., 820.]))
            .with_min_inner_size([1080., 720.]),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    }
}

#[cfg(windows)]
fn native_options(qa_size: Option<[f32; 2]>, qa_software: bool) -> eframe::NativeOptions {
    use eframe::{egui_wgpu, wgpu};

    let mut setup = egui_wgpu::WgpuSetupCreateNew::without_display_handle();
    setup.instance_descriptor.backends = wgpu::Backends::DX12;
    // FXC is supplied by Windows; the application does not distribute DXC DLLs.
    setup
        .instance_descriptor
        .backend_options
        .dx12
        .shader_compiler = wgpu::Dx12Compiler::Fxc;
    if qa_software {
        setup.native_adapter_selector = Some(std::sync::Arc::new(|adapters, surface| {
            adapters
                .iter()
                .find(|adapter| {
                    let info = adapter.get_info();
                    info.backend == wgpu::Backend::Dx12
                        && info.device_type == wgpu::DeviceType::Cpu
                        && surface.is_none_or(|surface| adapter.is_surface_supported(surface))
                })
                .cloned()
                .ok_or_else(|| {
                    "QA requires a compatible DX12 software adapter; GPU fallback is disabled"
                        .to_owned()
                })
        }));
    }
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("voice app")
            .with_inner_size(qa_size.unwrap_or([1280., 820.]))
            .with_min_inner_size([1080., 720.]),
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: eframe::WgpuConfiguration {
            wgpu_setup: setup.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[cfg(windows)]
fn report_qa_renderer(
    cc: &eframe::CreationContext<'_>,
    qa_software: bool,
    path: Option<&std::path::Path>,
) -> Result<()> {
    use eframe::wgpu;
    use std::io::Write as _;

    let state = cc
        .wgpu_render_state
        .as_ref()
        .context("QA requires an initialized WGPU renderer")?;
    let info = state.adapter.get_info();
    ensure!(
        info.backend == wgpu::Backend::Dx12,
        "QA renderer did not initialize the DX12 backend"
    );
    if qa_software {
        ensure!(
            info.device_type == wgpu::DeviceType::Cpu,
            "QA renderer did not initialize a software adapter"
        );
    }
    if let Some(path) = path {
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .context("cannot create the requested QA renderer report")?;
        serde_json::to_writer_pretty(
            &mut output,
            &serde_json::json!({
                "report_version": 1,
                "renderer": "wgpu",
                "backend": format!("{:?}", info.backend),
                "device_type": format!("{:?}", info.device_type),
                "adapter_name": info.name,
                "adapter_vendor": info.vendor,
                "adapter_device": info.device,
                "driver": info.driver,
                "driver_info": info.driver_info,
                "software_requested": qa_software,
            }),
        )?;
        output.write_all(b"\n")?;
        output.sync_all()?;
    }
    Ok(())
}

fn run() -> Result<()> {
    let mut paths = Paths::discover()?;
    let mut smoke = None;
    let mut qa_size = None;
    let mut screenshot = None;
    let mut qa_software = false;
    let mut qa_report = None;
    let mut page = Page::Voices;
    let mut recorder_source = RecordingSource::ProcessedVoice;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => {
                paths.data = PathBuf::from(args.next().context("--data-dir requires a path")?)
            }
            "--socket" => {
                paths.socket = PathBuf::from(args.next().context("--socket requires a path")?)
            }
            "--smoke-seconds" => {
                smoke = Some(
                    args.next()
                        .context("--smoke-seconds requires a number")?
                        .parse::<f32>()?,
                )
            }
            "--screenshot" => {
                screenshot = Some(PathBuf::from(
                    args.next().context("--screenshot requires a path")?,
                ))
            }
            "--qa-size" => {
                let size = args.next().context("--qa-size requires WIDTHxHEIGHT")?;
                let (width, height) = size
                    .split_once('x')
                    .context("--qa-size requires WIDTHxHEIGHT with integer dimensions")?;
                let width = width
                    .parse::<u32>()
                    .context("--qa-size width must be an integer")?;
                let height = height
                    .parse::<u32>()
                    .context("--qa-size height must be an integer")?;
                if !(1080..=3840).contains(&width) || !(720..=2160).contains(&height) {
                    anyhow::bail!("--qa-size must be within 1080x720 and 3840x2160");
                }
                qa_size = Some([width as f32, height as f32]);
            }
            "--qa-software-renderer" => qa_software = true,
            "--qa-report" => {
                qa_report = Some(PathBuf::from(
                    args.next().context("--qa-report requires a path")?,
                ));
            }
            "--recorder-source" => {
                recorder_source = match args.next().as_deref() {
                    Some("processed-voice") => RecordingSource::ProcessedVoice,
                    Some("desktop") => RecordingSource::Desktop,
                    _ => anyhow::bail!("--recorder-source requires processed-voice or desktop"),
                };
            }
            "--page" => {
                page = match args.next().as_deref() {
                    Some("voices") => Page::Voices,
                    Some("soundboard") => Page::Soundboard,
                    Some("lab") => Page::Lab,
                    Some("recorder") => Page::Recorder,
                    Some("settings") => Page::Settings,
                    _ => anyhow::bail!("unknown page"),
                }
            }
            "--help" | "-h" => {
                println!(
                    "voice-app [--data-dir PATH] [--socket PATH] [--recorder-source processed-voice|desktop]\nQA: --smoke-seconds N --screenshot PATH --page voices|soundboard|lab|recorder|settings [--qa-size WIDTHxHEIGHT (requires --smoke-seconds)]\nWindows QA: --qa-software-renderer --qa-report PATH (both require --smoke-seconds)"
                );
                return Ok(());
            }
            _ => anyhow::bail!("unknown argument: {arg}"),
        }
    }
    if qa_size.is_some() && smoke.is_none() {
        anyhow::bail!("--qa-size requires --smoke-seconds");
    }
    if qa_software || qa_report.is_some() {
        ensure!(
            smoke.is_some_and(|seconds| seconds.is_finite() && seconds > 0.0),
            "Windows renderer QA requires finite positive --smoke-seconds"
        );
        ensure!(
            cfg!(windows),
            "--qa-software-renderer and --qa-report require Windows"
        );
    }
    let service = if client::send(&paths.socket, Command::Status).is_ok() {
        None
    } else {
        Some(voice_engine::spawn_service(paths.clone())?)
    };
    let options = native_options(qa_size, qa_software);
    let initialize = move |cc: &eframe::CreationContext<'_>| -> Result<App> {
        #[cfg(windows)]
        if qa_software || qa_report.is_some() {
            report_qa_renderer(cc, qa_software, qa_report.as_deref())?;
        }
        Ok(App::new(
            cc,
            paths,
            service,
            smoke,
            screenshot,
            page,
            recorder_source,
        ))
    };
    #[cfg(target_os = "linux")]
    if smoke.is_none() {
        return desktop::run(options, initialize);
    }
    eframe::run_native(
        "voice-app",
        options,
        Box::new(move |cc| {
            Ok(Box::new(
                initialize(cc).map_err(anyhow::Error::into_boxed_dyn_error)?,
            ))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}
fn main() {
    #[cfg(windows)]
    let automated_qa = std::env::args().any(|argument| {
        matches!(
            argument.as_str(),
            "--smoke-seconds" | "--qa-software-renderer" | "--qa-report"
        )
    });
    if let Err(e) = run() {
        eprintln!("voice-app: {e:#}");
        #[cfg(windows)]
        if !automated_qa {
            rfd::MessageDialog::new()
                .set_title("Voice App")
                .set_description(format!("Não foi possível abrir o aplicativo: {e:#}"))
                .set_level(rfd::MessageLevel::Error)
                .show();
        }
        std::process::exit(1);
    }
}

#[cfg(test)]
mod granular_control_tests {
    use super::*;

    #[test]
    fn drawing_natural_controls_preserves_larger_stored_cli_values() {
        let mut settings = DspSettings {
            granular_mode: GranularMode::Natural,
            granular_mix: 0.5,
            granular_pitch_semitones: 12.,
            granular_grain_ms: 80.,
            ..Default::default()
        };
        let original = settings;
        let ctx = egui::Context::default();
        for _ in 0..2 {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                assert!(!granular_controls(ui, &mut settings));
            });
            output.drop_without_applying_deltas();
            assert_eq!(settings, original);
        }
    }
}

#[cfg(test)]
mod windows_repaint_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn idle_window_waits_for_poll_deadlines_without_a_ten_hz_timer() {
        let idle = json!({"audio_running": false, "playing": 0});
        assert_eq!(
            windows_repaint_delay(&idle, false, false, None, None),
            Duration::from_millis(400)
        );
        assert_eq!(
            windows_repaint_delay(
                &idle,
                false,
                false,
                Some(Duration::from_millis(300)),
                Some(Duration::from_secs(1)),
            ),
            Duration::from_millis(300)
        );
        assert_eq!(
            windows_repaint_delay(&idle, false, false, None, Some(Duration::from_millis(200))),
            Duration::from_millis(200)
        );
    }

    #[test]
    fn every_live_audio_source_keeps_meter_updates_within_two_hundred_ms() {
        for active in [
            json!({"audio_running": true, "muted": true}),
            json!({"audio_connecting": true}),
            json!({"recording": true}),
            json!({"desktop": {"active": true}}),
            json!({"playing": 1}),
        ] {
            assert_eq!(
                windows_repaint_delay(&active, false, false, None, None),
                Duration::from_millis(200),
                "{active}"
            );
        }
    }

    #[test]
    fn edits_and_timed_qa_keep_the_existing_fast_deadline() {
        let idle = json!({"audio_running": false});
        let active = json!({"audio_running": true});
        for status in [&idle, &active] {
            assert_eq!(
                windows_repaint_delay(status, true, false, None, None),
                Duration::from_millis(100)
            );
            assert_eq!(
                windows_repaint_delay(status, false, true, None, None),
                Duration::from_millis(100)
            );
        }
    }

    #[test]
    fn overdue_or_pending_poll_cannot_create_a_zero_delay_repaint_loop() {
        let idle = Value::Null;
        assert_eq!(
            windows_repaint_delay(&idle, false, false, Some(Duration::ZERO), None),
            Duration::from_millis(100)
        );
        // In-flight requests have no next-poll deadline. Their replies wake egui;
        // merely waiting for IPC must not keep the old fast idle repaint timer.
        assert_eq!(
            windows_repaint_delay(&idle, false, false, None, None),
            Duration::from_millis(400)
        );
    }
}

#[cfg(test)]
mod virtual_output_tests {
    use super::*;

    fn target(render: &str, capture: &str) -> voice_core::VirtualMicrophoneTarget {
        voice_core::VirtualMicrophoneTarget {
            provider: "vb_cable".into(),
            render_device: render.into(),
            capture_device: capture.into(),
            render_description: "CABLE Input".into(),
            capture_description: "CABLE Output".into(),
        }
    }

    #[test]
    fn changing_virtual_routing_is_a_pending_audio_configuration_change() {
        let original = AudioConfig::default();
        let mut changed = original.clone();
        changed.virtual_output_device = Some("owned-id".into());
        assert!(!same_audio_config(&original, &changed));
        assert!(same_audio_config(&changed, &changed));
    }

    #[test]
    fn explicit_virtual_selection_preserves_the_headphones_and_can_be_disabled() {
        let mut config = AudioConfig {
            input_device: Some("microphone".into()),
            output_device: Some("headphones".into()),
            ..Default::default()
        };
        let targets = [target("vb-render-id", "vb-capture-id")];
        assert!(set_virtual_output(
            &mut config,
            Some("vb-render-id"),
            &targets
        ));
        assert_eq!(
            config.virtual_output_device.as_deref(),
            Some("vb-render-id")
        );
        assert!(!set_virtual_output(
            &mut config,
            Some("vb-render-id"),
            &targets
        ));
        assert!(set_virtual_output(&mut config, None, &targets));
        assert!(config.virtual_output_device.is_none());
        assert_eq!(config.input_device.as_deref(), Some("microphone"));
        assert_eq!(config.output_device.as_deref(), Some("headphones"));
    }

    #[test]
    fn missing_virtual_device_never_enables_or_replaces_a_saved_route() {
        let mut config = AudioConfig::default();
        assert!(!set_virtual_output(&mut config, Some("missing-id"), &[]));
        assert!(!set_virtual_output(&mut config, Some(""), &[]));
        assert!(config.virtual_output_device.is_none());
        config.virtual_output_device = Some("saved-owned-id".into());
        let targets = [target("different-cable", "different-capture")];
        assert!(!set_virtual_output(
            &mut config,
            Some("saved-owned-id"),
            &targets
        ));
        assert_eq!(
            config.virtual_output_device.as_deref(),
            Some("saved-owned-id")
        );
        assert_eq!(
            virtual_output_selection_label(&targets, config.virtual_output_device.as_deref()),
            "Indisponível · saved-owned-id",
        );
    }

    #[test]
    fn selecting_between_identically_named_cables_uses_exact_render_ids() {
        let targets = [
            target("render-a", "capture-a"),
            target("render-b", "capture-b"),
        ];
        let mut config = AudioConfig::default();
        assert!(set_virtual_output(&mut config, Some("render-b"), &targets));
        assert_eq!(config.virtual_output_device.as_deref(), Some("render-b"));
        assert_eq!(
            virtual_output_selection_label(&targets, Some("render-b")),
            "CABLE Input · VB-CABLE",
        );
        assert!(!set_virtual_output(
            &mut config,
            Some("capture-a"),
            &targets
        ));
        assert_eq!(config.virtual_output_device.as_deref(), Some("render-b"));
    }

    #[test]
    fn saved_and_legacy_audio_configuration_never_auto_enables_a_detected_cable() {
        let targets = [target("render-a", "capture-a")];
        let mut legacy: AudioConfig = serde_json::from_value(serde_json::json!({
            "input_device": "microphone", "output_device": "headphones"
        }))
        .unwrap();
        assert!(legacy.virtual_output_device.is_none());
        assert_eq!(virtual_output_selection_label(&targets, None), "Desligado");
        assert!(!set_virtual_output(&mut legacy, None, &targets));

        assert!(set_virtual_output(&mut legacy, Some("render-a"), &targets));
        let restored: AudioConfig =
            serde_json::from_value(serde_json::to_value(&legacy).unwrap()).unwrap();
        assert!(same_audio_config(&legacy, &restored));
        assert_eq!(restored.output_device.as_deref(), Some("headphones"));
        assert_eq!(restored.virtual_output_device.as_deref(), Some("render-a"));
    }
}
