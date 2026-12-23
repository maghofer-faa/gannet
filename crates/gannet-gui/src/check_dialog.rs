//! Check files: which checksum list, and where its files are. The agent
//! reads the list and does the check; this only starts it.

use gannet_api::text::thousands;
use gannet_api::v1::{CheckFilesRequest, CheckPlan};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _, Task,
    TestSupportExt as _, Window, div, prelude::FluentBuilder as _, px,
};
use std::rc::Rc;

use crate::agent_link::AgentLink;
use crate::picker::{self, Ask, Remember};

/// The dialog's width.
const WIDTH: f32 = 600.;

/// Gets the job of the check that was started.
type OnStart = Rc<dyn Fn(u64, &mut Window, &mut App)>;

/// The dialog's content.
pub struct CheckDialog {
    link: AgentLink,
    list: String,
    /// The folder picked, or empty for the one the agent names.
    folder: String,
    /// What the agent read in the list.
    plan: Option<CheckPlan>,
    /// The list is being read, or the check started.
    busy: bool,
    starting: bool,
    error: Option<String>,
    on_start: OnStart,
    /// Dropped with the dialog.
    _work: Option<Task<()>>,
}

impl std::fmt::Debug for CheckDialog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CheckDialog")
            .field("list", &self.list)
            .field("folder", &self.folder)
            .finish_non_exhaustive()
    }
}

impl CheckDialog {
    /// Have the agent read `list`.
    fn read(&mut self, list: String, cx: &mut Context<'_, Self>) {
        self.plan = None;
        self.error = None;
        self.busy = true;
        let answer = self.link.plan_check(list.clone());
        self.list = list;
        self._work = Some(cx.spawn(async move |this, cx| {
            let result = answer
                .await
                .unwrap_or_else(|_| Err("the connection to the agent has ended".into()));
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(plan) => this.plan = Some(plan),
                    Err(e) => this.error = Some(format!("Couldn't use this list: {e}")),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Where the files are looked for.
    fn folder(&self) -> String {
        match &self.plan {
            Some(plan) if self.folder.is_empty() => plan.folder.clone(),
            _ => self.folder.clone(),
        }
    }

    fn change_list(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let this = cx.weak_entity();
        pick_list(Some(&self.list), window, cx, move |list, _, cx| {
            let _ = this.update(cx, |this, cx| {
                // Another list has its files elsewhere.
                this.folder = String::new();
                this.read(list, cx);
            });
        });
    }

    fn change_folder(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let ask = Ask::folder(
            "Where the files are",
            "Use this folder",
            "Check the files in",
        )
        .starting(&self.folder());
        let this = cx.weak_entity();
        picker::open(ask, window, cx, move |paths, _, cx| {
            if let Some(folder) = paths.into_iter().next() {
                let _ = this.update(cx, |this, cx| {
                    this.folder = folder.to_string_lossy().into_owned();
                    this.error = None;
                    cx.notify();
                });
            }
        });
    }

    /// Start the check; the dialog closes once the agent has taken it.
    fn start(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.busy || self.plan.is_none() {
            return;
        }
        self.busy = true;
        self.starting = true;
        self.error = None;
        let answer = self.link.check_files(CheckFilesRequest {
            manifest: self.list.clone(),
            folder: self.folder(),
        });
        self._work = Some(cx.spawn_in(window, async move |this, cx| {
            let result = answer
                .await
                .unwrap_or_else(|_| Err("the connection to the agent has ended".into()));
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                this.starting = false;
                match result {
                    Ok(id) => {
                        let on_start = this.on_start.clone();
                        window.close_dialog(cx);
                        window.defer(cx, move |window, cx| on_start(id, window, cx));
                    }
                    Err(e) => this.error = Some(format!("Couldn't start the check: {e}")),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn render_place(
        id: &'static str,
        label: &'static str,
        path: String,
        change: Button,
        cx: &App,
    ) -> AnyElement {
        h_flex()
            .gap_3()
            .items_start()
            .min_h(px(28.))
            .child(
                div()
                    .flex_none()
                    .w(px(96.))
                    .pt_0p5()
                    .text_color(cx.theme().muted_foreground)
                    .child(label),
            )
            .child(
                div()
                    .id(id)
                    .test_support()
                    .aria_label(path.clone())
                    .flex_1()
                    .min_w_0()
                    .pt_0p5()
                    .child(path),
            )
            .child(change.small().flex_none())
            .into_any_element()
    }
}

/// What is in the list: "1,284 files, XXH128".
fn contents_text(plan: &CheckPlan) -> String {
    format!(
        "{} file{}, {}",
        thousands(plan.files),
        if plan.files == 1 { "" } else { "s" },
        plan.checksum
    )
}

/// About the lines nothing can be done with.
fn unusable_text(n: u64) -> Option<String> {
    match n {
        0 => None,
        1 => Some("1 line can't be used. It will be reported as not checked.".into()),
        n => Some(format!(
            "{} lines can't be used. They will be reported as not checked.",
            thousands(n)
        )),
    }
}

impl Render for CheckDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let dim = cx.theme().muted_foreground;
        let attention = crate::palette::semantic(cx).attention;
        let contents = match &self.plan {
            Some(plan) => contents_text(plan),
            None if self.busy => "Reading the list…".to_owned(),
            None => String::new(),
        };
        let unusable = self.plan.as_ref().and_then(|p| unusable_text(p.unusable));
        v_flex()
            .id("check-dialog")
            .w_full()
            .gap_3()
            .text_sm()
            .child(div().text_color(dim).child(
                "Reads every file in the list from the disk and compares its checksum. \
                 No file is changed.",
            ))
            .child(Self::render_place(
                "check-list",
                "Checksum list",
                self.list.clone(),
                Button::new("check-change-list")
                    .label("Change list…")
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, window, cx| this.change_list(window, cx))),
                cx,
            ))
            .child(Self::render_place(
                "check-folder",
                "Files in",
                self.folder(),
                Button::new("check-change-folder")
                    .label("Change folder…")
                    .disabled(self.busy || self.plan.is_none())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.change_folder(window, cx);
                    })),
                cx,
            ))
            .when(self.error.is_none(), |this| {
                this.child(
                    div()
                        .id("check-contents")
                        .test_support()
                        .aria_label(contents.clone())
                        .min_h(px(20.))
                        .text_color(dim)
                        .child(contents),
                )
            })
            .when_some(unusable, |this, text| {
                this.child(
                    div()
                        .id("check-unusable")
                        .test_support()
                        .aria_label(text.clone())
                        .text_color(attention)
                        .child(text),
                )
            })
            .when_some(self.error.clone(), |this, e| {
                this.child(crate::ui::field_error("check-error", e, cx))
            })
            .child(
                h_flex()
                    .gap_2()
                    .pt_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .justify_end()
                    .child(
                        Button::new("check-cancel")
                            .small()
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("check-start")
                            .small()
                            .primary()
                            .label("Start")
                            .loading(self.starting)
                            .disabled(self.busy || self.plan.is_none())
                            .on_click(cx.listener(|this, _, window, cx| this.start(window, cx))),
                    ),
            )
    }
}

/// Pick a checksum list, beside `now` or where one was picked last.
pub fn pick_list(
    now: Option<&str>,
    window: &mut Window,
    cx: &mut App,
    on_pick: impl Fn(String, &mut Window, &mut App) + 'static,
) {
    let mut ask = Ask::file("Choose a checksum list", "Choose").remembering(Remember::Lists);
    if let Some(folder) = now.and_then(|now| std::path::Path::new(now).parent()) {
        ask = ask.starting(&folder.to_string_lossy());
    }
    picker::open(ask, window, cx, move |paths, window, cx| {
        if let Some(list) = paths.into_iter().next() {
            on_pick(list.to_string_lossy().into_owned(), window, cx);
        }
    });
}

/// Open the dialog for the checksum list `list`, with its files in `folder`
/// (empty: where the agent looks by default); `on_start` gets the job.
pub fn open(
    link: AgentLink,
    list: String,
    folder: String,
    window: &mut Window,
    cx: &mut App,
    on_start: impl Fn(u64, &mut Window, &mut App) + 'static,
) {
    let view: Entity<CheckDialog> = cx.new(|cx| {
        let mut this = CheckDialog {
            link,
            list: String::new(),
            folder,
            plan: None,
            busy: false,
            starting: false,
            error: None,
            on_start: Rc::new(on_start),
            _work: None,
        };
        this.read(list, cx);
        this
    });
    window.open_dialog(cx, move |dialog, _, _| {
        let enter = view.clone();
        dialog
            .title("Check files")
            .w(px(WIDTH))
            .on_ok(move |_, window, cx| {
                enter.update(cx, |v, cx| v.start(window, cx));
                false
            })
            .child(view.clone())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_is_summed_up() {
        let mut plan = CheckPlan {
            files: 1284,
            checksum: "XXH128".into(),
            ..Default::default()
        };
        assert_eq!(contents_text(&plan), "1,284 files, XXH128");
        plan.files = 1;
        assert_eq!(contents_text(&plan), "1 file, XXH128");
        assert_eq!(unusable_text(0), None);
        assert!(unusable_text(1).unwrap().starts_with("1 line can't"));
        assert!(unusable_text(2000).unwrap().starts_with("2,000 lines"));
    }
}
