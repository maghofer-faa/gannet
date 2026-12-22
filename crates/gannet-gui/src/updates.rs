//! Newer versions of gannet: looking for them, the notice, and the part of
//! Settings about them.
//!
//! The window looks once a day while it is open, unless that is switched
//! off in Settings. What came of it is kept in the preferences, so opening
//! the window again does not ask again. A look that fails stays quiet (this
//! PC may never be online) and is repeated later; only Check now says why.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gannet_update::{Release, Source, Version};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, Context, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Task, TestSupportExt as _, Window,
    div,
};

use crate::agent_update::WINDOW_VERSION;
use crate::prefs;

/// Finds the newest release, or says why it can't (a sentence's end).
/// Blocks; runs off the main thread.
pub type Finder = Arc<dyn Fn() -> Result<Release, String> + Send + Sync>;

/// How often to look for a new version.
const LOOK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// Not while the window is still opening.
const FIRST_LOOK: Duration = Duration::from_secs(5);
/// How often to see whether a look is due: also when to try again after one
/// that failed.
const DUE_EVERY: Duration = Duration::from_secs(30 * 60);

/// What is known about newer versions.
pub struct Updates {
    finder: Option<Finder>,
    looking: bool,
    /// Why the last look with Check now failed.
    failed: Option<SharedString>,
    _daily: Option<Task<()>>,
}

impl std::fmt::Debug for Updates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Updates")
            .field("looking", &self.looking)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

/// gannet's own releases, on GitHub.
pub fn published() -> Finder {
    let source = Source::published();
    Arc::new(move || source.latest())
}

impl Updates {
    /// Looks nowhere until [`Self::start`].
    pub fn new() -> Self {
        Self {
            finder: None,
            looking: false,
            failed: None,
            _daily: None,
        }
    }

    /// Look for new versions with `finder`, now and then.
    pub fn start(&mut self, finder: Finder, cx: &mut Context<'_, Self>) {
        self.finder = Some(finder);
        self._daily = Some(cx.spawn(async move |this, cx| {
            let mut wait = FIRST_LOOK;
            loop {
                cx.background_executor().timer(wait).await;
                wait = DUE_EVERY;
                let alive = this.update(cx, |this, cx| {
                    let prefs = prefs::current(cx);
                    if !prefs.no_update_check
                        && is_due(prefs.update_checked.map(|(at, _)| at), now())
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

    /// Look now. Asked for by the user, a failure is shown.
    fn look(&mut self, asked: bool, cx: &mut Context<'_, Self>) {
        let Some(finder) = self.finder.clone().filter(|_| !self.looking) else {
            return;
        };
        self.looking = true;
        self.failed = None;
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
                    Err(why) if asked => this.failed = Some(why.into()),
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
        (newest > Version::parse(WINDOW_VERSION)?).then_some(newest)
    }

    /// The one the notice is about: it was not closed.
    fn announced(&self, cx: &App) -> Option<Version> {
        let prefs = prefs::current(cx);
        self.newer(cx)
            .filter(|v| !prefs.no_update_check && prefs.update_dismissed != Some(*v))
    }

    /// The Updates part of Settings.
    pub fn render_settings(&self, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let prefs = prefs::current(cx);
        let newer = self.newer(cx);
        let (text, color) = if self.looking {
            ("Looking for a new version…".into(), theme.muted_foreground)
        } else if let Some(why) = &self.failed {
            (
                format!("Couldn't look for a new version: {why}."),
                theme.danger,
            )
        } else if let Some(version) = newer {
            (
                format!("gannet {version} is available. This is {WINDOW_VERSION}."),
                theme.foreground,
            )
        } else if let Some((at, _)) = prefs.update_checked {
            let at = crate::model::local_time(i64::try_from(at).unwrap_or(0) * 1_000_000_000);
            (
                format!("gannet {WINDOW_VERSION} is the newest version. Checked {at}."),
                theme.muted_foreground,
            )
        } else {
            (
                format!("This is gannet {WINDOW_VERSION}."),
                theme.muted_foreground,
            )
        };
        v_flex()
            .gap_2()
            .child(
                Checkbox::new("settings-check-updates")
                    .label("Look for a new version once a day")
                    .tooltip("Asks github.com which release is the newest, and sends nothing else")
                    .checked(!prefs.no_update_check)
                    .on_click(cx.listener(|_, on: &bool, _, cx| {
                        prefs::update(cx, |p| p.no_update_check = !on);
                        cx.notify();
                    })),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .id("settings-update-state")
                            .test_support()
                            .aria_label(text.clone())
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_color(color)
                            .child(text),
                    )
                    .children(newer.map(|v| {
                        Button::new("settings-update-page")
                            .small()
                            .primary()
                            .label("Download…")
                            .tooltip("Opens the release's page")
                            .on_click(move |_, _, cx| cx.open_url(&Release::page(v)))
                    }))
                    .child(
                        Button::new("settings-check-now")
                            .small()
                            .outline()
                            .label("Check now")
                            .disabled(self.looking || self.finder.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.look(true, cx))),
                    ),
            )
            .into_any_element()
    }
}

impl Default for Updates {
    fn default() -> Self {
        Self::new()
    }
}

/// The notice: a line below the title bar, while there is something to say.
impl Render for Updates {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let Some(version) = self.announced(cx) else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        let text = format!("gannet {version} is available. This is {WINDOW_VERSION}.");
        h_flex()
            .id("update-notice")
            .test_support()
            .aria_label(text.clone())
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
            .child(div().flex_1().min_w_0().truncate().child(text))
            .child(
                Button::new("update-page")
                    .small()
                    .primary()
                    .label("Download…")
                    .tooltip("Opens the release's page")
                    .on_click(move |_, _, cx| cx.open_url(&Release::page(version))),
            )
            .child(
                Button::new("update-dismiss")
                    .small()
                    .ghost()
                    .icon(IconName::Close)
                    .tooltip("Hide this until there is another version")
                    .on_click(cx.listener(move |_, _, _, cx| {
                        prefs::update(cx, |p| p.update_dismissed = Some(version));
                        cx.notify();
                    })),
            )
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
