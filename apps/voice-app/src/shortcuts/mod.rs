mod portal;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use voice_engine::{
    Paths, client, persist_private_file,
    protocol::{Command, MAX_VOICE_HOLDS},
};

use super::{RepaintTarget, request_repaint};
use portal::Portal;

pub(super) const LABELS: [&str; 4] = [
    "Trocar para a voz escolhida",
    "Tocar o som escolhido",
    "Parar todos os sons",
    "Silenciar/reativar o microfone",
];
pub(super) const ACTIONS: [&str; LABELS.len()] =
    ["select-voice", "play-sound", "stop-sounds", "toggle-mute"];
type Triggers = BTreeMap<String, Option<String>>;
const CONFIG_LIMIT: u64 = 2 * 1024 * 1024;
const ITEM_LIMIT: usize = 1024;
const RENEW_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Config {
    pub enabled: bool,
    pub voice_id: Option<String>,
    pub clip_id: Option<String>,
    pub board_id: String,
    pub voices: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub hold_voices: BTreeSet<String>,
    pub sounds: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub hold_sounds: BTreeSet<String>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub pause_sounds: BTreeSet<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            voice_id: None,
            clip_id: None,
            board_id: "default".into(),
            voices: BTreeMap::new(),
            hold_voices: BTreeSet::new(),
            sounds: BTreeMap::new(),
            hold_sounds: BTreeSet::new(),
            pause_sounds: BTreeSet::new(),
        }
    }
}

impl Config {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.voices.len() + self.sounds.len() <= ITEM_LIMIT,
            "O limite é de {ITEM_LIMIT} atalhos individuais."
        );
        ensure!(
            self.hold_voices
                .iter()
                .all(|id| self.voices.contains_key(id)),
            "O modo de segurar requer um atalho individual de voz."
        );
        ensure!(
            self.hold_sounds
                .iter()
                .all(|id| self.sounds.contains_key(id)),
            "Segurar para repetir requer um atalho individual de som."
        );
        ensure!(
            self.pause_sounds.len() <= ITEM_LIMIT,
            "O limite é de {ITEM_LIMIT} sons com pausa."
        );
        ensure!(
            self.pause_sounds.is_disjoint(&self.hold_sounds),
            "Um som só pode usar um modo de reprodução por vez."
        );
        for id in [
            self.voice_id.as_deref(),
            self.clip_id.as_deref(),
            Some(&self.board_id),
        ]
        .into_iter()
        .flatten()
        .chain(
            self.voices
                .keys()
                .chain(self.sounds.keys())
                .chain(self.pause_sounds.iter())
                .map(String::as_str),
        ) {
            ensure!(
                !id.is_empty()
                    && id.len() <= 128
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
                "Identificador inválido nos atalhos globais."
            );
        }
        for label in self.voices.values().chain(self.sounds.values()) {
            ensure!(
                !label.trim().is_empty()
                    && label.chars().count() <= 264
                    && !label.chars().any(char::is_control),
                "Nome inválido nos atalhos individuais."
            );
        }
        Ok(())
    }

    fn actions(&self) -> Vec<(String, String)> {
        let mut actions: Vec<_> = ACTIONS
            .into_iter()
            .zip(LABELS)
            .map(|(id, label)| (id.to_owned(), label.to_owned()))
            .collect();
        for (id, name) in &self.voices {
            let label = if self.hold_voices.contains(id) {
                "Segurar para usar"
            } else {
                "Selecionar voz"
            };
            actions.push((format!("voice-{id}"), format!("{label} · {name}")));
        }
        for (id, name) in &self.sounds {
            let label = if self.hold_sounds.contains(id) {
                "Segurar para repetir"
            } else if self.pause_sounds.contains(id) {
                "Tocar / pausar"
            } else {
                "Tocar som"
            };
            actions.push((format!("sound-{id}"), format!("{label} · {name}")));
        }
        actions
    }

    fn has_holds(&self) -> bool {
        !self.hold_voices.is_empty() || !self.hold_sounds.is_empty()
    }

    fn held_target<'a>(&self, action: &'a str) -> Option<(HoldKind, &'a str)> {
        match action.split_once('-')? {
            ("voice", id) if self.hold_voices.contains(id) => Some((HoldKind::Voice, id)),
            ("sound", id) if self.hold_sounds.contains(id) => Some((HoldKind::Sound, id)),
            _ => None,
        }
    }

    fn command(&self, action: &str) -> Result<Command, &'static str> {
        let play = |id: &str| {
            if self.pause_sounds.contains(id) {
                Command::ToggleSoundPause {
                    id: id.to_owned(),
                    looped: false,
                }
            } else {
                Command::Play {
                    id: id.to_owned(),
                    preview: false,
                    looped: false,
                    overlap: false,
                    gain: 1.0,
                }
            }
        };
        match action {
            "select-voice" => Ok(Command::SelectPreset {
                id: self
                    .voice_id
                    .clone()
                    .ok_or("Escolha uma voz para o atalho.")?,
            }),
            "play-sound" => Ok(play(
                self.clip_id
                    .as_deref()
                    .ok_or("Escolha um som para o atalho.")?,
            )),
            "stop-sounds" => Ok(Command::StopSounds),
            "toggle-mute" => Ok(Command::ToggleMute),
            _ => {
                if let Some(id) = action.strip_prefix("voice-")
                    && self.voices.contains_key(id)
                {
                    return Ok(Command::SelectPreset { id: id.to_owned() });
                }
                if let Some(id) = action.strip_prefix("sound-")
                    && self.sounds.contains_key(id)
                {
                    return Ok(play(id));
                }
                Err("Atalho desconhecido.")
            }
        }
    }
}

#[derive(Clone, Default)]
pub(super) enum State {
    #[default]
    Disabled,
    Connecting,
    Active(Arc<Triggers>),
    Failed(String),
}

#[derive(Default)]
struct Status {
    state: State,
    action_error: Option<String>,
}

struct Worker {
    cancel: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

pub(super) struct Shortcuts {
    file: PathBuf,
    socket: PathBuf,
    repaint: RepaintTarget,
    config: Arc<Mutex<Arc<Config>>>,
    bindings_revision: Arc<AtomicU64>,
    status: Arc<Mutex<Status>>,
    worker: Option<Worker>,
    pub pause_dispatch: Arc<PauseDispatch>,
}

// Order local card and global-key requests across the two IPC workers. When a
// clip leaves pause mode, drain an in-flight toggle before discarding its cursor.
#[derive(Default)]
pub(super) struct PauseDispatch {
    command: Mutex<()>,
    changing: Mutex<Option<String>>,
}

impl PauseDispatch {
    pub fn changing(&self, id: Option<String>) {
        *self.changing.lock().unwrap() = id;
    }

    pub fn send(
        &self,
        socket: &Path,
        command: Command,
        enabled: impl FnOnce(&str) -> bool,
    ) -> Result<serde_json::Value> {
        if matches!(
            command,
            Command::ToggleSoundPause { .. } | Command::StopPausableSound { .. }
        ) {
            let _order = self.command.lock().unwrap();
            if let Command::ToggleSoundPause { id, .. } = &command
                && (self.changing.lock().unwrap().as_deref() == Some(id.as_str()) || !enabled(id))
            {
                return Ok(serde_json::Value::Null);
            }
            return client::send(socket, command);
        }
        client::send(socket, command)
    }
}

impl Shortcuts {
    pub fn new(paths: &Paths, repaint: RepaintTarget, pause_dispatch: Arc<PauseDispatch>) -> Self {
        let file = paths.data.join("ui-shortcuts.json");
        let mut status = Status::default();
        let config = match read_config(&file) {
            Ok(config) => config,
            Err(err) => {
                status.state = State::Failed(format!("Não foi possível ler os atalhos: {err:#}"));
                Config::default()
            }
        };
        let enabled = config.enabled;
        let mut shortcuts = Self {
            file,
            socket: paths.socket.clone(),
            repaint,
            config: Arc::new(Mutex::new(Arc::new(config))),
            bindings_revision: Arc::new(AtomicU64::new(0)),
            status: Arc::new(Mutex::new(status)),
            worker: None,
            pause_dispatch,
        };
        if enabled && let Err(err) = shortcuts.start() {
            shortcuts.status.lock().unwrap().state = State::Failed(format!("{err:#}"));
        }
        shortcuts
    }

    pub fn config(&self) -> Config {
        (*self.snapshot()).clone()
    }

    pub fn snapshot(&self) -> Arc<Config> {
        Arc::clone(&self.config.lock().unwrap())
    }

    pub fn status(&self) -> (State, Option<String>) {
        let status = self.status.lock().unwrap();
        (status.state.clone(), status.action_error.clone())
    }

    pub fn save(&self, config: Config) -> Result<()> {
        config.validate()?;
        let mut bytes = serde_json::to_vec_pretty(&config)?;
        bytes.push(b'\n');
        check_file_size(bytes.len())?;
        persist_private_file(&self.file, &bytes).context("Salvar atalhos globais")?;
        let mut previous = self.config.lock().unwrap();
        if previous.voices != config.voices
            || previous.sounds != config.sounds
            || previous.hold_voices != config.hold_voices
            || previous.hold_sounds != config.hold_sounds
            || previous
                .pause_sounds
                .symmetric_difference(&config.pause_sounds)
                .any(|id| config.sounds.contains_key(id))
        {
            self.bindings_revision.fetch_add(1, Ordering::Release);
        }
        *previous = Arc::new(config);
        Ok(())
    }

    pub fn enable(&mut self) -> Result<()> {
        self.ensure_stopped()?;
        let mut config = self.config();
        if !config.enabled {
            config.enabled = true;
            self.save(config)?;
        }
        self.start()
    }

    pub fn disable(&mut self) -> Result<()> {
        let mut config = self.config();
        config.enabled = false;
        self.save(config)?;
        if let Some(worker) = &self.worker {
            worker.cancel.store(true, Ordering::Release);
        }
        *self.status.lock().unwrap() = Status::default();
        Ok(())
    }

    fn ensure_stopped(&mut self) -> Result<()> {
        if let Some(worker) = &self.worker {
            ensure!(
                worker.thread.is_finished(),
                "A sessão de atalhos ainda está encerrando. Tente novamente em instantes."
            );
            self.worker = None;
        }
        Ok(())
    }

    fn start(&mut self) -> Result<()> {
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let config = self.config.clone();
        let bindings_revision = self.bindings_revision.clone();
        let status = self.status.clone();
        let socket = self.socket.clone();
        let pause_dispatch = self.pause_dispatch.clone();
        let repaint = self.repaint.clone();
        *status.lock().unwrap() = Status {
            state: State::Connecting,
            action_error: None,
        };
        let thread = thread::Builder::new()
            .name("voice-shortcuts".into())
            .spawn(move || {
                let cancelled = || worker_cancel.load(Ordering::Acquire);
                let update = |state| {
                    let mut status = status.lock().unwrap();
                    if !cancelled() {
                        status.state = state;
                        drop(status);
                        request_repaint(&repaint);
                    }
                };
                let run = || -> Result<()> {
                    while !cancelled() {
                        let (snapshot, revision) = {
                            let config = config.lock().unwrap();
                            (
                                Arc::clone(&config),
                                bindings_revision.load(Ordering::Acquire),
                            )
                        };
                        let obsolete =
                            || cancelled() || bindings_revision.load(Ordering::Acquire) != revision;
                        update(State::Connecting);
                        let mut held = HeldShortcuts::default();
                        let send = |command| {
                            pause_dispatch
                                .send(&socket, command, |id| {
                                    config.lock().unwrap().pause_sounds.contains(id)
                                })
                                .map(|_| ())
                        };
                        let result = listen(&snapshot, &obsolete, &update, |event| {
                            let current = {
                                let config = config.lock().unwrap();
                                if obsolete() || !config.enabled {
                                    return;
                                }
                                Arc::clone(&config)
                            };
                            let outcome = held.dispatch(event, &current, &send);
                            if matches!(outcome, Ok(false)) {
                                return;
                            }
                            let mut status = status.lock().unwrap();
                            if !obsolete() {
                                status.action_error = outcome.err().map(|e| format!("{e:#}"));
                                drop(status);
                                request_repaint(&repaint);
                            }
                        });
                        let cleanup = held.release_all(&send);
                        if !obsolete() {
                            result.and(cleanup)?;
                        }
                    }
                    Ok(())
                };
                if let Err(err) = run() {
                    update(State::Failed(format!("{err:#}")));
                }
            });
        match thread {
            Ok(thread) => self.worker = Some(Worker { cancel, thread }),
            Err(err) => {
                let message = format!("Não foi possível iniciar os atalhos: {err}");
                self.status.lock().unwrap().state = State::Failed(message.clone());
                anyhow::bail!(message);
            }
        }
        Ok(())
    }
}

// BindShortcuts can only be called once per portal session. Dropping this
// connection before registering the new set keeps exactly one listener alive.
fn listen(
    config: &Arc<Config>,
    obsolete: &impl Fn() -> bool,
    update: &impl Fn(State),
    mut dispatch: impl FnMut(ShortcutEvent),
) -> Result<()> {
    let mut portal = Portal::connect()?;
    let triggers = portal.bind(Arc::clone(config), "", obsolete)?;
    update(State::Active(Arc::new(triggers)));
    let mut next_renewal = Instant::now() + RENEW_INTERVAL;
    while !obsolete() {
        let activations = portal.poll(Duration::from_millis(150))?;
        if let Some(triggers) = portal.take_triggers() {
            update(State::Active(Arc::new(triggers)));
        }
        for event in activations {
            dispatch(event);
        }
        if config.has_holds() && Instant::now() >= next_renewal {
            dispatch(ShortcutEvent::Renew);
            next_renewal = Instant::now() + RENEW_INTERVAL;
        }
    }
    Ok(())
}

#[derive(Debug)]
enum ShortcutEvent {
    Pressed(String),
    Released(String),
    ResetHolds,
    Renew,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HoldKind {
    Voice,
    Sound,
}

impl HoldKind {
    fn end(self, token: String) -> Command {
        match self {
            Self::Voice => Command::EndVoiceHold { token },
            Self::Sound => Command::EndSoundHold { token },
        }
    }
}

struct HeldPress {
    action: String,
    token: String,
    kind: HoldKind,
}

#[derive(Default)]
struct HeldShortcuts {
    // Oldest first, so closing the session never briefly reactivates an older voice.
    presses: Vec<HeldPress>,
    pause_keys_down: BTreeSet<String>,
}

impl HeldShortcuts {
    fn dispatch(
        &mut self,
        event: ShortcutEvent,
        config: &Config,
        send: &impl Fn(Command) -> Result<()>,
    ) -> Result<bool> {
        match event {
            ShortcutEvent::Pressed(action) => {
                let Some((kind, id)) = config.held_target(&action) else {
                    let command = config.command(&action).map_err(anyhow::Error::msg)?;
                    if matches!(command, Command::ToggleSoundPause { .. })
                        && !self.pause_keys_down.insert(action)
                    {
                        return Ok(false);
                    }
                    send(command)?;
                    return Ok(true);
                };
                if self.presses.iter().any(|press| press.action == action) {
                    return Ok(false);
                }
                let limit = match kind {
                    HoldKind::Voice => MAX_VOICE_HOLDS,
                    HoldKind::Sound => voice_library::MAX_PLAYING_CLIPS,
                };
                ensure!(
                    self.presses
                        .iter()
                        .filter(|press| press.kind == kind)
                        .count()
                        < limit,
                    "Limite de atalhos simultâneos desse tipo atingido."
                );
                let token = portal::token();
                let id = id.to_owned();
                let command = match kind {
                    HoldKind::Voice => Command::BeginVoiceHold {
                        id,
                        token: token.clone(),
                    },
                    HoldKind::Sound => Command::BeginSoundHold {
                        id,
                        token: token.clone(),
                    },
                };
                if let Err(error) = send(command) {
                    // The engine may have applied the command before an IPC reply was lost.
                    let _ = send(kind.end(token));
                    return Err(error);
                }
                self.presses.push(HeldPress {
                    action,
                    token,
                    kind,
                });
                Ok(true)
            }
            ShortcutEvent::Released(action) => {
                self.pause_keys_down.remove(&action);
                let Some(index) = self.presses.iter().position(|press| press.action == action)
                else {
                    return Ok(false);
                };
                let press = self.presses.remove(index);
                send(press.kind.end(press.token))?;
                Ok(true)
            }
            ShortcutEvent::ResetHolds => {
                self.release_all(send)?;
                Ok(false)
            }
            ShortcutEvent::Renew => {
                let mut voices = Vec::new();
                let mut sounds = Vec::new();
                for press in &self.presses {
                    match press.kind {
                        HoldKind::Voice => voices.push(press.token.clone()),
                        HoldKind::Sound => sounds.push(press.token.clone()),
                    }
                }
                // Attempt both leases, even when one kind returns an error.
                let voice_result = if voices.is_empty() {
                    Ok(())
                } else {
                    send(Command::RenewVoiceHolds { tokens: voices })
                };
                if !sounds.is_empty() {
                    send(Command::RenewSoundHolds { tokens: sounds })?;
                }
                voice_result?;
                Ok(false)
            }
        }
    }

    fn release_all(&mut self, send: &impl Fn(Command) -> Result<()>) -> Result<()> {
        self.pause_keys_down.clear();
        self.presses
            .drain(..)
            .try_for_each(|press| send(press.kind.end(press.token)))
    }
}

fn check_file_size(size: usize) -> Result<()> {
    ensure!(
        size as u64 <= CONFIG_LIMIT,
        "O arquivo de atalhos ultrapassa 2 MiB."
    );
    Ok(())
}

fn read_config(path: &std::path::Path) -> Result<Config> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Config::default()),
        Err(err) => return Err(err.into()),
    };
    let mut bytes = Vec::new();
    file.take(CONFIG_LIMIT + 1).read_to_end(&mut bytes)?;
    check_file_size(bytes.len())?;
    let config: Config = serde_json::from_slice(&bytes)?;
    config.validate()?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_shortcuts_retain_their_portal_ids_and_targets() -> Result<()> {
        let config: Config = serde_json::from_str(
            r#"{"enabled":true,"voice_id":"builtin.deep","clip_id":"clip-123","board_id":"default"}"#,
        )?;
        config.validate()?;
        assert!(config.hold_voices.is_empty());
        assert!(config.hold_sounds.is_empty());
        assert!(config.pause_sounds.is_empty());
        assert!(serde_json::to_value(&config)?.get("pause_sounds").is_none());
        assert_eq!(
            config
                .actions()
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
            ACTIONS
        );
        assert!(
            matches!(config.command("select-voice"), Ok(Command::SelectPreset { id }) if id == "builtin.deep")
        );
        assert!(
            matches!(config.command("play-sound"), Ok(Command::Play { id, .. }) if id == "clip-123")
        );
        assert!(matches!(
            config.command("stop-sounds"),
            Ok(Command::StopSounds)
        ));
        assert!(matches!(
            config.command("toggle-mute"),
            Ok(Command::ToggleMute)
        ));
        Ok(())
    }

    #[test]
    fn individual_targets_survive_rename_reordering_and_round_trip() -> Result<()> {
        let mut config = Config::default();
        for id in ["z", "a"] {
            config.voices.insert(id.into(), "Mesmo nome".into());
            config.sounds.insert(id.into(), "Mesmo nome".into());
        }
        config.voices.insert("z".into(), "Novo nome".into());
        let mut loaded: Config = serde_json::from_slice(&serde_json::to_vec(&config)?)?;
        assert_eq!(loaded, config);
        for id in ["z", "a"] {
            assert!(
                matches!(loaded.command(&format!("voice-{id}")), Ok(Command::SelectPreset { id: actual }) if actual == id)
            );
            assert!(
                matches!(loaded.command(&format!("sound-{id}")), Ok(Command::Play { id: actual, preview: false, looped: false, overlap: false, gain: 1.0 }) if actual == id)
            );
        }
        loaded.voices.remove("z");
        assert!(loaded.command("voice-z").is_err());
        assert!(loaded.command("sound-z").is_ok());
        assert!(!loaded.actions().iter().any(|(id, _)| id == "voice-z"));
        Ok(())
    }

    #[test]
    fn bounds_apply_to_individual_targets_on_load_and_save() {
        let mut config = Config::default();
        config.voices.insert("bad/id".into(), "Nome".into());
        assert!(config.validate().is_err());
        config.voices.clear();
        config
            .sounds
            .insert("clip-1".into(), "quebra\nde linha".into());
        assert!(config.validate().is_err());
        config.sounds.clear();
        for index in 0..ITEM_LIMIT {
            config.voices.insert(format!("v-{index}"), "Voz".into());
        }
        assert!(config.validate().is_ok());
        config.sounds.insert("clip-1".into(), "Som".into());
        assert!(config.validate().is_err());
        assert!(check_file_size(CONFIG_LIMIT as usize).is_ok());
        assert!(check_file_size(CONFIG_LIMIT as usize + 1).is_err());
    }

    #[test]
    fn pause_mode_is_per_clip_and_independent_of_individual_bindings() -> Result<()> {
        let mut config: Config =
            serde_json::from_str(r#"{"pause_sounds":["a"],"clip_id":"a","sounds":{"b":"Outro"}}"#)?;
        config.validate()?;
        assert!(
            matches!(config.command("play-sound"), Ok(Command::ToggleSoundPause { id, looped: false }) if id == "a")
        );
        assert!(matches!(
            config.command("sound-b"),
            Ok(Command::Play { .. })
        ));
        assert!(config.command("sound-a").is_err());
        config.sounds.insert("a".into(), "Som".into());
        assert!(
            config
                .actions()
                .contains(&("sound-a".into(), "Tocar / pausar · Som".into()))
        );
        assert_eq!(
            config,
            serde_json::from_value::<Config>(serde_json::to_value(&config)?)?
        );
        config.hold_sounds.insert("a".into());
        assert!(config.validate().is_err());
        config.hold_sounds.clear();
        config.pause_sounds.insert("bad/id".into());
        assert!(config.validate().is_err());
        config.pause_sounds = (0..=ITEM_LIMIT).map(|i| format!("s-{i}")).collect();
        assert!(config.validate().is_err());
        Ok(())
    }

    #[test]
    fn each_pause_key_toggles_only_once_per_press() -> Result<()> {
        use ShortcutEvent::{Pressed, Released, ResetHolds};
        let config: Config =
            serde_json::from_str(r#"{"clip_id":"a","sounds":{"a":"Som"},"pause_sounds":["a"]}"#)?;
        let count = std::cell::Cell::new(0);
        let send = |command| {
            assert!(
                matches!(command, Command::ToggleSoundPause { ref id, looped: false } if id == "a")
            );
            count.set(count.get() + 1);
            Ok(())
        };
        let mut keys = HeldShortcuts::default();
        for action in ["sound-a", "play-sound"] {
            assert!(keys.dispatch(Pressed(action.into()), &config, &send)?);
            assert!(!keys.dispatch(Pressed(action.into()), &config, &send)?);
        }
        assert!(!keys.dispatch(Released("sound-a".into()), &config, &send)?);
        assert!(keys.dispatch(Pressed("sound-a".into()), &config, &send)?);
        assert!(!keys.dispatch(Pressed("play-sound".into()), &config, &send)?);
        keys.dispatch(ResetHolds, &config, &send)?;
        assert!(keys.dispatch(Pressed("play-sound".into()), &config, &send)?);
        assert_eq!(count.get(), 4);
        Ok(())
    }

    #[test]
    fn hold_mode_preserves_portal_id_and_requires_an_individual_voice() -> Result<()> {
        let mut config = Config::default();
        config.voices.insert("radio".into(), "Rádio".into());
        let previous = config.actions();
        config.hold_voices.insert("radio".into());
        config.validate()?;
        assert_eq!(
            previous.last().unwrap().0,
            config.actions().last().unwrap().0
        );
        assert_eq!(
            config,
            serde_json::from_slice::<Config>(&serde_json::to_vec(&config)?)?
        );
        config.voices.remove("radio");
        config.sounds.insert("radio".into(), "Rádio".into());
        assert!(config.validate().is_err());
        Ok(())
    }

    #[test]
    fn hold_edges_are_idempotent_and_only_live_tokens_are_renewed() -> Result<()> {
        use ShortcutEvent::{Pressed, Released, Renew, ResetHolds};
        use std::cell::RefCell;
        let mut config = Config::default();
        for id in ["a", "b"] {
            config.voices.insert(id.into(), id.into());
            config.hold_voices.insert(id.into());
        }
        let commands = RefCell::new(Vec::new());
        let send = |command| {
            commands.borrow_mut().push(command);
            Ok(())
        };
        let mut holds = HeldShortcuts::default();
        assert!(holds.dispatch(Pressed("voice-a".into()), &config, &send)?);
        assert!(!holds.dispatch(Pressed("voice-a".into()), &config, &send)?);
        assert!(holds.dispatch(Pressed("voice-b".into()), &config, &send)?);
        let first = holds.presses[0].token.clone();
        let second = holds.presses[1].token.clone();
        assert_ne!(first, second);
        assert!(holds.dispatch(Released("voice-a".into()), &config, &send)?);
        assert!(!holds.dispatch(Released("voice-a".into()), &config, &send)?);
        holds.dispatch(Renew, &config, &send)?;
        holds.dispatch(ResetHolds, &config, &send)?;
        holds.dispatch(Renew, &config, &send)?;
        holds.dispatch(Pressed("voice-a".into()), &config, &send)?;
        assert_ne!(first, holds.presses[0].token);
        assert!(matches!(&commands.borrow()[..], [
            Command::BeginVoiceHold { token: a, .. }, Command::BeginVoiceHold { token: b, .. },
            Command::EndVoiceHold { token: released_a }, Command::RenewVoiceHolds { tokens },
            Command::EndVoiceHold { token: released_b }, Command::BeginVoiceHold { token: next, .. },
        ] if a == &first && a == released_a && b == &second && b == released_b
            && tokens == std::slice::from_ref(b) && next != a));
        Ok(())
    }

    #[test]
    fn hold_to_loop_keeps_the_sound_key_and_requires_its_sound_binding() -> Result<()> {
        let mut config: Config = serde_json::from_str(
            r#"{"voices":{"a":"Voice A"},"sounds":{"a":"Clip A"},"hold_voices":["a"]}"#,
        )?;
        let previous = config.actions();
        let old_json = serde_json::to_value(&config)?;
        assert!(old_json.get("hold_sounds").is_none());
        config.hold_sounds.insert("a".into());
        config.validate()?;
        assert_eq!(
            config.actions().last().unwrap().0,
            previous.last().unwrap().0
        );
        assert_eq!(
            config.actions().last().unwrap().1,
            "Segurar para repetir · Clip A"
        );
        assert_eq!(
            config,
            serde_json::from_value::<Config>(serde_json::to_value(&config)?)?
        );
        config.sounds.clear();
        assert!(config.validate().is_err());
        Ok(())
    }

    #[test]
    fn held_sound_and_voice_use_independent_press_tokens() -> Result<()> {
        use ShortcutEvent::{Pressed, Released, Renew, ResetHolds};
        use std::cell::RefCell;
        let mut config = Config::default();
        config.voices.insert("same".into(), "Voice".into());
        config.sounds.insert("same".into(), "Clip".into());
        config.hold_voices.insert("same".into());
        config.hold_sounds.insert("same".into());
        let commands = RefCell::new(Vec::new());
        let send = |command| {
            commands.borrow_mut().push(command);
            Ok(())
        };
        let mut holds = HeldShortcuts::default();
        holds.dispatch(Pressed("voice-same".into()), &config, &send)?;
        holds.dispatch(Pressed("sound-same".into()), &config, &send)?;
        assert!(!holds.dispatch(Pressed("sound-same".into()), &config, &send)?);
        holds.dispatch(Renew, &config, &send)?;
        holds.dispatch(Released("sound-same".into()), &config, &send)?;
        assert!(!holds.dispatch(Released("sound-same".into()), &config, &send)?);
        holds.dispatch(Renew, &config, &send)?;
        holds.dispatch(Pressed("sound-same".into()), &config, &send)?;
        holds.dispatch(ResetHolds, &config, &send)?;
        assert!(holds.presses.is_empty());
        assert!(matches!(&commands.borrow()[..], [
            Command::BeginVoiceHold { token: voice, .. }, Command::BeginSoundHold { token: sound, .. },
            Command::RenewVoiceHolds { tokens: voices }, Command::RenewSoundHolds { tokens: sounds },
            Command::EndSoundHold { token: end_sound }, Command::RenewVoiceHolds { tokens: still_held },
            Command::BeginSoundHold { token: next, .. }, Command::EndVoiceHold { token: end_voice },
            Command::EndSoundHold { token: end_next },
        ] if voice != sound && voice == end_voice && sound == end_sound && next != sound && next == end_next
            && voices == std::slice::from_ref(voice) && still_held == voices && sounds == std::slice::from_ref(sound)));
        Ok(())
    }
}
