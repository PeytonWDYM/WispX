//! UI-thread application host, structured like the Windows runtime. Worker results
//! always return through Slint's event loop.
use super::{
    context, desktop,
    hotkey::{DesktopStatus, HookMessage, Hotkeys},
    instance::InstanceEvent,
    overlay::Overlay,
    paste::{Paster, Target},
    save,
    session::{Protocol, Session},
    sound,
    tray::{Tray, TrayAction},
};
use crate::{
    app::{Controller, Delivery, Dictation, DictationError, Finish, MessageKind, Pill},
    audio::{duck, opus, sounds::Cue},
    history::{self, HistoryStore},
    hotkey_machine::HotkeyEvent,
    listen::{self, Listen, Stage},
    settings::{Settings, SettingsStore},
    stats::StatsStore,
    transcribe::{ChatGpt, auth},
    ui::{DesktopShortcut, ListenAction, Options, OptionsHost},
};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::{Rc, Weak},
    sync::Arc,
    time::Duration,
};
/// Options' Listen page, for opening it from the tray or after Stop.
const LISTEN_PAGE: i32 = 4;
thread_local! { static APP: RefCell<Option<Rc<Runtime>>> = const { RefCell::new(None) }; }
pub enum Event {
    Hook(HookMessage),
    Instance(InstanceEvent),
    Tray(TrayAction),
    Complete(Result<Dictation, DictationError>),
    /// Copy last transcript failed; the reason for the pill.
    CopyFailed(String),
    Listen(u64, listen::Update),
    /// Notes of session `0` at revision `1` were saved to the path, or the save failed.
    ListenSaved(u64, u64, Result<Option<PathBuf>, String>),
    ListenCopied(Result<(), String>),
    HistoryCopied(String, Result<(), String>),
}
pub fn post(event: Event) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = APP.with(|app| app.borrow().clone()) {
            app.event(event);
        }
    });
}
pub struct Runtime {
    controller: RefCell<Controller>,
    listen: Rc<RefCell<Listen>>,
    /// Ends a Listen capture at `listen::MAX_SESSION`.
    listen_timer: slint::Timer,
    /// Brings the Listen pill back after a message shown over it.
    pill_restore: slint::Timer,
    store: Rc<RefCell<SettingsStore>>,
    stats: Rc<RefCell<StatsStore>>,
    history: Rc<RefCell<HistoryStore>>,
    options: RefCell<Option<Rc<Options>>>,
    hotkeys: Hotkeys,
    overlay: Overlay,
    tray: Tray,
    paster: Arc<Paster>,
    client: ChatGpt,
    max_timer: slint::Timer,
    /// What the desktop bound on Wayland; `None` until the portal answers.
    desktop: RefCell<Option<DesktopStatus>>,
    /// The welcome pill and first-run notice wait for the portal on Wayland.
    greeted: Cell<bool>,
    background: bool,
}
impl Runtime {
    pub fn start(
        store: SettingsStore,
        background: bool,
    ) -> Result<Rc<Self>, Box<dyn std::error::Error>> {
        let session = Session::detect();
        if session.protocol == Protocol::None {
            return Err("No graphical session: set WAYLAND_DISPLAY or DISPLAY".into());
        }
        let settings = store.value.clone();
        let overlay = Overlay::new(settings.idle_pill);
        let hotkeys = Hotkeys::start(
            &session,
            settings.hotkey.clone(),
            settings.listen_hotkey.clone(),
            Arc::new(|message| post(Event::Hook(message))),
        );
        let paster = Paster::start(&session);
        let tray = Tray::new(
            settings.hotkey.to_string(),
            Arc::new(|action| post(Event::Tray(action))),
        );
        let client = ChatGpt::default();
        client.warmup();
        // Restores playback a crashed WispX left lowered.
        duck::start();
        let listen = Listen::new(
            Arc::new(client.clone()),
            Arc::new(|generation, update| post(Event::Listen(generation, update))),
        );
        let app = Rc::new(Self {
            controller: RefCell::new(Controller::default()),
            listen: Rc::new(RefCell::new(listen)),
            listen_timer: slint::Timer::default(),
            pill_restore: slint::Timer::default(),
            store: Rc::new(RefCell::new(store)),
            stats: Rc::new(RefCell::new(StatsStore::load()?)),
            history: Rc::new(RefCell::new(HistoryStore::load()?)),
            options: RefCell::new(None),
            hotkeys,
            overlay,
            tray,
            paster,
            client,
            max_timer: slint::Timer::default(),
            desktop: RefCell::new(None),
            greeted: Cell::new(false),
            background,
        });
        APP.with(|slot| *slot.borrow_mut() = Some(app.clone()));
        if !app.hotkeys.desktop_owned() {
            app.greet()?;
        }
        Ok(app)
    }
    pub fn shutdown() {
        APP.with(|slot| {
            if let Some(app) = slot.borrow_mut().take() {
                if let Some(ui) = app.options.borrow_mut().take() {
                    ui.cleanup();
                }
                app.controller.borrow_mut().cancel();
                // Stops capture, uploads and notes requests; nothing of it is written anywhere.
                app.listen.borrow_mut().shutdown();
                app.max_timer.stop();
                app.listen_timer.stop();
                // Give lowered playback a moment to return before the process exits.
                duck::flush(Duration::from_secs(3));
            }
        });
    }
    /// The hold shortcut as the user must press it.
    fn hold_text(&self) -> String {
        match &*self.desktop.borrow() {
            Some(DesktopStatus::Bound { hold, .. }) => hold.clone(),
            _ => self.store.borrow().value.hotkey.to_string(),
        }
    }
    fn usage(&self) -> String {
        match &*self.desktop.borrow() {
            Some(DesktopStatus::Bound {
                hold,
                hands_free,
                cancel,
                listen,
            }) => format!(
                "Hold {hold} → talk → let go. Text is typed where your cursor is.\n\
                 {hands_free} → hands-free. {hold} again to finish.\n{cancel} → cancel.\n\
                 {listen} → listen to computer audio and write notes."
            ),
            _ => {
                let settings = &self.store.borrow().value;
                let hotkey = &settings.hotkey;
                let listen = settings
                    .listen_shortcut()
                    .map_or("Tray → Start listening".into(), |key| key.to_string());
                format!(
                    "Hold {hotkey} → talk → let go. Text is typed where your cursor is.\n\
                     {hotkey}, then Space → hands-free. {hotkey} again to finish.\nEsc → cancel.\n\
                     {listen} → listen to computer audio and write notes."
                )
            }
        }
    }
    fn greet(&self) -> Result<(), Box<dyn std::error::Error>> {
        if self.greeted.replace(true) {
            return Ok(());
        }
        let hold = self.hold_text();
        if !self.background {
            let pill = if auth::login().is_none() {
                Pill::message("Sign in to the Codex app first", MessageKind::Warn, 4.0)
            } else {
                Pill::message(format!("Hold {hold} to dictate"), MessageKind::Info, 2.8)
            };
            self.show(pill);
        }
        if !self.store.borrow().value.first_run_done {
            {
                let mut store = self.store.borrow_mut();
                store.value.first_run_done = true;
                store.save()?;
            }
            let mut message = self.usage();
            if !self.tray.available() {
                message.push_str("\nNo tray here: launch WispX again for Options.");
            }
            self.tray.balloon("WispX is running", &message, 6000);
        }
        Ok(())
    }
    /// Shows a pill, keeping Listen's visible while it captures: dictation's idle or
    /// finished states give way to it, and a message gives it back once it expires.
    fn show(&self, pill: Pill) {
        let listening = self.listen.borrow().pill();
        let pill = match (listening, pill) {
            (Some(listening), Pill::Idle | Pill::Done | Pill::Transcribing)
                if !self.controller.borrow().recording() =>
            {
                listening
            }
            (
                Some(_),
                Pill::Message {
                    text,
                    kind,
                    seconds,
                },
            ) => {
                self.pill_restore.start(
                    slint::TimerMode::SingleShot,
                    Duration::from_secs_f64(seconds),
                    || {
                        if let Some(app) = APP.with(|app| app.borrow().clone())
                            && let Some(pill) = app.listen.borrow().pill()
                        {
                            app.show(pill);
                        }
                    },
                );
                Pill::Message {
                    text,
                    kind,
                    seconds,
                }
            }
            (_, pill) => pill,
        };
        if let Err(error) = self.overlay.show(pill) {
            eprintln!("Overlay: {error}");
        }
    }
    fn cue(&self, cue: Cue) {
        if self.store.borrow().value.sounds {
            sound::play(cue);
        }
    }
    fn refresh_tray(&self) {
        self.tray.update(
            self.hold_text(),
            self.controller.borrow().last_transcript.is_some(),
            self.listen.borrow().tray_item(),
        );
    }
    /// After any Listen change: the shortcut's Esc, the tray item, and the page.
    fn sync_listen(&self) {
        let capturing = self.listen.borrow().capturing();
        self.hotkeys.set_listening(capturing);
        if !capturing {
            self.listen_timer.stop();
        }
        self.refresh_tray();
        if let Some(ui) = self.options.borrow().as_ref() {
            ui.refresh_listen();
        }
    }
    fn listen_refused(self: &Rc<Self>, message: &str) {
        self.show(Pill::message(message, MessageKind::Warn, 3.5));
        if let Some(ui) = self.options.borrow().as_ref() {
            ui.listen_error(message);
        }
    }
    fn start_listen(self: &Rc<Self>) {
        if auth::login().is_none() {
            self.listen_refused("Sign in to the Codex app first");
            return;
        }
        if self.controller.borrow().recording() {
            self.listen_refused("Finish dictating first, then start Listen.");
            return;
        }
        if let Some(ui) = self.options.borrow().as_ref() {
            ui.stop_test();
        }
        let request = listen::Request::from_settings(&self.store.borrow().value);
        let result = self.listen.borrow_mut().start(request);
        match result {
            Ok(()) => {
                self.cue(Cue::Start);
                let weak = Rc::downgrade(self);
                self.listen_timer.start(
                    slint::TimerMode::SingleShot,
                    listen::MAX_SESSION,
                    move || {
                        if let Some(app) = weak.upgrade() {
                            app.stop_listen();
                        }
                    },
                );
                if let Some(pill) = self.listen.borrow().pill() {
                    self.pill_restore.stop();
                    if let Err(error) = self.overlay.show(pill) {
                        eprintln!("Overlay: {error}");
                    }
                }
            }
            Err(error) => {
                eprintln!("Listen: {error}");
                self.listen_refused(&error);
                if error == listen::UNSAVED {
                    self.open_options_page(LISTEN_PAGE);
                }
            }
        }
        self.sync_listen();
    }
    fn stop_listen(self: &Rc<Self>) {
        if self.listen.borrow_mut().stop() {
            self.cue(Cue::Stop);
            self.sync_listen();
            if !self.controller.borrow().recording() {
                self.show(Pill::Transcribing);
            }
            self.open_options_page(LISTEN_PAGE);
        }
    }
    fn toggle_listen(self: &Rc<Self>) {
        let stage = self.listen.borrow().stage();
        match stage {
            Stage::Listening => self.stop_listen(),
            Stage::Setup | Stage::Notes => self.start_listen(),
            _ => self.listen_refused("Listen is still writing your notes."),
        }
    }
    fn discard_listen(self: &Rc<Self>, cue: bool) {
        if self.listen.borrow_mut().discard() {
            if cue {
                self.cue(Cue::Cancel);
            }
            self.sync_listen();
            if !self.controller.borrow().recording() && self.controller.borrow().in_flight == 0 {
                self.show(Pill::Idle);
            }
        }
    }
    fn listen_action(self: &Rc<Self>, action: ListenAction) {
        match action {
            ListenAction::Start => self.start_listen(),
            ListenAction::Stop => self.stop_listen(),
            ListenAction::Discard => self.discard_listen(false),
            ListenAction::NewSession => {
                self.listen.borrow_mut().close_notes();
                self.sync_listen();
            }
            ListenAction::RetrySummary => {
                self.listen.borrow_mut().retry_summary();
                self.sync_listen();
            }
            ListenAction::Copy(text) => {
                if text.is_empty() {
                    return;
                }
                let paster = self.paster.clone();
                std::thread::spawn(move || post(Event::ListenCopied(paster.copy(&text))));
            }
            ListenAction::Save => {
                let Some(request) = self.listen.borrow().save_request() else {
                    return;
                };
                std::thread::spawn(move || {
                    let result = save::choose(&request.name).and_then(|path| {
                        let Some(path) = path else {
                            return Ok(None);
                        };
                        crate::settings::atomic_write(&path, request.text.as_bytes())
                            .map(|()| Some(path))
                            .map_err(|e| format!("Couldn't save the notes: {e}"))
                    });
                    post(Event::ListenSaved(
                        request.generation,
                        request.revision,
                        result,
                    ));
                });
            }
        }
    }
    fn request_quit(self: &Rc<Self>) {
        let blocked = self.listen.borrow().blocks_quit();
        if blocked {
            self.open_options_page(LISTEN_PAGE);
            self.listen_refused("Save or discard your Listen session before quitting.");
        } else {
            let _ = slint::quit_event_loop();
        }
    }
    fn event(self: &Rc<Self>, event: Event) {
        match event {
            Event::Hook(HookMessage::Dictation(event)) => self.hotkey(event),
            Event::Hook(HookMessage::Captured { generation, key }) => {
                if let Some(ui) = self.options.borrow().as_ref() {
                    ui.captured(generation, key);
                }
            }
            Event::Hook(HookMessage::Conflict(message)) => {
                // Never over a live recording's pill; the log keeps it either way.
                if !self.controller.borrow().recording() {
                    self.show(Pill::message(message, MessageKind::Warn, 4.0));
                }
            }
            Event::Hook(HookMessage::Desktop(status)) => {
                let unavailable = match &status {
                    DesktopStatus::Unavailable(reason) => Some(reason.clone()),
                    DesktopStatus::Bound { .. } => None,
                };
                *self.desktop.borrow_mut() = Some(status);
                self.refresh_tray();
                if let Some(ui) = self.options.borrow().as_ref() {
                    ui.show_keys(false);
                }
                match unavailable {
                    Some(reason) => {
                        eprintln!("Shortcuts: {reason}");
                        if !self.greeted.get() {
                            self.greeted.set(true);
                            self.show(Pill::message(
                                "Global shortcuts unavailable. See Options",
                                MessageKind::Warn,
                                4.0,
                            ));
                        }
                    }
                    None => {
                        if let Err(error) = self.greet() {
                            eprintln!("Settings: {error}");
                        }
                    }
                }
            }
            Event::Instance(InstanceEvent::Wake) | Event::Tray(TrayAction::Options) => {
                self.open_options()
            }
            Event::Tray(TrayAction::Listen) => self.toggle_listen(),
            Event::Tray(TrayAction::ListenPage) => self.open_options_page(LISTEN_PAGE),
            Event::Listen(generation, update) => {
                let pill = self.listen.borrow_mut().update(generation, update);
                self.sync_listen();
                if let Some(pill) = pill
                    && !self.controller.borrow().recording()
                {
                    self.show(pill);
                }
            }
            Event::ListenSaved(generation, revision, result) => match result {
                Ok(Some(path)) => {
                    let marked = self
                        .listen
                        .borrow_mut()
                        .mark_saved(generation, revision, path);
                    self.sync_listen();
                    if !marked
                        && generation == self.listen.borrow().generation()
                        && let Some(ui) = self.options.borrow().as_ref()
                    {
                        ui.listen_error(listen::CHANGED_WHILE_SAVING);
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    eprintln!("Listen: {error}");
                    if let Some(ui) = self.options.borrow().as_ref() {
                        ui.listen_error(&error);
                    }
                }
            },
            Event::ListenCopied(result) => self.show(match result {
                Ok(()) => Pill::message("Copied", MessageKind::Success, 1.6),
                Err(error) => Pill::message(error, MessageKind::Error, 2.6),
            }),
            Event::HistoryCopied(id, Err(error)) => {
                if let Some(ui) = self.options.borrow().as_ref() {
                    ui.clear_copied(&id);
                }
                self.show(Pill::message(error, MessageKind::Error, 2.6));
            }
            Event::HistoryCopied(_, Ok(())) => {}
            Event::Instance(InstanceEvent::Quit) | Event::Tray(TrayAction::Quit) => {
                self.request_quit();
            }
            Event::Tray(TrayAction::CopyLast) => {
                if let Some(text) = self.controller.borrow().last_transcript.clone() {
                    // Waits for any paste that's borrowing the clipboard, so off the UI thread.
                    let paster = self.paster.clone();
                    std::thread::spawn(move || {
                        if let Err(error) = paster.copy(&text) {
                            post(Event::CopyFailed(error));
                        }
                    });
                }
            }
            Event::CopyFailed(error) => {
                eprintln!("Clipboard: {error}");
                self.show(Pill::message(error, MessageKind::Error, 2.6));
            }
            Event::Tray(TrayAction::Help) => {
                self.tray.balloon("WispX", &self.usage(), 7000);
            }
            Event::Complete(result) => {
                if let Ok(dictation) = &result {
                    history::remember(
                        dictation,
                        &self.store.borrow().value,
                        &self.stats,
                        &self.history,
                    );
                }
                if let Some(ui) = self.options.borrow().as_ref() {
                    ui.refresh_stats_and_history();
                }
                let pill = self.controller.borrow_mut().complete(result);
                self.refresh_tray();
                if let Some(pill) = pill {
                    self.show(pill);
                }
            }
        }
    }
    fn open_options_page(self: &Rc<Self>, page: i32) {
        self.open_options();
        if let Some(ui) = self.options.borrow().as_ref() {
            ui.show_page(page);
        }
    }
    fn open_options(self: &Rc<Self>) {
        if self.options.borrow().is_none() {
            let host = Rc::new(Host(Rc::downgrade(self)));
            match Options::new(
                self.store.clone(),
                self.stats.clone(),
                self.history.clone(),
                Some(host),
                false,
            ) {
                Ok(ui) => *self.options.borrow_mut() = Some(ui),
                Err(error) => {
                    eprintln!("Options: {error}");
                    self.show(Pill::message(error.to_string(), MessageKind::Error, 2.6));
                    return;
                }
            }
        }
        if let Some(ui) = self.options.borrow().as_ref()
            && let Err(error) = ui.show()
        {
            eprintln!("Options: {error}");
            self.show(Pill::message(error.to_string(), MessageKind::Error, 2.6));
        }
    }
    fn hotkey(self: &Rc<Self>, event: HotkeyEvent) {
        match event {
            HotkeyEvent::ListenToggle => self.toggle_listen(),
            HotkeyEvent::ListenCancel => self.discard_listen(true),
            HotkeyEvent::Start if self.listen.borrow().capturing() => {
                self.hotkeys.force_idle();
                let stop = self
                    .store
                    .borrow()
                    .value
                    .listen_shortcut()
                    .map_or("Stop it in Options".into(), |key| {
                        format!("Press {key} to stop it")
                    });
                self.show(Pill::message(
                    format!("Listen is running. {stop}"),
                    MessageKind::Warn,
                    3.0,
                ));
            }
            HotkeyEvent::Start => {
                if let Some(ui) = self.options.borrow().as_ref() {
                    ui.stop_test();
                }
                let result = self
                    .controller
                    .borrow_mut()
                    .start(&self.store.borrow().value);
                match result {
                    Ok(Some(pill)) => {
                        self.show(pill);
                        self.cue(Cue::Start);
                        let weak = Rc::downgrade(self);
                        self.max_timer.start(
                            slint::TimerMode::SingleShot,
                            crate::app::MAX_RECORDING,
                            move || {
                                if let Some(app) = weak.upgrade() {
                                    app.hotkeys.force_idle();
                                    app.finish();
                                }
                            },
                        );
                    }
                    Ok(None) => {}
                    Err(error) => {
                        self.hotkeys.force_idle();
                        let (kind, seconds) = match error {
                            crate::app::StartError::NoLogin => (MessageKind::Warn, 3.5),
                            crate::app::StartError::Microphone(_) => (MessageKind::Error, 2.6),
                        };
                        self.show(Pill::message(error.to_string(), kind, seconds));
                    }
                }
            }
            HotkeyEvent::Lock => {
                if self.controller.borrow().recording() {
                    self.show(Pill::Locked);
                }
            }
            HotkeyEvent::Release | HotkeyEvent::StopLocked => self.finish(),
            HotkeyEvent::Cancel | HotkeyEvent::CancelSilent => {
                self.max_timer.stop();
                let pill = self.controller.borrow_mut().cancel();
                if let Some(pill) = pill {
                    if event == HotkeyEvent::Cancel {
                        self.cue(Cue::Cancel);
                    }
                    self.show(pill);
                }
            }
        }
    }
    fn finish(&self) {
        self.max_timer.stop();
        let finished = self.controller.borrow_mut().finish();
        match finished {
            None => {}
            Some(Finish::Quiet) => {
                if self.controller.borrow().in_flight == 0 {
                    self.show(Pill::Idle);
                }
            }
            Some(Finish::TooQuiet) => {
                self.cue(Cue::Stop);
                self.show(Pill::message(
                    "Didn't hear anything. Check your mic?",
                    MessageKind::Warn,
                    2.6,
                ));
            }
            Some(Finish::Upload(recorder)) => {
                self.cue(Cue::Stop);
                self.show(Pill::Transcribing);
                let client = self.client.clone();
                let settings = self.store.borrow().value.clone();
                let paster = self.paster.clone();
                // The window focused as dictation ends is the only paste target.
                // Asking can take KWin a moment, so it runs beside the recorder
                // stopping rather than before it; no answer means copy only.
                // Nearby text comes from that same window, read while the
                // recording uploads.
                let focus = {
                    let paster = paster.clone();
                    let wanted = context::wanted(&settings, auth::login().map(|l| l.mode));
                    std::thread::spawn(move || {
                        let target = paster.focused();
                        let surrounding = target.as_ref().filter(|_| wanted).and_then(|target| {
                            surrounding(
                                target,
                                |pid| context::begin(pid)?.finish(),
                                || paster.focused(),
                            )
                        });
                        (target, surrounding)
                    })
                };
                std::thread::spawn(move || {
                    let result = (|| {
                        let audio = recorder.stop()?;
                        let text = client
                            .transcribe(
                                &opus::encode(&audio.pcm)
                                    .map_err(crate::transcribe::TranscribeError::from)?,
                                audio.duration_ms,
                                &settings.language,
                            )?
                            .trim()
                            .to_owned();
                        let (target, surrounding) = focus.join().unwrap_or((None, None));
                        let surrounding = surrounding.unwrap_or_default();
                        let text = client.cleanup(
                            text,
                            settings.cleanup,
                            &surrounding,
                            &settings.dictionary,
                        );
                        let text = crate::transcribe::cleanup::join_context(text, &surrounding);
                        let delivery = if text.is_empty() {
                            Delivery::Copied
                        } else {
                            paster.deliver(&text, target.as_ref())
                        };
                        Ok(Dictation {
                            text,
                            delivery,
                            spoken: Duration::from_millis(audio.duration_ms),
                        })
                    })();
                    post(Event::Complete(result));
                });
            }
        }
    }
}
/// Nearby text read from `target`'s process, kept only when `focused` still reports
/// that same window once it's read. AT-SPI identifies only the process, so another
/// of its windows focused meanwhile, or a focus that can't be confirmed, gives none.
fn surrounding(
    target: &Target,
    read: impl FnOnce(u32) -> Option<String>,
    focused: impl FnOnce() -> Option<Target>,
) -> Option<String> {
    let text = read(target.pid?)?;
    (focused().as_ref() == Some(target)).then_some(text)
}

struct Host(Weak<Runtime>);
impl OptionsHost for Host {
    fn closed(&self) {
        if let Some(app) = self.0.upgrade() {
            app.options.borrow_mut().take();
        }
    }
    fn begin_capture(&self) -> u64 {
        self.0
            .upgrade()
            .expect("Options belongs to the live app")
            .hotkeys
            .begin_capture()
    }
    fn cancel_capture(&self) {
        if let Some(app) = self.0.upgrade() {
            app.hotkeys.cancel_capture();
        }
    }
    fn dictating(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|a| a.controller.borrow().recording() || a.listen.borrow().capturing())
    }
    fn startup(&self) -> bool {
        desktop::startup_enabled()
    }
    fn set_startup(&self, enabled: bool) -> Result<(), String> {
        desktop::set_startup(enabled).map_err(|e| e.to_string())
    }
    fn settings_changed(&self, settings: &Settings) {
        if let Some(app) = self.0.upgrade() {
            app.hotkeys
                .set_hotkeys(settings.hotkey.clone(), settings.listen_hotkey.clone());
            app.overlay.set_idle_enabled(settings.idle_pill);
            if !app.controller.borrow().recording() && app.controller.borrow().in_flight == 0 {
                app.show(Pill::Idle);
            }
            app.refresh_tray();
        }
    }
    fn desktop_shortcut(&self) -> Option<DesktopShortcut> {
        let app = self.0.upgrade()?;
        if !app.hotkeys.desktop_owned() {
            return None;
        }
        Some(match &*app.desktop.borrow() {
            Some(status) => status.shortcut(),
            None => DesktopShortcut {
                keys: vec!["Waiting for your desktop…".into()],
                hint: "Confirm WispX's shortcuts in your desktop's dialog.".into(),
                listen: vec!["Waiting for your desktop…".into()],
                listen_hint: "Confirm WispX's shortcuts in your desktop's dialog.".into(),
                listen_trigger: String::new(),
            },
        })
    }
    fn configure_shortcut(&self) {
        if let Some(app) = self.0.upgrade() {
            app.hotkeys.configure();
        }
    }
    fn listen(&self) -> Option<Rc<RefCell<Listen>>> {
        Some(self.0.upgrade()?.listen.clone())
    }
    fn listen_action(&self, action: ListenAction) {
        if let Some(app) = self.0.upgrade() {
            // Deferred: the page's own callback is still on the stack and may be replaced.
            slint::Timer::single_shot(Duration::ZERO, move || app.listen_action(action));
        }
    }
    fn copy_text(&self, id: String, text: String) {
        if text.is_empty() {
            return;
        }
        if let Some(app) = self.0.upgrade() {
            let paster = app.paster.clone();
            std::thread::spawn(move || post(Event::HistoryCopied(id, paster.copy(&text))));
        }
    }
}

#[cfg(test)]
mod tests {
    // Failure modes: text from another window of the paste target's process, or from
    // a window whose focus can't be confirmed, reaches cleanup.
    use super::*;

    fn window(id: &str, pid: Option<u32>) -> Target {
        Target {
            id: id.into(),
            class: "editor".into(),
            pid,
        }
    }

    #[test]
    fn nearby_text_needs_the_same_window_focused_after_reading() {
        let target = window("a", Some(7));
        let read = |pid| (pid == 7).then(|| "before [cursor]".to_owned());
        assert_eq!(
            surrounding(&target, read, || Some(target.clone())).as_deref(),
            Some("before [cursor]")
        );
        // Another window of the same process took focus while reading.
        assert_eq!(
            surrounding(&target, read, || Some(window("b", Some(7)))),
            None
        );
        assert_eq!(surrounding(&target, read, || None), None);
        // Without a process there is nothing to read from.
        let unread = |_| -> Option<String> { panic!("read without a process") };
        assert_eq!(surrounding(&window("a", None), unread, || None), None);
    }
}
