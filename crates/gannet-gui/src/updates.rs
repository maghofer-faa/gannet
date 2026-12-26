//! Newer versions of gannet: looking for them, the notice, updating, and the
//! part of Settings about all that.
//!
//! The window looks when it opens and once a day while it stays open,
//! unless that is switched off in Settings. What came of it is kept in the
//! preferences. A look that fails stays quiet (this PC may never be online)
//! and is repeated later; only Check now says why.
//!
//! Nothing is downloaded or installed before the user presses Update. The
//! download goes on beside running copies; installing waits until it would
//! interrupt none. The window then closes, and the new version's opens.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gannet_update::{Installed, Installer, Progress, Release, Source, Version};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, AsyncApp, Context, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Task,
    TestSupportExt as _, WeakEntity, Window, div, prelude::FluentBuilder as _, px,
};

use crate::agent_update::WINDOW_VERSION;
use crate::model::human_bytes;
use crate::prefs;

/// Finds the newest release, or says why it can't (a sentence's end).
/// Blocks; runs off the main thread.
pub type Finder = Arc<dyn Fn() -> Result<Release, String> + Send + Sync>;

/// What updates this gannet, or why it is up to the user (a sentence).
pub type Updater = Result<Arc<dyn Installer>, &'static str>;

/// How often to look for a new version while the window stays open.
const LOOK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// Not while the window is still opening.
const FIRST_LOOK: Duration = Duration::from_secs(5);
/// How often to see whether a look is due: also when to try again after one
/// that failed.
const DUE_EVERY: Duration = Duration::from_secs(30 * 60);
/// How often to ask whether an update would still interrupt something.
const ASK_EVERY: Duration = Duration::from_secs(3);
/// How often a download's progress is drawn.
const DRAW_EVERY: Duration = Duration::from_millis(200);

/// Why a gannet whose agent is a service is not updated from here.
const SERVICE: &str = "The agent runs as a service on this PC. An administrator stops it, installs \
                       the update and starts it again.";

/// What is known about newer versions, and the update under way.
pub struct Updates {
    finder: Option<Finder>,
    updater: Updater,
    /// The agent runs as a Windows service.
    service: bool,
    looking: bool,
    /// Why the last look with Check now failed.
    look_failed: Option<SharedString>,
    update: Option<(Version, Step)>,
    /// The version that could not be installed, and why.
    failed: Option<(Version, String)>,
    /// The update to this version has just been installed.
    updated: bool,
    _daily: Option<Task<()>>,
    _update: Option<Task<()>>,
}

/// How far an update is.
#[derive(Debug)]
enum Step {
    /// Being downloaded.
    Fetching(Arc<Progress>),
    /// Downloaded to this file. What it waits for.
    Waiting(PathBuf, String),
    /// This window is about to close.
    Installing,
}

impl std::fmt::Debug for Updates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Updates")
            .field("looking", &self.looking)
            .field("update", &self.update)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

/// gannet's own releases, on GitHub.
pub fn published() -> Finder {
    let source = Source::published();
    Arc::new(move || source.latest())
}

/// This version.
fn this_version() -> Version {
    Version::parse(WINDOW_VERSION).expect("gannet's version is three numbers")
}

impl Updates {
    /// Looks nowhere until [`Self::start`].
    pub fn new() -> Self {
        Self {
            finder: None,
            updater: Err(""),
            service: false,
            looking: false,
            look_failed: None,
            update: None,
            failed: None,
            updated: false,
            _daily: None,
            _update: None,
        }
    }

    /// Look for new versions with `finder`, now and then, and install them
    /// with `updater`.
    pub fn start(&mut self, finder: Finder, updater: Updater, cx: &mut Context<'_, Self>) {
        self.finder = Some(finder);
        self.updater = updater;
        // The window before this one closed for an update.
        if let Some(version) = prefs::current(cx).update_begun {
            if version <= this_version() {
                self.updated = true;
            } else {
                self.failed = Some((version, "the installation did not finish".into()));
            }
            prefs::update(cx, |p| p.update_begun = None);
        }
        self._daily = Some(cx.spawn(async move |this, cx| {
            // However recent the last window's look: a version can have come
            // out since.
            let mut opened = true;
            loop {
                let wait = if opened { FIRST_LOOK } else { DUE_EVERY };
                cx.background_executor().timer(wait).await;
                let first = std::mem::take(&mut opened);
                let alive = this.update(cx, |this, cx| {
                    let prefs = prefs::current(cx);
                    if !prefs.no_update_check
                        && (first || is_due(prefs.update_checked.map(|(at, _)| at), now()))
                    {
                        this.look(false, cx);
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        }));
    }

    /// Whether the agent runs as a Windows service.
    pub fn set_service(&mut self, service: bool, cx: &mut Context<'_, Self>) {
        if self.service != service {
            self.service = service;
            cx.notify();
        }
    }

    /// Look now. Asked for by the user, a failure is shown.
    fn look(&mut self, asked: bool, cx: &mut Context<'_, Self>) {
        let Some(finder) = self.finder.clone().filter(|_| !self.looking) else {
            return;
        };
        self.looking = true;
        self.look_failed = None;
        cx.notify();
        let run = cx.background_executor().spawn(async move { finder() });
        cx.spawn(async move |this, cx| {
            let found = run.await;
            let _ = this.update(cx, |this, cx| {
                this.looking = false;
                match found {
                    Ok(release) => prefs::update(cx, |p| {
                        p.update_checked = Some((now(), release.version));
                        if asked {
                            p.update_dismissed = None;
                        }
                    }),
                    Err(why) if asked => this.look_failed = Some(why.into()),
                    Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The version to update to, if there is one.
    pub fn newer(&self, cx: &App) -> Option<Version> {
        let (_, newest) = prefs::current(cx).update_checked?;
        (newest > this_version()).then_some(newest)
    }

    /// What updates this gannet, or why it is up to the user.
    fn updater(&self) -> Updater {
        match &self.updater {
            Ok(i) if self.service && i.replaces_agent() => Err(SERVICE),
            updater => updater.clone(),
        }
    }

    /// Download the newest version, install it once that interrupts nothing,
    /// and close this window.
    pub fn update(&mut self, cx: &mut Context<'_, Self>) {
        let (Some(version), Some(finder), Ok(installer), None) = (
            self.newer(cx),
            self.finder.clone(),
            self.updater(),
            &self.update,
        ) else {
            return;
        };
        let progress = Arc::new(Progress::default());
        self.failed = None;
        self.update = Some((version, Step::Fetching(progress.clone())));
        self._update = Some(cx.spawn(async move |this, cx| {
            let went = run_update(&this, finder, installer, progress.clone(), cx).await;
            let _ = this.update(cx, |this, cx| {
                match went {
                    Ok(()) => cx.quit(),
                    Err(why) => {
                        let version = this.update.take().map_or(version, |(v, _)| v);
                        if !progress.is_cancelled() {
                            this.failed = Some((version, why));
                        }
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Stop the update under way, up to where it is installed.
    fn cancel(&mut self, cx: &mut Context<'_, Self>) {
        match &self.update {
            // Ends the download, which then ends the update.
            Some((_, Step::Fetching(progress))) => progress.cancel(),
            Some((_, Step::Waiting(file, _))) => {
                let _ = std::fs::remove_file(file);
                self._update = None;
                self.update = None;
            }
            Some((_, Step::Installing)) | None => {}
        }
        cx.notify();
    }

    fn set_step(&mut self, step: Step, cx: &mut Context<'_, Self>) {
        if let Some((_, now)) = &mut self.update {
            *now = step;
            cx.notify();
        }
    }

    /// What there is to say, with its buttons; their ids start with `place`.
    /// `None`: there is no newer version, or not one known.
    fn news(&self, place: &'static str, cx: &Context<'_, Self>) -> Option<News> {
        let theme = cx.theme();
        let id = |name: &str| SharedString::from(format!("{place}-{name}"));
        let button = |name: &str, label: &'static str| Button::new(id(name)).small().label(label);
        let page = |version: Version, label: &'static str| {
            button("page", label)
                .tooltip("Opens its page on github.com")
                .on_click(move |_, _, cx| cx.open_url(&Release::page(version)))
        };
        let cancel = || {
            button("cancel", "Cancel")
                .outline()
                .on_click(cx.listener(|this, _, _, cx| this.cancel(cx)))
                .into_any_element()
        };
        let update = |label| {
            button("start", label)
                .primary()
                .on_click(cx.listener(|this, _, _, cx| this.update(cx)))
                .into_any_element()
        };
        let mut news = News {
            text: String::new(),
            color: theme.foreground,
            help: None,
            buttons: Vec::new(),
        };
        match &self.update {
            Some((version, Step::Fetching(progress))) => {
                let (done, total) = progress.bytes();
                news.text = if progress.is_cancelled() {
                    "Stopping the download…".into()
                } else {
                    format!("Downloading gannet {version}…")
                };
                if total > 0 {
                    let share = done as f32 / total as f32;
                    let text = format!("{} of {}", human_bytes(done), human_bytes(total));
                    news.buttons.push(
                        div()
                            .flex_none()
                            .w(px(170.))
                            .child(crate::ui::bar(share, text, theme.progress_bar, cx))
                            .into_any_element(),
                    );
                }
                news.buttons.push(cancel());
                return Some(news);
            }
            Some((version, Step::Waiting(_, why))) => {
                news.text = format!(
                    "{why} gannet {version} is installed as soon as that is done, if this window \
                     stays open."
                );
                news.buttons.push(cancel());
                return Some(news);
            }
            Some((version, Step::Installing)) => {
                news.text = format!("Installing gannet {version}. The window opens again…");
                return Some(news);
            }
            None => {}
        }
        if let Some((version, why)) = &self.failed {
            news.text = format!("gannet {version} could not be installed: {why}.");
            news.color = theme.danger;
            news.buttons
                .push(page(*version, "Download…").outline().into_any_element());
            if self.newer(cx).is_some() && self.updater().is_ok() {
                news.buttons.push(update("Try again"));
            }
            return Some(news);
        }
        let version = self.newer(cx)?;
        news.text = format!("gannet {version} is available. This is {WINDOW_VERSION}.");
        match self.updater() {
            Ok(_) => {
                news.buttons
                    .push(page(version, "What's new").ghost().into_any_element());
                news.buttons.push(update("Update"));
            }
            Err(why) => {
                news.help = Some(why);
                news.buttons
                    .push(page(version, "Download…").primary().into_any_element());
            }
        }
        Some(news)
    }

    /// The Updates part of Settings.
    pub fn render_settings(&self, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let prefs = prefs::current(cx);
        let plain = |text: String, color: Hsla| News {
            text,
            color,
            help: None,
            buttons: Vec::new(),
        };
        let news = if self.looking {
            plain("Looking for a new version…".into(), theme.muted_foreground)
        } else if let Some(why) = &self.look_failed {
            let text = format!("Couldn't look for a new version: {why}.");
            plain(text, theme.danger)
        } else if let Some(news) = self.news("settings-update", cx) {
            news
        } else if let Some((at, _)) = prefs.update_checked {
            let at = crate::model::local_time(i64::try_from(at).unwrap_or(0) * 1_000_000_000);
            let text = format!("gannet {WINDOW_VERSION} is the newest version. Checked {at}.");
            plain(text, theme.muted_foreground)
        } else {
            let text = format!("This is gannet {WINDOW_VERSION}.");
            plain(text, theme.muted_foreground)
        };
        v_flex()
            .gap_2()
            .child(
                Checkbox::new("settings-check-updates")
                    .label("Look for new versions")
                    .tooltip(
                        "Asks github.com at every start and once a day, and sends nothing else",
                    )
                    .checked(!prefs.no_update_check)
                    .on_click(cx.listener(|_, on: &bool, _, cx| {
                        prefs::update(cx, |p| p.no_update_check = !on);
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("settings-update-state")
                    .test_support()
                    .aria_label(news.text.clone())
                    .text_sm()
                    .text_color(news.color)
                    .child(news.text),
            )
            .when_some(news.help, |this, help| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(help),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .children(news.buttons)
                    .when(self.update.is_none(), |this| {
                        this.child(
                            Button::new("settings-check-now")
                                .small()
                                .outline()
                                .label("Check now")
                                .disabled(self.looking || self.finder.is_none())
                                .on_click(cx.listener(|this, _, _, cx| this.look(true, cx))),
                        )
                    }),
            )
            .into_any_element()
    }

    /// What the line below the title bar says, if it is there, and what its
    /// × does.
    fn notice(&self, cx: &Context<'_, Self>) -> Option<(News, Option<Close>)> {
        const PLACE: &str = "update";
        if self.update.is_some() {
            return Some((self.news(PLACE, cx)?, None));
        }
        if self.failed.is_some() {
            return Some((self.news(PLACE, cx)?, Some(|this, _| this.failed = None)));
        }
        if self.updated {
            let news = News {
                text: format!("gannet was updated to {WINDOW_VERSION}."),
                color: cx.theme().foreground,
                help: None,
                buttons: vec![
                    Button::new("update-page")
                        .small()
                        .ghost()
                        .label("What's new")
                        .on_click(|_, _, cx| cx.open_url(&Release::page(this_version())))
                        .into_any_element(),
                ],
            };
            return Some((news, Some(|this, _| this.updated = false)));
        }
        let prefs = prefs::current(cx);
        let version = self.newer(cx)?;
        if prefs.no_update_check || prefs.update_dismissed == Some(version) {
            return None;
        }
        let close: Close = |this, cx| {
            let version = this.newer(cx);
            prefs::update(cx, |p| p.update_dismissed = version);
        };
        Some((self.news(PLACE, cx)?, Some(close)))
    }
}

/// What the notice's × does.
type Close = fn(&mut Updates, &mut Context<'_, Updates>);

/// What there is to say about updates.
struct News {
    text: String,
    color: Hsla,
    /// Why the user has to update by hand.
    help: Option<&'static str>,
    buttons: Vec<AnyElement>,
}

/// Runs an update up to where the new window opens. The error is a
/// sentence's end.
async fn run_update(
    this: &WeakEntity<Updates>,
    finder: Finder,
    installer: Arc<dyn Installer>,
    progress: Arc<Progress>,
    cx: &mut AsyncApp,
) -> Result<(), String> {
    const CLOSED: &str = "the window was closed";
    let set_step = |step: Step, cx: &mut AsyncApp| {
        this.update(cx, |this, cx| this.set_step(step, cx))
            .map_err(|_| CLOSED.to_owned())
    };

    // Only the version is kept from the last look; its files are asked for
    // now. By now it may be another one.
    let fetch = {
        let (installer, progress) = (installer.clone(), progress.clone());
        cx.background_executor().spawn(async move {
            let release = finder()?;
            let file = installer.fetch(&release, &progress)?;
            Ok::<_, String>((release.version, file))
        })
    };
    let draw = {
        let this = this.clone();
        cx.spawn(async move |cx| {
            loop {
                cx.background_executor().timer(DRAW_EVERY).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
    };
    let fetched = fetch.await;
    drop(draw);
    let (version, file) = fetched?;
    if progress.is_cancelled() {
        let _ = std::fs::remove_file(&file);
        return Err("stopped".into());
    }
    if version <= this_version() {
        let _ = std::fs::remove_file(&file);
        return Err("it is no longer the newest release".into());
    }
    this.update(cx, |this, _| {
        if let Some((v, _)) = &mut this.update {
            *v = version;
        }
    })
    .map_err(|_| CLOSED.to_owned())?;

    loop {
        let busy = {
            let installer = installer.clone();
            let ask = cx.background_executor();
            ask.spawn(async move { installer.busy() }).await?
        };
        let busy = match busy {
            Some(why) => why,
            None => {
                set_step(Step::Installing, cx)?;
                match install(&installer, &file, version, cx).await {
                    Installed::Done => return Ok(()),
                    Installed::Busy(why) => why,
                    Installed::Failed(why) => return Err(why),
                }
            }
        };
        set_step(Step::Waiting(file.clone(), busy), cx)?;
        cx.background_executor().timer(ASK_EVERY).await;
    }
}

/// Installs `file`. While that goes on, a note is kept for the next window:
/// this one may be closed before it learns how it went.
async fn install(
    installer: &Arc<dyn Installer>,
    file: &Path,
    version: Version,
    cx: &mut AsyncApp,
) -> Installed {
    cx.update(|cx| prefs::update(cx, |p| p.update_begun = Some(version)));
    let (installer, file) = (installer.clone(), file.to_owned());
    let run = cx.background_executor();
    // On Linux the next window is there before this one has closed.
    crate::one_window::give_way(true);
    let went = run.spawn(async move { installer.install(&file) }).await;
    if went != Installed::Done {
        crate::one_window::give_way(false);
        cx.update(|cx| prefs::update(cx, |p| p.update_begun = None));
    }
    went
}

impl Default for Updates {
    fn default() -> Self {
        Self::new()
    }
}

/// The notice: a line below the title bar, while there is something to say.
impl Render for Updates {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let Some((news, close)) = self.notice(cx) else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        h_flex()
            .id("update-notice")
            .test_support()
            .aria_label(news.text.clone())
            .gap_2()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.muted)
            .child(
                Icon::new(gpui_kit::assets::IconName::ArrowDownToLine)
                    .small()
                    .text_color(theme.primary),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_color(news.color)
                    .child(news.text),
            )
            .children(news.buttons)
            .when_some(close, |this, close| {
                this.child(
                    Button::new("update-dismiss")
                        .small()
                        .ghost()
                        .icon(IconName::Close)
                        .tooltip("Hide this")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            close(this, cx);
                            cx.notify();
                        })),
                )
            })
            .into_any_element()
    }
}

/// Whether to look again, `checked` being the last time that worked. A clock
/// that was set back does not put it off.
fn is_due(checked: Option<u64>, now: u64) -> bool {
    checked.is_none_or(|at| at > now || now - at >= LOOK_EVERY.as_secs())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_once_a_day() {
        const DAY: u64 = 24 * 60 * 60;
        assert!(is_due(None, 5));
        assert!(!is_due(Some(1_000), 1_000));
        assert!(!is_due(Some(1_000), 999 + DAY));
        assert!(is_due(Some(1_000), 1_000 + DAY));
        assert!(is_due(Some(1_000 + DAY), 1_000), "the clock was set back");
    }
}
