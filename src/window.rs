// SPDX-License-Identifier: GPL-3.0-only

use std::sync::LazyLock;
use std::time::Duration;

use cosmic::{
    Application, Element, Task, app,
    applet::{cosmic_panel_config::PanelAnchor, menu_button, padded_control},
    cctk::sctk::reexports::calloop,
    cosmic_theme::Spacing,
    iced::{
        Alignment, Length, Subscription, stream,
        futures::{SinkExt, StreamExt, channel::mpsc},
        platform_specific::shell::wayland::commands::popup::{destroy_popup, get_popup},
        widget::{column, row},
        window,
    },
    theme,
    widget::{Id, autosize, button, container, divider, icon, scrollable, settings, text, toggler},
};

use cosmic::applet::token::subscription::{
    TokenRequest, TokenUpdate, activation_token_subscription,
};
use cosmic::cosmic_config::{self, ConfigGet, ConfigSet};

use crate::backend::{self, Action, UpdateItem, UpdateReport};
use crate::updater;

static AUTOSIZE_MAIN_ID: LazyLock<Id> = LazyLock::new(|| Id::new("updates-autosize-main"));

/// Bump if the persisted config layout ever changes incompatibly.
const CONFIG_VERSION: u64 = 1;
/// Config key for the "automatically update the applet" toggle.
const AUTO_UPDATE_KEY: &str = "auto-update";
/// The release tag we last auto-installed. Prevents an endless update loop when
/// a release is mis-versioned (its binary reports an older version than its tag,
/// so it always looks "newer"): we only auto-apply a given tag once.
const LAST_AUTO_UPDATE_KEY: &str = "last-auto-update";
/// Config key for the "monochrome panel icon" toggle.
const MONOCHROME_KEY: &str = "monochrome-icon";

/// Where the applet's own version sits relative to the latest GitHub release.
#[derive(Debug, Clone)]
enum ReleaseStatus {
    /// No check has completed yet.
    Unknown,
    Checking,
    UpToDate,
    /// A newer release exists; holds its tag (e.g. "v0.2.0").
    Available(String),
    Error(String),
}

// Status badges with the colour baked in: a dark-yellow seal with an up-arrow
// when updates are pending, and a green seal with a checkmark when up to date.
// Each is a single filled path, so in monochrome mode the same SVG is drawn as
// a symbolic icon and tinted with the panel's foreground colour instead.
const ICON_AVAILABLE_SVG: &[u8] = include_bytes!("../icons/updates-available.svg");
const ICON_UP_TO_DATE_SVG: &[u8] = include_bytes!("../icons/updates-ok.svg");

pub struct Window {
    core: app::Core,
    popup: Option<window::Id>,
    token_tx: Option<calloop::channel::Sender<TokenRequest>>,
    checking: bool,
    report: UpdateReport,
    last_checked: Option<String>,
    /// Set while an in-place install is running; `install_progress` is the
    /// overall fraction (None until the first progress event arrives).
    installing: bool,
    install_progress: Option<f32>,
    install_error: Option<String>,
    /// An install was requested while a check was still running. We can't act on
    /// the in-flight (stale) package list, so the request is held here and fired
    /// the moment the fresh report lands — otherwise the click is swallowed and
    /// the user has to press the button a second time.
    install_pending: bool,
    /// Persisted settings handle (None if the config backend is unavailable).
    config: Option<cosmic_config::Config>,
    /// Whether to auto-install newer releases of the applet itself.
    auto_update: bool,
    /// True while the settings panel is showing instead of the updates list.
    show_settings: bool,
    /// Latest-release status for the applet's own version.
    release: ReleaseStatus,
    /// True while a self-update download is in progress.
    self_updating: bool,
    /// The release tag we've already auto-installed (persisted), so a
    /// mis-versioned release can't loop us into re-applying it forever.
    last_auto_update: Option<String>,
    /// Draw the status badge as a symbolic icon that follows the panel's
    /// foreground colour, instead of the coloured yellow/green badge.
    monochrome: bool,
}

#[derive(Debug, Clone)]
pub enum Message {
    TogglePopup,
    CloseRequested(window::Id),
    /// Run a check. `refresh` downloads new package metadata (polkit prompt);
    /// when false we only read the already-cached state.
    Check {
        refresh: bool,
    },
    Checked(UpdateReport),
    /// Install all pending updates in place (PackageKit + flatpak).
    Install,
    InstallProgress(f32),
    Installed(Result<(), String>),
    OpenStore,
    /// Show/hide the settings panel.
    ToggleSettings,
    /// Check GitHub for a newer release of the applet.
    CheckRelease,
    ReleaseChecked(Result<String, String>),
    SetAutoUpdate(bool),
    SetMonochrome(bool),
    /// Download and install the given release tag of the applet, then relaunch.
    SelfUpdate(String),
    /// Carries the tag that was installed and the path of the replaced binary.
    SelfUpdated(String, Result<std::path::PathBuf, String>),
    Token(TokenUpdate),
}

impl Window {
    fn run_check(&mut self, refresh: bool) -> app::Task<Message> {
        if self.checking {
            return Task::none();
        }
        self.checking = true;
        cosmic::task::future(async move {
            let report = backend::check_for_updates(refresh).await;
            cosmic::Action::App(Message::Checked(report))
        })
    }

    /// Kick off the in-place install of everything currently in `report`.
    /// Callers must have ruled out `installing` / an empty report first.
    fn start_install(&mut self) -> app::Task<Message> {
        self.installing = true;
        self.install_progress = None;
        self.install_error = None;
        // Only upgrades and new installs go to PackageKit; removals and
        // held-back packages are resolved by apt itself (see `Action`).
        let system_ids: Vec<String> = self
            .report
            .installable_system()
            .map(|i| i.package_id.clone())
            .collect();
        let flatpak = !self.report.flatpak.is_empty();
        cosmic::task::stream(backend::install_updates(system_ids, flatpak).map(|ev| {
            cosmic::Action::App(match ev {
                backend::InstallEvent::Progress(p) => Message::InstallProgress(p),
                backend::InstallEvent::Done(r) => Message::Installed(r),
            })
        }))
    }

    /// Query GitHub for the latest release tag in the background.
    fn check_release() -> app::Task<Message> {
        cosmic::task::future(async move {
            cosmic::Action::App(Message::ReleaseChecked(updater::latest_release().await))
        })
    }

    /// Download and install the given release tag in the background.
    fn do_self_update(tag: String) -> app::Task<Message> {
        cosmic::task::future(async move {
            let result = updater::self_update(&tag).await;
            cosmic::Action::App(Message::SelfUpdated(tag, result))
        })
    }

    /// Launch a command using an activation token so it is focused correctly.
    fn spawn_with_token(&self, exec: &str) {
        if let Some(tx) = self.token_tx.as_ref() {
            let _ = tx.send(TokenRequest {
                app_id: Self::APP_ID.to_string(),
                exec: exec.to_string(),
            });
        } else {
            tracing::error!("activation token channel unavailable");
        }
    }

    /// The status badge, sized for the given pixel size: coloured, or
    /// symbolic (tinted with the theme's foreground) in monochrome mode.
    fn status_icon(&self, size: u16) -> cosmic::widget::icon::Icon {
        let bytes: &'static [u8] = if self.report.total() > 0 {
            ICON_AVAILABLE_SVG
        } else {
            ICON_UP_TO_DATE_SVG
        };
        icon::from_svg_bytes(bytes)
            .symbolic(self.monochrome)
            .icon()
            .size(size)
    }

    fn section(
        &self,
        title: &str,
        note: Option<&str>,
        items: &[&UpdateItem],
    ) -> Option<Element<'_, Message>> {
        if items.is_empty() {
            return None;
        }
        let Spacing { space_xxs, .. } = theme::active().cosmic().spacing;

        let mut col = column![text::heading(format!("{title} ({})", items.len()))].spacing(space_xxs);
        if let Some(note) = note {
            col = col.push(text::caption(note.to_string()));
        }
        for item in items {
            let mut info = column![text::body(item.name.clone())];
            let secondary = if item.summary.is_empty() {
                item.version.clone()
            } else if item.version.is_empty() {
                item.summary.clone()
            } else {
                format!("{} — {}", item.version, item.summary)
            };
            if !secondary.is_empty() {
                info = info.push(text::caption(secondary));
            }
            col = col.push(padded_control(info).padding([space_xxs, 0]));
        }
        Some(col.into())
    }
}

impl cosmic::Application for Window {
    type Message = Message;
    type Executor = cosmic::SingleThreadExecutor;
    type Flags = ();
    const APP_ID: &'static str = "com.github.davidboulay.CosmicAppletUpdates";

    fn init(core: app::Core, _flags: Self::Flags) -> (Self, app::Task<Self::Message>) {
        let config = cosmic_config::Config::new(Self::APP_ID, CONFIG_VERSION).ok();
        let auto_update = config
            .as_ref()
            .and_then(|c| c.get::<bool>(AUTO_UPDATE_KEY).ok())
            .unwrap_or(false);
        let last_auto_update = config
            .as_ref()
            .and_then(|c| c.get::<String>(LAST_AUTO_UPDATE_KEY).ok())
            .filter(|s| !s.is_empty());
        let monochrome = config
            .as_ref()
            .and_then(|c| c.get::<bool>(MONOCHROME_KEY).ok())
            .unwrap_or(false);

        let mut window = Self {
            core,
            popup: None,
            token_tx: None,
            checking: false,
            report: UpdateReport::default(),
            last_checked: None,
            installing: false,
            install_progress: None,
            install_error: None,
            install_pending: false,
            config,
            auto_update,
            show_settings: false,
            release: ReleaseStatus::Unknown,
            self_updating: false,
            last_auto_update,
            monochrome,
        };
        // Populate counts on startup from cached data (no polkit prompt), and
        // learn whether a newer applet release exists (auto-updating if enabled).
        let task = Task::batch([window.run_check(false), Self::check_release()]);
        (window, task)
    }

    fn core(&self) -> &app::Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut app::Core {
        &mut self.core
    }

    fn style(&self) -> Option<cosmic::iced::theme::Style> {
        Some(cosmic::applet::style())
    }

    fn subscription(&self) -> Subscription<Message> {
        // Re-check periodically so the badge stays current while the applet
        // runs. The system already refreshes the package cache on its own
        // (apt-daily.timer), so this only re-reads the cached state — no polkit
        // prompt — and re-queries flatpak.
        fn periodic_check() -> Subscription<Message> {
            const INTERVAL: Duration = Duration::from_secs(60 * 60); // hourly
            Subscription::run_with("updates-periodic-check", |_| {
                stream::channel(1, |mut output: mpsc::Sender<Message>| async move {
                    let mut timer = tokio::time::interval(INTERVAL);
                    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    // The first tick is immediate; skip it since init() already
                    // ran a check on startup.
                    timer.tick().await;
                    loop {
                        timer.tick().await;
                        if output.send(Message::Check { refresh: false }).await.is_err() {
                            break;
                        }
                    }
                })
            })
        }

        // React the moment PackageKit's update set changes — e.g. right after
        // the COSMIC Store installs something, or after our own install — so the
        // badge clears without waiting for the periodic timer.
        fn updates_changed() -> Subscription<Message> {
            Subscription::run_with("packagekit-updates-changed", |_| {
                backend::updates_changed_stream().map(|()| Message::Check { refresh: false })
            })
        }

        // Periodically check whether a newer applet release is out (and auto-
        // update if the user enabled it). Far less frequent than the package
        // check since releases are rare.
        fn periodic_release_check() -> Subscription<Message> {
            const INTERVAL: Duration = Duration::from_secs(6 * 60 * 60); // 6 hours
            Subscription::run_with("updates-release-check", |_| {
                stream::channel(1, |mut output: mpsc::Sender<Message>| async move {
                    let mut timer = tokio::time::interval(INTERVAL);
                    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    // First tick is immediate; skip it since init() already checked.
                    timer.tick().await;
                    loop {
                        timer.tick().await;
                        if output.send(Message::CheckRelease).await.is_err() {
                            break;
                        }
                    }
                })
            })
        }

        Subscription::batch([
            activation_token_subscription(0).map(Message::Token),
            periodic_check(),
            updates_changed(),
            periodic_release_check(),
        ])
    }

    fn update(&mut self, message: Self::Message) -> app::Task<Self::Message> {
        match message {
            Message::TogglePopup => {
                if let Some(p) = self.popup.take() {
                    // Reset to the main view so reopening never lands on Settings.
                    self.show_settings = false;
                    destroy_popup(p)
                } else {
                    let new_id = window::Id::unique();
                    self.popup = Some(new_id);
                    let popup_settings = self.core.applet.get_popup_settings(
                        self.core.main_window_id().unwrap(),
                        new_id,
                        None,
                        None,
                        None,
                    );
                    get_popup(popup_settings)
                }
            }
            Message::CloseRequested(id) => {
                if Some(id) == self.popup {
                    self.popup = None;
                    // Reset to the main view so reopening never lands on Settings.
                    self.show_settings = false;
                }
                Task::none()
            }
            Message::Check { refresh } => self.run_check(refresh),
            Message::Checked(report) => {
                self.checking = false;
                self.report = report;
                self.last_checked = Some(
                    jiff::Zoned::now()
                        .strftime("%H:%M")
                        .to_string(),
                );
                // Honour an install that was clicked while this check was in
                // flight, now that the list it will act on is current.
                if std::mem::take(&mut self.install_pending)
                    && !self.installing
                    && self.report.total() > 0
                {
                    return self.start_install();
                }
                Task::none()
            }
            Message::Install => {
                if self.installing || self.install_pending || self.report.total() == 0 {
                    return Task::none();
                }
                // A check is still running — typically because the user hit
                // "Check for updates" moments earlier. Installing from the list
                // it is about to replace would use stale package ids, so queue
                // the request and let `Checked` start it against fresh data.
                if self.checking {
                    self.install_pending = true;
                    return Task::none();
                }
                self.start_install()
            }
            Message::InstallProgress(p) => {
                self.install_progress = Some(p);
                Task::none()
            }
            Message::Installed(result) => {
                self.installing = false;
                self.install_progress = None;
                self.install_error = result.err();
                // Re-read state so the counts/badge drop immediately. The
                // PackageKit UpdatesChanged signal also fires, but this is
                // instant and also picks up the flatpak side.
                self.run_check(false)
            }
            Message::OpenStore => {
                self.spawn_with_token("cosmic-store");
                Task::none()
            }
            Message::ToggleSettings => {
                self.show_settings = !self.show_settings;
                // Refresh the release status when opening the panel.
                if self.show_settings && !matches!(self.release, ReleaseStatus::Checking) {
                    self.release = ReleaseStatus::Checking;
                    return Self::check_release();
                }
                Task::none()
            }
            Message::CheckRelease => {
                if matches!(self.release, ReleaseStatus::Checking) || self.self_updating {
                    return Task::none();
                }
                self.release = ReleaseStatus::Checking;
                Self::check_release()
            }
            Message::ReleaseChecked(Ok(tag)) => {
                if updater::is_newer(&tag, updater::CURRENT_VERSION) {
                    self.release = ReleaseStatus::Available(tag.clone());
                    // Auto-install the new version if the user opted in — but
                    // only once per tag. If we already auto-applied this exact
                    // tag and it still looks newer, the release is mis-versioned
                    // (its binary reports an older version than its tag); applying
                    // again would loop forever, so we stop and leave it shown as
                    // available for a manual decision.
                    let already_applied =
                        self.last_auto_update.as_deref() == Some(tag.as_str());
                    if self.auto_update && !self.self_updating && !already_applied {
                        self.self_updating = true;
                        return Self::do_self_update(tag);
                    }
                    if already_applied {
                        tracing::warn!(
                            "release {tag} still reports newer than {} after updating \
                             — skipping auto-update to avoid a loop (mis-versioned release?)",
                            updater::CURRENT_VERSION
                        );
                    }
                } else {
                    self.release = ReleaseStatus::UpToDate;
                }
                Task::none()
            }
            Message::ReleaseChecked(Err(e)) => {
                self.release = ReleaseStatus::Error(e);
                Task::none()
            }
            Message::SetAutoUpdate(on) => {
                self.auto_update = on;
                if let Some(cfg) = &self.config
                    && let Err(e) = cfg.set(AUTO_UPDATE_KEY, on)
                {
                    tracing::warn!("could not persist auto-update setting: {e}");
                }
                // If switching on while an update is already pending, apply it
                // now — unless we already auto-applied that tag (loop guard).
                if on
                    && !self.self_updating
                    && let ReleaseStatus::Available(tag) = &self.release
                    && self.last_auto_update.as_deref() != Some(tag.as_str())
                {
                    let tag = tag.clone();
                    self.self_updating = true;
                    return Self::do_self_update(tag);
                }
                Task::none()
            }
            Message::SetMonochrome(on) => {
                self.monochrome = on;
                if let Some(cfg) = &self.config
                    && let Err(e) = cfg.set(MONOCHROME_KEY, on)
                {
                    tracing::warn!("could not persist monochrome-icon setting: {e}");
                }
                Task::none()
            }
            Message::SelfUpdate(tag) => {
                if self.self_updating {
                    return Task::none();
                }
                self.self_updating = true;
                Self::do_self_update(tag)
            }
            Message::SelfUpdated(tag, Ok(exe)) => {
                // Record the tag we just installed so that if the new binary
                // still reports an older version (mis-versioned release), the
                // next check won't re-apply it and loop.
                self.last_auto_update = Some(tag.clone());
                if let Some(cfg) = &self.config
                    && let Err(e) = cfg.set(LAST_AUTO_UPDATE_KEY, tag)
                {
                    tracing::warn!("could not persist last-auto-update: {e}");
                }
                // The binary has been replaced — now run the new version.
                //
                // Under cosmic-panel, exec-ing ourselves can't re-attach to
                // the panel slot: the panel hands each applet a private
                // Wayland session when *it* spawns them, and that session
                // died with the old process image — the exec'd binary falls
                // back to the regular compositor socket and opens as a
                // floating window while the panel keeps a dead slot. Exit
                // instead: cosmic-panel respawns exited applets, and the
                // respawn runs the replaced binary properly in the panel.
                if std::env::var_os("COSMIC_PANEL_NAME").is_some() {
                    tracing::info!(
                        "self-update installed; exiting so the panel respawns the new version"
                    );
                    // Non-zero on purpose: cosmic-panel respawns applets that
                    // die abnormally but treats a clean exit 0 as an
                    // intentional quit and leaves the slot dead.
                    std::process::exit(1);
                }
                // Standalone (e.g. launched from a terminal): exec in place.
                // This only returns if the exec itself fails.
                let err = updater::relaunch(&exe);
                tracing::error!("relaunch after self-update failed: {err}");
                self.self_updating = false;
                self.release =
                    ReleaseStatus::Error(format!("Updated, but relaunch failed: {err}"));
                Task::none()
            }
            Message::SelfUpdated(_tag, Err(e)) => {
                self.self_updating = false;
                self.release = ReleaseStatus::Error(e);
                Task::none()
            }
            Message::Token(u) => {
                match u {
                    TokenUpdate::Init(tx) => self.token_tx = Some(tx),
                    TokenUpdate::Finished => self.token_tx = None,
                    TokenUpdate::ActivationToken { token, exec, .. } => {
                        let mut cmd = std::process::Command::new("sh");
                        cmd.arg("-c").arg(&exec);
                        if let Some(token) = token {
                            cmd.env("XDG_ACTIVATION_TOKEN", &token);
                            cmd.env("DESKTOP_STARTUP_ID", &token);
                        }
                        tokio::spawn(cosmic::process::spawn(cmd));
                    }
                }
                Task::none()
            }
        }
    }

    fn view(&self) -> Element<'_, Message> {
        let horizontal = matches!(
            self.core.applet.anchor,
            PanelAnchor::Top | PanelAnchor::Bottom
        );

        let total = self.report.total();
        let suggested = self.core.applet.suggested_size(true);
        let icon = self.status_icon(suggested.0);

        let content: Element<'_, Message> = if total > 0 {
            let count = self.core.applet.text(total.to_string());
            if horizontal {
                row![icon, count]
                    .spacing(2)
                    .align_y(Alignment::Center)
                    .into()
            } else {
                column![icon, count]
                    .spacing(2)
                    .align_x(Alignment::Center)
                    .into()
            }
        } else {
            icon.into()
        };

        // Match stock applets: give the button a fixed cross-axis size and
        // centre the content, so the hover highlight covers the full panel
        // height (rather than just the icon). Use the regular — not the larger
        // "shrinkable" — padding on the long axis to keep the sides compact.
        let (_pad_shrinkable, pad_regular) = self.core.applet.suggested_padding(true);
        let button = if horizontal {
            button::custom(container(content).center_y(Length::Fill))
                .height(Length::Fixed((suggested.1 + 2 * pad_regular) as f32))
                .padding([0, pad_regular])
        } else {
            button::custom(container(content).center_x(Length::Fill))
                .width(Length::Fixed((suggested.0 + 2 * pad_regular) as f32))
                .padding([pad_regular, 0])
        }
        .on_press_down(Message::TogglePopup)
        .class(cosmic::theme::Button::AppletIcon);

        autosize::autosize(button, AUTOSIZE_MAIN_ID.clone()).into()
    }

    fn view_window(&self, _id: window::Id) -> Element<'_, Message> {
        let Spacing {
            space_xxs,
            space_s,
            space_m,
            ..
        } = theme::active().cosmic().spacing;

        if self.show_settings {
            return self.settings_view();
        }

        let total = self.report.total();

        // Header / summary line.
        let summary = if self.checking {
            text::body("Checking for updates…")
        } else if total == 0 {
            text::body("Your system is up to date")
        } else {
            text::body(format!(
                "{total} update{} available",
                if total == 1 { "" } else { "s" }
            ))
        };

        let header = padded_control(
            row![
                self.status_icon(28),
                column![text::title4("Updates"), summary]
                    .spacing(2)
                    .width(Length::Fill),
                button::icon(icon::from_name("emblem-system-symbolic").symbolic(true))
                    .on_press(Message::ToggleSettings),
            ]
            .spacing(space_s)
            .align_y(Alignment::Center),
        );

        // Check button.
        let check_label = if self.checking {
            "Checking…"
        } else {
            "Check for updates"
        };
        let check_button = button::standard(check_label)
            .leading_icon(icon::from_name("view-refresh-symbolic").symbolic(true))
            .on_press_maybe(
                (!self.checking && !self.installing).then_some(Message::Check { refresh: true }),
            )
            .width(Length::Fill);

        let mut content = column![header, padded_control(check_button)].spacing(space_xxs);

        // Errors, if any.
        let mut error_lines: Vec<String> = self.report.errors.clone();
        if let Some(e) = &self.install_error {
            error_lines.push(e.clone());
        }
        for err in &error_lines {
            content = content.push(
                padded_control(
                    text::caption(err.clone()).class(cosmic::theme::Text::Color(
                        theme::active().cosmic().destructive_color().into(),
                    )),
                )
                .padding([space_xxs, space_m]),
            );
        }

        // Update sections.
        let mut sections = column![].spacing(space_s);
        let mut any = false;
        let system: Vec<&UpdateItem> = self.report.installable_system().collect();
        if let Some(s) = self.section("System", None, &system) {
            sections = sections.push(s);
            any = true;
        }
        let flatpak: Vec<&UpdateItem> = self.report.flatpak.iter().collect();
        if let Some(s) = self.section("Flatpak", None, &flatpak) {
            sections = sections.push(s);
            any = true;
        }
        let removals: Vec<&UpdateItem> = self.report.system_with(Action::Remove).collect();
        if let Some(s) = self.section(
            "Will be removed",
            Some("Superseded packages apt removes as part of the update."),
            &removals,
        ) {
            sections = sections.push(s);
            any = true;
        }
        let blocked: Vec<&UpdateItem> = self.report.system_with(Action::Blocked).collect();
        if let Some(s) = self.section(
            "Held back",
            Some("Not upgradable right now; left untouched."),
            &blocked,
        ) {
            sections = sections.push(s);
            any = true;
        }

        if any {
            content = content.push(padded_control(divider::horizontal::default()));
            content = content.push(
                container(scrollable(padded_control(sections)).height(Length::Shrink))
                    .max_height(320.0),
            );
            content = content.push(padded_control(divider::horizontal::default()));

            if self.installing || self.install_pending {
                // Show progress in place of the action buttons while installing.
                // A queued install (clicked mid-check) shows the same treatment
                // so the press is visibly acknowledged rather than looking inert.
                let bar: Element<'_, Message> = match self.install_progress {
                    Some(p) if self.installing => {
                        cosmic::widget::progress_bar::determinate_linear(p)
                            .width(Length::Fill)
                            .into()
                    }
                    _ => cosmic::widget::progress_bar::indeterminate_linear()
                        .width(Length::Fill)
                        .into(),
                };
                let label = if self.install_pending {
                    "Waiting for the check to finish…".to_string()
                } else {
                    match self.install_progress {
                        Some(p) => format!("Installing updates… {:.0}%", p * 100.0),
                        None => "Installing updates…".to_string(),
                    }
                };
                content = content.push(padded_control(
                    column![text::body(label), bar].spacing(space_xxs),
                ));
            } else {
                // Primary action: install everything in place.
                let install_button = button::suggested(format!(
                    "Install {total} update{}",
                    if total == 1 { "" } else { "s" }
                ))
                .leading_icon(
                    icon::from_name("system-software-install-symbolic").symbolic(true),
                )
                .on_press(Message::Install)
                .width(Length::Fill);
                content = content.push(padded_control(install_button));

                // Secondary: open the full COSMIC Store to browse/review.
                content = content.push(
                    menu_button(row![
                        icon::from_name("system-software-install-symbolic")
                            .symbolic(true)
                            .size(16),
                        text::body("Open in COSMIC Store"),
                    ]
                    .spacing(space_s)
                    .align_y(Alignment::Center))
                    .on_press(Message::OpenStore),
                );
            }
        }

        if let Some(checked) = &self.last_checked {
            content = content.push(
                padded_control(text::caption(format!("Last checked at {checked}")))
                    .padding([space_xxs, space_m]),
            );
        }

        self.core
            .applet
            .popup_container(
                container(content.spacing(space_xxs).padding([space_s, 0]))
                    .width(Length::Fixed(360.0)),
            )
            .into()
    }

    fn on_close_requested(&self, id: window::Id) -> Option<Message> {
        Some(Message::CloseRequested(id))
    }
}

impl Window {
    /// The settings panel: version, applet self-update check, the
    /// auto-update toggle, and the panel icon style.
    fn settings_view(&self) -> Element<'_, Message> {
        let Spacing {
            space_xxs,
            space_s,
            space_m,
            ..
        } = theme::active().cosmic().spacing;

        // Header with a back button.
        let header = padded_control(
            row![
                button::icon(icon::from_name("go-previous-symbolic").symbolic(true))
                    .on_press(Message::ToggleSettings),
                text::title4("Settings"),
            ]
            .spacing(space_s)
            .align_y(Alignment::Center),
        );

        // Current applet version.
        let version_row = settings::item("Version", text::body(updater::CURRENT_VERSION));

        // Manual "check GitHub" button (disabled mid-check / mid-update).
        // Labelled distinctly from the main popup's package-update check so the
        // two aren't mistaken for each other.
        let busy = matches!(self.release, ReleaseStatus::Checking) || self.self_updating;
        let check_button = button::standard("Check for new version")
            .leading_icon(icon::from_name("software-update-available-symbolic").symbolic(true))
            .on_press_maybe((!busy).then_some(Message::CheckRelease))
            .width(Length::Fill);

        // Status line + (when an update is available) an "Update now" action.
        let (status, update_now): (String, Option<Element<'_, Message>>) = match &self.release {
            ReleaseStatus::Unknown => ("Not checked yet".to_string(), None),
            ReleaseStatus::Checking => ("Checking GitHub…".to_string(), None),
            ReleaseStatus::UpToDate => {
                (format!("Up to date (v{})", updater::CURRENT_VERSION), None)
            }
            ReleaseStatus::Available(tag) => (
                format!("{tag} is available"),
                (!self.self_updating).then(|| {
                    button::suggested("Update now")
                        .on_press(Message::SelfUpdate(tag.clone()))
                        .into()
                }),
            ),
            ReleaseStatus::Error(e) => (format!("Check failed: {e}"), None),
        };

        let status_class = if matches!(self.release, ReleaseStatus::Error(_)) {
            cosmic::theme::Text::Color(theme::active().cosmic().destructive_color().into())
        } else {
            cosmic::theme::Text::Default
        };
        let mut status_col = column![text::caption(status).class(status_class)].spacing(space_xxs);
        if self.self_updating {
            status_col = status_col.push(text::caption("Downloading and installing…"));
        }
        if let Some(action) = update_now {
            status_col = status_col.push(action);
        }

        // Auto-update toggle.
        let auto_row = settings::item(
            "Automatically update the applet",
            toggler(self.auto_update).on_toggle(Message::SetAutoUpdate),
        );

        // Spell out that the update controls are about the applet itself, not
        // the system and app updates the main view tracks.
        let subtitle = padded_control(text::caption(
            "Updates for the applet itself — separate from the system & app updates it lists.",
        ))
        .padding([0, space_m]);

        // Panel icon style: coloured badge or a symbolic one that matches the
        // other panel icons.
        let monochrome_row = settings::item_row(vec![
            column![
                text::body("Monochrome panel icon"),
                text::caption("Follow the panel's text color instead of yellow/green."),
            ]
            .width(Length::Fill)
            .into(),
            toggler(self.monochrome)
                .on_toggle(Message::SetMonochrome)
                .into(),
        ])
        .align_y(Alignment::Center);

        let content = column![
            header,
            subtitle,
            padded_control(version_row),
            padded_control(check_button),
            padded_control(status_col).padding([space_xxs, space_m]),
            padded_control(divider::horizontal::default()),
            padded_control(auto_row),
            padded_control(divider::horizontal::default()),
            padded_control(monochrome_row),
        ]
        .spacing(space_xxs);

        self.core
            .applet
            .popup_container(
                container(content.spacing(space_xxs).padding([space_s, 0]))
                    .width(Length::Fixed(360.0)),
            )
            .into()
    }
}
